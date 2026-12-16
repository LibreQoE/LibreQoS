//! Bridge broker (E1, `docs` card `lqosd_broker_emission_card.md`):
//! the lqosd-side owner of the bridge control seam.
//!
//! Actor contract:
//! - Watches the compiler-published full desired-state artifact
//!   (`<state_dir>/shaping/dataplane_transaction.json`, stamped with
//!   the source-stable `shaping_generation` content hash) and emits
//!   the semantic delta vs the last APPLIED state (fresh-#12 G1/G3:
//!   parsed-content diffs, newest-wins after the current ack).
//!   F3-P (`docs/f3b_flip_and_f3p_work_order.md`): the diff is ONE
//!   coherent change-set (the F3-B shape); the bridge topo-sorts it
//!   against its own applied base. The old ≤1-op-per-tx SEQUENCE build
//!   and the new-site withholding are DELETED (the sequencing-driven
//!   quarantine is retired); the reject-driven hold + retry SURVIVES.
//! - Attach-retry: the bridge may be absent (boot ordering, crash) —
//!   re-attach on a 10s cadence; a boot_id change (G2) resets the
//!   baseline and re-emits the FULL desired state (idempotent
//!   Upserts).
//! - Ack discipline: single ack per publish, 30s timeout; on timeout
//!   a liveness check (G4) detects a replaced segment and re-attaches;
//!   `ATTEMPT_EXHAUSTED` is the only bounded-retry outcome (G5, ≤3
//!   with backoff); every other reject is terminal for its generation
//!   (no retry-storm; observe-mode rejections surface honestly).
//! - Inert when the product itself runs `queue_mode=observe` (one log
//!   line; nothing is emitted in that posture).

mod ack_map;
mod applied;
pub(crate) mod maintenance;
pub(crate) mod posture;
pub mod outcomes;
mod seam;
mod translate;

#[cfg(test)]
mod dynamic_lifecycle_tests;
#[cfg(test)]
mod oracle1_live_tests;
#[cfg(test)]
mod test_fixtures;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::peer_coordination::{PeerActivity, PeerReservations};
use analytics_ipc::WorkerAffinityReport;
use lqos_config::topology_dataplane_transaction_path;
use lqos_bus::{UrgentSeverity, UrgentSource};
use lqos_dataplane_types::{
    DataplaneInnerOp, DataplaneLeafOp, DataplaneTransaction, LeafRow, compute_owner_sets,
    crossing_nodes,
};
use lqos_dataplane_types::wire::AckOutcome;
use seam::{AttachError, SEGMENT_NAME, SeamSegment};
use tracing::{debug, error, info, warn};

use crate::urgent;

const POLL_ARTIFACT: Duration = Duration::from_secs(2);
const RETRY_ATTACH_EVERY: u32 = 5; // polls (≈10s)
/// A bridge restart is expected; only a bridge that has NOT come back (no
/// successful re-attach) this long after the seam was replaced is an alert.
const SEAM_RECOVERY_BOUND: Duration = Duration::from_secs(60);

/// When the idle liveness poll saw the seam replaced, and whether the
/// not-recovered alert has been raised for it. Cleared on a successful attach.
#[derive(Clone, Copy, Debug)]
struct SeamReplaced {
    since: Instant,
    reported: bool,
}
const ACK_TIMEOUT: Duration =
    Duration::from_millis(lqos_dataplane_types::BROKER_ACK_TIMEOUT_MS);
/// `lqos-74t.101`: four broker ACK waits (4 x 30 s = 120 s) leave room
/// for the bridge's 20 s convergence bound and a late-applied report.
const ACK_SILENCE_MAX_TIMEOUTS: u32 = 4;

#[cfg(test)]
thread_local! {
    static TEST_ACK_TIMEOUT_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn ack_timeout() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_ACK_TIMEOUT_MS.with(std::cell::Cell::get) {
        return Duration::from_millis(ms);
    }
    ACK_TIMEOUT
}

const ATTEMPT_EXHAUSTED_MAX_RETRIES: u32 = 3;
const ATTEMPT_BACKOFF: Duration = Duration::from_secs(5);
/// C3(b): consecutive terminal rejects (across generations) before the broker
/// arms a bounded backoff.
const REJECT_BACKOFF_THRESHOLD: u32 = 3;
/// C3(b): the backoff base (doubles per consecutive reject, capped).
const REJECT_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// C3(b): the backoff cap.
const REJECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// CARD (`docs/broker_single_structural_op_sequencing_card.md` §2): the bounded
/// auto-retry cadence for a HELD op — after this the held set is re-attempted
/// (dropped for ONE diff) so a transient cause self-clears without an operator
/// re-attach. Bounded (not a storm): a failed retry re-arms it.
const HELD_RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// URGENT (jackrabbit stall): the MAX number of auto-retry attempts. A
/// GENUINELY-unappliable op (a span-changing generated move, a retire whose
/// applied subtree is non-empty) never clears by re-emitting — after this many
/// attempts the broker STOPS retrying (keeps the hold; the fence is a
/// bug-catcher, not a reject loop). Clears only on a structural change/re-attach.
const HELD_RETRY_MAX: u32 = 5;
/// §`lqos-74t.12`: how long a pure-site create may be DEFERRED (no circuit
/// rides it) before the operator gets the age-threshold alarm. A policy gap, not
/// a fault: the site is inert until its first circuit; the M-A route applies the
/// shell on demand.
const DEFERRED_SITE_ALARM_SECONDS: u64 = 900;
/// A3 cadence (`docs/broker_applied_single_source_card.md` §2 criterion 2): the
/// PERIODIC re-read of the applied-state report — the drift reconcile that keeps
/// the belief true WITHIN a session (the adopt alone is attach-only).
const REPORT_REREAD_PERIOD: Duration = Duration::from_secs(60);
/// A3 cadence: while there is NO base (the A1 HOLD), re-ask on this SHORTER
/// backoff so recovery is AUTOMATIC (the report returning clears the surface).
const REPORT_REREAD_RETRY: Duration = Duration::from_secs(10);

/// W3: the placement-convergence bound. A mismatch that persists this long
/// raises `PLACEMENT_STALE` once per episode and forces a full report
/// re-read/re-emit. `Instant` (monotonic local); the poll count is a secondary
/// progress counter, never a second clock.
const PLACEMENT_STALE_AFTER: Duration = Duration::from_secs(30);
const PLACEMENT_STALE_POLLS: u32 = 30;
/// Persisted operator seam state (also the restart source for the non-suffix gate).
const SEAM_STATE_PATH: &str = "/run/libreqos/seam_state.json";
struct BrokerState {
    segment: Option<SeamSegment>,
    /// A3 (`docs/broker_applied_single_source_card.md` §2): the ONE owner of the
    /// broker's applied belief (the bridge's report = truth; the ack-fold =
    /// interim). `last_applied` / `last_applied_tx` are PROJECTIONS of it — the
    /// owner is the ONLY writer (single-writer by construction).
    applied: applied::AppliedState,
    /// In-flight publish: encoded frames + bookkeeping.
    pending: Option<Pending>,
    /// Generation that terminally failed — never re-emitted until the
    /// artifact's generation changes (the retry-storm fence).
    terminal_fence: Option<String>,
    /// WP5: the desired generation the broker last diffed (the reconciler's input).
    last_desired_generation: Option<String>,
    /// (a) LKG-as-cache (`docs/seam_lkg_restart_and_arms_work_order.md` item 2):
    /// the FULL desired world's content key (`content_key(&desired)`), advertised
    /// so the bridge's cache-match check needs no bridge-side fold. `None` until
    /// the first artifact read.
    last_desired_world_key: Option<String>,
    /// W3 placement-convergence bound state (monotonic `Instant`). A mismatch
    /// starts `since`; at the bound we alert once and force a report re-read;
    /// adoption clears `since`/`reported` but keeps the episode counter.
    placement_stale_since: Option<Instant>,
    placement_stale_reported: bool,
    placement_stale_episodes: u64,
    /// Secondary progress counter (30 polls); never a second clock.
    placement_stale_polls: u32,
    /// Card (`docs/duplicate_mapping_alerts_card.md`): the mapping IDENTITIES
    /// currently surfaced as a `DUPLICATE_MAPPING_IDENTITY` alert (bound to >1
    /// circuit). Tracked so `clear_by_identity` fires when one resolves — the
    /// issue TTL is 24h, so clear-on-resolve is load-bearing.
    duplicate_mapping_alerts: BTreeSet<String>,
    /// L2 (`docs/control_plane_structural_convergence_card.md` §3): the
    /// structurally HELD op identities. A structural reject QUARANTINES the
    /// offending op(s) instead of freezing the world; the appliable projection
    /// (`desired − held`) keeps publishing rates and unaffected structural work.
    /// This replaces the old `failed_structural` world-freeze key.
    held_ops: BTreeSet<translate::HeldOp>,
    /// The desired structural identity at hold time (L2-5). When the desired
    /// identity CHANGES the held set is cleared so the quarantined op is
    /// re-attempted (it may now be appliable); a re-attach also clears it.
    held_structural_key: Option<String>,
    /// CARD §2: the bounded auto-retry deadline for the held set — at/after this
    /// the held op is re-attempted (dropped for one diff). `None` = no retry due.
    held_retry_at: Option<Instant>,
    /// URGENT: auto-retry attempts used for the current hold (capped at
    /// `HELD_RETRY_MAX` so a genuinely-unappliable op is not re-emitted forever).
    held_retries: u32,
    /// `lqos-74t.54`: the last structural-remove capture — the FULL removed set,
    /// the bridge dense-table size, the tail-contiguity verdict, and the
    /// non-suffix remainder (diagnostic since 2026-12-10: it is emitted, not
    /// held). Surfaced by the ALWAYS-ON capture and persisted in SEAM_STATE.
    ///
    /// LIFECYCLE (review REV-D4): written by the tick that diffs a NON-EMPTY
    /// removed set, whatever its shape — the capture is published every tick,
    /// not only when it is logged. It therefore SURVIVES the convergence of the
    /// emit (its ack, the post-rebuild report, an empty later diff still holding
    /// the same applied world) and is cleared only by a tick whose diff carries
    /// NO removals. It stores no timestamp: "when" is not part of the capture,
    /// and the tick's log-once gate compares the capture by value, nothing else.
    last_removal: Option<RemovalCapture>,
    /// §`lqos-74t.12` (DRIVER wave-1): NEW sites DEFERRED because no circuit
    /// rides them (a pure-site create has zero dataplane effect). The value is
    /// the site's FIRST-SEEN unix second, so the operator surface can show how
    /// long the desired≠applied POLICY gap has aged (never silent).
    deferred_sites: BTreeMap<String, u64>,
    /// §`lqos-74t.13`/`.15`(d): applied SITES DEFERRED for retirement because
    /// the applied subtree still bears a circuit (the bridge's
    /// `RetireWithCircuits` gate runs pre-delta). The value is the site's
    /// FIRST-SEEN unix second (same surface as `deferred_sites`).
    deferred_retires: BTreeMap<String, u64>,
    /// R3c-2: the bridge's authoritative slot order (from the adopted
    /// report). `None` = not carried — semantic_diff falls back to the
    /// baseline's own order and the drain key warns.
    slot_order: Option<Vec<String>>,
    /// R3: the analytics socket path (the applied-state report source).    /// `None` = the [dataplane_bridge] section is unconfigured — the
    /// adoption arm is inert and every attach falls back to full
    /// re-emit (exactly today's posture).
    socket_path: Option<std::path::PathBuf>,
    /// Stat identity of the last successfully parsed artifact
    /// (review fix 3: skip the re-read/re-parse while mtime+size are
    /// unchanged — a size-stable same-mtime rewrite is re-picked-up on
    /// the NEXT change; the poll is 2s and the artifact is
    /// compiler-published).
    ///
    /// W1: the parsed world is SHARED, never deep-cloned — every reader takes
    /// the `Arc` (a refcount bump) and only reads. W2: the raw content key is
    /// stored BESIDE the parse that produced it, so the idle tick no longer
    /// rebuilds it twice per 2s (a key computed from anything else could
    /// desynchronize from the cached world; this one cannot).
    artifact_cache: Option<(std::time::SystemTime, u64, Arc<CachedArtifact>)>,
    /// The bad-layout attach warning was already surfaced (review fix
    /// 5: once, not every 10s). Reset on a successful attach.
    bad_layout_reported: bool,
    attach_polls: u32,
    /// Ghost-segment idle-liveness poll counter (fix shape (i)): advances
    /// only while attached AND idle; a replaced seam drops `segment` to
    /// None so the attach poll above recovers. Distinct from
    /// `attach_polls` (which only advances while absent).
    liveness_polls: u32,
    /// A replaced seam awaiting re-attach (see [`SeamReplaced`]).
    seam_replaced: Option<SeamReplaced>,
    /// C3(b): consecutive terminal rejects (reset on an APPLIED ack). Bounds a
    /// reject/retry churn with a growing backoff instead of a per-tick storm.
    rejects_consecutive: u32,
    /// C3(b): while set in the future, the actor skips starting a new publish.
    backoff_until: Option<std::time::Instant>,
    /// A3 cadence (`docs/broker_applied_single_source_card.md` §2 criterion 2):
    /// the next time the applied-state REPORT is re-read (reconcile the interim
    /// ack-fold against the bridge's truth). `None` = not yet armed.
    report_reread_at: Option<Instant>,
    /// A3 cadence: a terminal reject (or the A1 no-base HOLD) marks a re-read
    /// DUE immediately — the minimum cadence (read after a reject).
    report_reread_due: bool,
    /// `lqos-8h8`: the `[maintenance_window]` gate config.
    maintenance: lqos_config::MaintenanceWindowConfig,
    /// `lqos-8h8`: the RESOLVED site TZ (`None` = server-local).
    maintenance_tz: Option<chrono_tz::Tz>,
    /// `lqos-8h8`: the operator's `LIBREQOS_DPDK_BULK_GENERATION_THRESHOLD`
    /// override (the SAME value the producer uses — R-OVERRIDE-PARITY).
    maintenance_override_ops: Option<usize>,
    /// `lqos-8h8`: the currently-HELD pause-class publish (the pending surface +
    /// the force clock). `None` = nothing held (window open / pause-free).
    deferred_maintenance: Option<maintenance::DeferredMaintenance>,
    /// Earliest hold timestamp preserved across failed forced/`apply_now` emits
    /// so a rejected forced attempt neither resets `force_apply_hours` nor
    /// re-suppresses `PLACEMENT_STALE`. Cleared on convergence/open/pause-free.
    maintenance_force_origin_unix: Option<u64>,
    /// `lqos-8h8` (c): a one-shot operator APPLY-NOW (bypasses the window once
    /// for the currently-held change).
    apply_now: bool,
    /// `lqos-8h8` (c): the time-boxed GLOBAL break-glass expiry (unix seconds).
    break_glass_until_unix: Option<u64>,
    /// `lqos-8h8` (c): the operator OVERRIDE control file (polled each tick;
    /// written by the WS handler — the broker owns a single-threaded state, so
    /// the file is the seam, like the artifact).
    maintenance_control_path: Option<std::path::PathBuf>,
    /// Issue #339 U1: the operator's validated block list, in operator order.
    /// Every emitted transaction re-sends it in full; the diff reads it from
    /// here so it never touches the process-global config (review REV-C4).
    ///
    /// Issue #339 U3 (A2): this is a RESOLVED CACHE, refreshed from
    /// [`Self::block_list_source`] at the top of every step — the list is read
    /// at the EMIT boundary, not captured when the broker thread starts, so an
    /// operator edit reaches the bridge without an lqosd restart.
    blocked_prefixes: Vec<lqos_config::BlockedPrefix>,
    /// Issue #339 U3 (A2): where `blocked_prefixes` is read from — the live
    /// process config in production, a fixed list in tests (hermetic).
    block_list_source: BlockListSource,
    /// Issue #339 U3 (A2): a config LOAD failure was already reported (one
    /// line, not one per 2 s step). Reset by the next successful read.
    block_list_load_failed: bool,
}

/// Issue #339 U3 (A2): where the broker's DESIRED block list comes from.
///
/// The list is operator CONFIG, so it is read at the EMIT boundary. `lqosd`
/// invalidates the process-global config cache on every config write, so the
/// next step sees an edit; a transient load failure keeps the previous list
/// (never publish an empty list by accident — that would CLEAR the operator's
/// block table).
pub(crate) enum BlockListSource {
    /// Production: the live process config, re-read on every step.
    Live,
    /// Tests: a fixed list — no process-global config read.
    #[cfg(test)]
    Fixed(Vec<lqos_config::BlockedPrefix>),
}

impl BrokerState {
    /// C3(b): record a terminal reject; once consecutive rejects reach the
    /// threshold, arm an exponentially-growing, capped backoff.
    fn record_reject(&mut self) {
        self.rejects_consecutive = self.rejects_consecutive.saturating_add(1);
        if self.rejects_consecutive >= REJECT_BACKOFF_THRESHOLD {
            let extra = self.rejects_consecutive - REJECT_BACKOFF_THRESHOLD;
            let factor = 1u32 << extra.min(16);
            let backoff = REJECT_BACKOFF_BASE
                .saturating_mul(factor)
                .min(REJECT_BACKOFF_MAX);
            self.backoff_until = Some(std::time::Instant::now() + backoff);
            warn!(
                rejects = self.rejects_consecutive,
                backoff_secs = backoff.as_secs(),
                "Bridge broker: consecutive-reject backoff armed (the control channel is \
                 not converging; the outage-containment churn alarm also fires)"
            );
        }
    }

    /// C3(b): an APPLIED ack is convergence — reset the reject backoff.
    fn record_applied_reset(&mut self) {
        self.rejects_consecutive = 0;
        self.backoff_until = None;
    }
}

#[derive(Clone)]
struct Pending {
    /// Frames of the IN-FLIGHT transaction (the sequence front).
    frames: Vec<Vec<u8>>,
    /// Frames already written to the ring. PUSH-ONCE (review fix 1):
    /// written frames are never re-pushed while waiting — a re-push
    /// would queue a duplicate publish and misattribute its stale ack
    /// to the NEXT transaction. Resumes mid-batch after a ring-full
    /// PushError; resets only on a fresh encode (next sequence tx) or
    /// an ATTEMPT_EXHAUSTED ack (which proves the bridge consumed the
    /// attempt).
    pushed: usize,
    /// True once every frame is in the ring: wait-only until an ack
    /// resolves (no re-push on ack silence — the bridge may still be
    /// processing).
    awaiting_ack: bool,
    generation: String,
    /// The desired world's structural identity at emit time; recorded as the
    /// held-structure key when this publish terminally rejects as structural.
    structural_key: String,
    /// L2-1 (segment bookkeeping): the IN-FLIGHT segment's transaction content,
    /// so a structural reject can name the offending op identity.
    current_tx: DataplaneTransaction,
    /// E3b bookkeeping: this transaction's 1-based position in the
    /// compliance sequence and the sequence length (for the operator
    /// progress surface).
    seq_pos: usize,
    seq_len: usize,
    /// Baseline the CURRENT in-flight transaction advances to on
    /// Applied.
    applied_after_current: DataplaneTransaction,
    /// `lqos-101`: the DESIRED world key carried on THIS transaction's frames
    /// (captured at encode from `state.last_desired_world_key`). The ack-fold
    /// uses it UNCONDITIONALLY, so a mid-flight artifact advance cannot relabel
    /// the applied world with the superseded/current-wrong key. `None` = a
    /// publish with no frame key (sequence/replay/tests) ⇒ folded fallback.
    desired_key: Option<String>,
    attempt_retries: u32,
    ack_timeouts: u32,
}

static STARTED: OnceLock<()> = OnceLock::new();

/// WP2 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md`): the TERMINAL fence
/// decision. A NON-structural terminal failure (bad frame / malformed / version
/// / envelope) fences the **STRUCTURAL identity** — NEVER the shaping generation
/// and NEVER the rate-inclusive `content_key`. So a **RATE-ONLY churn does NOT
/// clear the fence** (no re-emit storm), while a legitimate **STRUCTURAL** change
/// does (the broker retries it exactly once).
fn terminal_fenced(fence: Option<&str>, desired_structural: &str) -> bool {
    fence.is_some_and(|f| f == desired_structural)
}

/// #4 (`docs/control_plane_simplification_card.md` §4c; the reviewer's
/// `docs/resolved_posture_spec.md`): resolve + EMIT the RESOLVED semantic
/// posture at boot. OBSERVE BEFORE COLLAPSE — this lands + runs on `.12` before
/// any knob is collapsed. The field set is pinned by `posture::tests`.
fn log_resolved_posture(config: &lqos_config::Config) {
    let input = posture::PostureInput {
        queue_mode_observe: config.queues.queue_mode.is_observe(),
        dataplane_bridge_present: config.dataplane_bridge.is_some(),
    };
    posture::log_posture(&posture::resolve_posture(input));
}

/// Starts the bridge broker actor (idempotent; named thread per the
/// lqosd actor convention). Inert under `queue_mode=observe`.
/// (a) LKG-as-cache (`docs/seam_lkg_restart_and_arms_work_order.md` item 2): the
/// desired tx-file IS the boot manifest and the source the live R3 rebuild reads.
/// When it is ABSENT at lqosd startup (a fresh box), materialize it from the
/// current effective topology so a cold bridge + the armed R3 always have the
/// FULL desired. An EXISTING file is left to the topology thread's first round
/// (the bridge's structural-identity compare handles a stale world with a
/// rebuild); the build below validates and refuses an invalid world, so a
/// failure leaves no partial manifest.
fn ensure_desired_boot_manifest(config: &lqos_config::Config, artifact_path: &std::path::Path) {
    if artifact_path.exists() {
        return;
    }
    let canonical = lqos_topology::load_canonical_topology_state(config);
    let overrides = match lqos_overrides::TopologyOverridesFile::load() {
        Ok(overrides) => overrides,
        Err(error) => {
            warn!("bridge-broker: startup boot-manifest overrides load failed: {error:#}");
            return;
        }
    };
    let health = lqos_config::TopologyAttachmentHealthStateFile::default();
    match lqos_topology::build_effective_topology_artifacts_from_canonical_with_runtime_queue_context(
        config,
        &canonical,
        &overrides,
        &health,
    ) {
        Ok(artifacts) => match lqos_topology::publish_effective_topology_artifacts(config, &artifacts)
        {
            Ok(()) => info!(
                path = %artifact_path.display(),
                "bridge-broker: materialized the desired boot manifest at lqosd startup"
            ),
            Err(error) => {
                warn!(
                    path = %artifact_path.display(),
                    "bridge-broker: startup boot-manifest publish failed: {error:#}"
                )
            }
        },
        Err(errors) => warn!(
            "bridge-broker: startup boot-manifest build refused: {}",
            errors.join(" | ")
        ),
    }
}

/// `lqosd --print-applied-report [--socket PATH] [--artifact PATH]`: a read-only probe for the
/// PLACEMENT_STALE identity terms. Fetches the bridge's applied-state report
/// ONCE (the same request the broker's cadence re-read makes), adopts it into
/// a scratch [`applied::AppliedState`], and prints the identity verdict against
/// the desired artifact as JSON. Writes nothing; needs root (the analytics
/// socket). The same-generation divergence term needs two reads, so a single
/// probe cannot show it. Returns the process exit code.
/// Probe-only: the first owner-table row that `owner_tables_from_report`
/// would reject, with the term it fails. Read-only; never used by the broker.
struct RejectedOwnerRow {
    index: usize,
    name: String,
    owner: u16,
    slot: u64,
    failed: &'static str,
    in_report_leaves: bool,
}

fn upsert_names(tx: &DataplaneTransaction) -> std::collections::BTreeSet<&str> {
    tx.leaf_ops
        .iter()
        .filter_map(|op| match op {
            lqos_dataplane_types::DataplaneLeafOp::Upsert { circuit_id, .. } => {
                Some(circuit_id.as_str())
            }
            _ => None,
        })
        .collect()
}

fn first_rejected_owner_row(
    tx: &DataplaneTransaction,
    order: Option<&[String]>,
    owners: Option<&[u16]>,
    slot_numbers: Option<&[u64]>,
) -> Option<RejectedOwnerRow> {
    let (order, owners, slot_numbers) = (order?, owners?, slot_numbers?);
    let leaves = upsert_names(tx);
    let mut seen = std::collections::BTreeSet::new();
    let mut previous: Option<u64> = None;
    for (index, ((name, owner), slot)) in order
        .iter()
        .zip(owners.iter())
        .zip(slot_numbers.iter())
        .enumerate()
    {
        let in_report_leaves = leaves.contains(name.as_str());
        let failed = if name.is_empty() {
            Some("empty name")
        } else if !seen.insert(name.as_str()) {
            Some("duplicate name")
        } else if !in_report_leaves {
            Some("name not an applied leaf")
        } else if *owner == u16::MAX {
            Some("owner unplaced (u16::MAX)")
        } else if *slot == 0 || *slot == u64::MAX {
            Some("slot 0 or u64::MAX")
        } else if previous.is_some_and(|p| *slot <= p) {
            Some("slot not increasing")
        } else {
            None
        };
        if let Some(failed) = failed {
            return Some(RejectedOwnerRow {
                index,
                name: name.clone(),
                owner: *owner,
                slot: *slot,
                failed,
                in_report_leaves,
            });
        }
        previous = Some(*slot);
    }
    None
}

pub fn print_applied_report(socket_override: Option<PathBuf>, artifact_override: Option<PathBuf>) -> i32 {
    // With BOTH paths given the probe never loads the config: `load_config`
    // can write migration stamps, and the probe must be read-only by
    // construction on a production host.
    let config = if socket_override.is_some() && artifact_override.is_some() {
        None
    } else {
        match lqos_config::load_config() {
            Ok(config) => Some(config),
            Err(error) => {
                println!("{}", serde_json::json!({ "error": format!("config: {error:?}") }));
                return 1;
            }
        }
    };
    let Some(socket) = socket_override.or_else(|| {
        config
            .as_deref()
            .and_then(crate::bridge_analytics::analytics_socket_path_if_active)
    }) else {
        println!(
            "{}",
            serde_json::json!({
                "error": "no analytics socket; pass --socket PATH (the LIBREQOS_ANALYTICS_SOCKET \
                          value from `systemctl show libreqos-lqosd -p Environment`)"
            })
        );
        return 1;
    };
    let Some(artifact_path) = artifact_override
        .or_else(|| config.as_deref().map(topology_dataplane_transaction_path))
    else {
        println!("{}", serde_json::json!({ "error": "no desired artifact path" }));
        return 1;
    };
    let (tx, content_key, desired_world_content_key, slot_order, owners, slot_numbers) =
        match adopt_bridge_baseline(&socket) {
            AdoptedBaseline::Report {
                tx,
                content_key,
                desired_world_content_key,
                slot_order,
                owners,
                slot_numbers,
                workers: _,
            } => (tx, content_key, desired_world_content_key, slot_order, owners, slot_numbers),
            AdoptedBaseline::Unavailable(reason) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "error": format!("the bridge's applied-state report is unavailable: {reason}"),
                        "socket": socket.display().to_string(),
                    })
                );
                return 1;
            }
        };
    let content_key = if content_key.is_empty() {
        translate::content_key(&tx)
    } else {
        content_key
    };
    let desired_world_content_key = if desired_world_content_key.is_empty() {
        content_key.clone()
    } else {
        desired_world_content_key
    };
    let numbers = slot_numbers.clone().unwrap_or_default();
    let numbers_increasing = numbers.windows(2).all(|pair| pair[0] < pair[1]);
    let first_out_of_order = numbers
        .windows(2)
        .position(|pair| pair[0] >= pair[1])
        .map(|index| (index + 1, numbers[index], numbers[index + 1]));
    let first_rejected_row = first_rejected_owner_row(
        &tx,
        slot_order.as_deref(),
        owners.as_deref(),
        slot_numbers.as_deref(),
    );
    let report_generation = tx.generation.clone();
    let report_leaves = tx.leaf_ops.len();
    let order_len = slot_order.as_ref().map(Vec::len);
    let owners_len = owners.as_ref().map(Vec::len);
    let reported = applied::AppliedGeneration {
        generation: tx.generation.clone(),
        content_key: content_key.clone(),
        desired_world_content_key: Some(desired_world_content_key.clone()),
        slot_order,
        owners,
        slot_numbers,
    };
    let desired = std::fs::read_to_string(&artifact_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<DataplaneTransaction>(&raw).ok());
    let mut scratch = applied::AppliedState::default();
    scratch.adopt(reported, tx, desired.as_ref());
    let desired_json = desired.as_ref().map(|desired| {
        serde_json::json!({
            "generation": desired.generation,
            "content_key": translate::content_key(desired),
            "leaf_ops": desired.leaf_ops.len(),
        })
    });
    let verdict = match desired.as_ref() {
        Some(desired) => match placement_identity_check(&scratch, desired) {
            Ok(()) => "converged".to_string(),
            Err(mismatch) => mismatch.to_string(),
        },
        None => format!("desired artifact {} unreadable", artifact_path.display()),
    };
    let keys_equal = desired
        .as_ref()
        .map(|desired| translate::content_key(desired) == desired_world_content_key);
    let report = serde_json::json!({
        "socket": socket.display().to_string(),
        "report": {
            "generation": report_generation,
            "content_key": content_key,
            "desired_world_content_key": desired_world_content_key,
            "leaf_ops": report_leaves,
            "slot_order": order_len,
            "slot_numbers": numbers.len(),
            "owners": owners_len,
            "slot_numbers_increasing": numbers_increasing,
            "first_out_of_order": first_out_of_order,
            "slot_numbers_min": numbers.iter().min(),
            "slot_numbers_max": numbers.iter().max(),
        },
        "adopted": {
            "owners_reported": scratch.owners_reported(),
            "owner_map": scratch.owners().len(),
            "owner_table": scratch.slot_owners().len(),
        },
        "first_rejected_row": first_rejected_row.map(|row| {
            let in_desired = desired.as_ref().map(|d| upsert_names(d).contains(row.name.as_str()));
            serde_json::json!({
                "index": row.index,
                "name": row.name,
                "owner": row.owner,
                "slot": row.slot,
                "failed": row.failed,
                "name_in_report_leaves": row.in_report_leaves,
                "name_in_desired_leaves": in_desired,
            })
        }),
        "desired": desired_json,
        "desired_key_equals_report_desired_key": keys_equal,
        "identity": verdict,
        "note": "the same-generation divergence term needs two reads; one probe cannot show it",
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
    );
    0
}

pub fn start_bridge_broker(
    config: &lqos_config::Config,
    peer_activity: Option<Arc<PeerActivity>>,
) {
    if STARTED.set(()).is_err() {
        return;
    }
    if config.queues.queue_mode.is_observe() {
        info!(
            "Bridge broker inert: queue_mode=observe — the product emits nothing \
             in the observe posture (no seam traffic)"
        );
        return;
    }
    let artifact_path = topology_dataplane_transaction_path(config);
    // (a) LKG-as-cache boot manifest (`docs/seam_lkg_restart_and_arms_work_order.md`
    // item 2): the broker starts BEFORE the topology thread, so guarantee the
    // desired artifact exists for a cold bridge boot + the live R3 rebuild.
    ensure_desired_boot_manifest(config, &artifact_path);
    // R3 (remove_lpm_completeness_card §R3): the analytics socket path —
    // the attach-baseline report rides the same socket the analytics
    // actor and the Supervisor already use (env wins, then config).
    // AUDIT FIX (the coordinator rev 4766): the BROKER must be ENV-AWARE like the actor
    // (`bridge_analytics/mod.rs:621`) and the supervisor (`bridge_supervisor.rs:99`)
    // — `analytics_socket_path` reads LIBREQOS_ANALYTICS_SOCKET FIRST, so build
    // settings even when `[dataplane_bridge]` is absent (jackrabbit sets only
    // `[bridge]` + the env). Previously this was None ⇒ the adopt was skipped ⇒
    // the attach reset the base to None, the full world re-emitted, and the
    // bridge refused the live multi-add. None only when NEITHER the section NOR
    // the env is present (the adopt is inert anyway).
    // R1 (the reviewer rev 4765): use the SINGLE shared owner so the broker, the
    // analytics actor, and the supervisor gates cannot diverge again.
    let socket_path = crate::bridge_analytics::analytics_socket_path_if_active(config);
    // #4 (`docs/control_plane_simplification_card.md`): the RESOLVED semantic
    // posture — every semantic knob the broker reads logs its RESOLVED value at
    // boot (observed, never inferred), so "which drop-in won?" is answerable
    // from the log. OBSERVE BEFORE COLLAPSE.
    log_resolved_posture(config);
    let maintenance = config.maintenance_window.clone();
    // R-OVERRIDE-PARITY: the SAME producer override the shape predicates use.
    let maintenance_override_ops = std::env::var("LIBREQOS_DPDK_BULK_GENERATION_THRESHOLD")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok());
    // Issue #339 U3 (A2): the block list is NOT captured here. It is operator
    // CONFIG read at the EMIT boundary (`refresh_block_list`), so a list-only
    // edit reaches the bridge without restarting lqosd (the U1 start-capture
    // was a testability trade, and it is retired).
    std::thread::Builder::new()
        .name("bridge-broker".into())
        .spawn(move || {
            actor(
                artifact_path,
                socket_path,
                maintenance,
                maintenance_override_ops,
                peer_activity,
            )
        })
        .map(|_| ())
        .unwrap_or_else(|err| {
            // Review fix 4: a dead broker must not be one log line and
            // silence — surface it as an operator-visible urgent.
            error!("Failed to spawn bridge broker: {err:?}");
            urgent::submit(
                UrgentSource::System,
                UrgentSeverity::Error,
                "BRIDGE_BROKER_NOT_SPAWNED".to_string(),
                format!(
                    "The shaping sync worker could not start ({err}). Configuration updates \
                     will not be applied to the dataplane until lqosd is restarted."
                ),
                None,
                Some("bridge-broker:spawn".to_string()),
            );
        });
}

/// C2: cumulative `(applied, rejected)` publish-ack counters for the outage
/// monitor's churn tripwire. Cold-path; no per-packet cost.
pub(crate) fn churn_counters() -> (u64, u64) {
    ack_map::churn_counters()
}

/// L4 (`docs/control_plane_structural_convergence_card.md` §5): the operator
/// convergence snapshot the Bridge page consumes. Written by the broker actor
/// each tick (cold path); read by the WS `BridgeConvergence` request.
/// §`lqos-74t.12`: one deferred pure-site create — its id and how long the
/// deferral has aged (the operator-visible "my change didn't take yet").
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeferredSite {
    /// The site inner node id.
    pub site_id: String,
    /// Seconds since the site was first deferred.
    pub age_seconds: u64,
}

/// `lqos-8h8`: the pending-surface form of a HELD maintenance-window publish.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeferredMaintenanceStatus {
    /// The human label of the held pause class.
    pub class: String,
    /// Unix seconds the held change was FIRST deferred (the force clock).
    pub first_deferred_unix: u64,
    /// The op count of the currently-held COALESCED net delta.
    pub held_ops: usize,
    /// Whether the `force_apply_hours` bound has fired for this hold.
    pub forced: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemovalCapture {
    /// The FULL desired removed-circuit set (sorted).
    #[serde(default)]
    pub removed: Vec<String>,
    /// The slot-table NAME count — the engine's `owners.len()-1` (the reserved
    /// best-effort slot 0 is not a removable target) — so a readout is not
    /// misread as the tail id. The removable tail id is the LAST entry of the
    /// composed order.
    #[serde(default)]
    pub slot_table_len: usize,
    /// True when a bridge slot table was available (the suffix verdict is
    /// authoritative only then; absent, the producer kept legacy emission).
    #[serde(default)]
    pub slot_order_available: bool,
    /// Tail-contiguity verdict: `removed` is one contiguous run at the TAIL of
    /// the adopted slot order (vacuously true for an empty set). It is NOT a
    /// claim that the transaction applies incrementally — a multi-element run,
    /// and any mixed add+remove delta, take the bridge's forced cold rebuild.
    /// Diagnostic only since 2026-12-10 (#1189): the full set is emitted either
    /// way (see `is_single_tail_remove_shape` for the one shape the tick names).
    #[serde(default)]
    pub suffix: bool,
    /// The `removed` members outside the tail-contiguous run, in name order.
    /// Not incrementally appliable — the bridge takes the forced-R3 (cold
    /// rebuild) route for them. They ARE emitted (2026-12-10, issue #1189:
    /// holding them desynced the world permanently).
    #[serde(default)]
    pub non_suffix: Vec<String>,
}

/// The ONE removal shape the tick's log decision names: a KNOWN slot order, a
/// tail-contiguous captured set, and exactly ONE removal. It describes the
/// capture — it does NOT promise that the delta applies in place (the engine's
/// own gates and a mixed add+remove delta still route to the forced rebuild).
fn is_single_tail_remove_shape(capture: &RemovalCapture) -> bool {
    capture.slot_order_available && capture.suffix && capture.removed.len() == 1
}

/// What the tick logs for one structural-remove capture (issue #1189, REV-T1).
///
/// This is the whole log DECISION, split out of the tick so it is testable
/// without a broker: the tick still publishes the capture on every tick, and
/// stores it regardless of the verdict here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalLogDecision {
    /// Log nothing: an empty capture, or the SAME capture as the previous tick
    /// (the emitted remove is still in flight, or the rebuild is converging —
    /// a routine transient must not log every tick).
    NoLog,
    /// `info!`: one removal, tail-contiguous in a KNOWN slot order — the one
    /// shape the tick names.
    SingleTailRemove,
    /// `warn!`: any other shape with a KNOWN slot order — an interior member,
    /// two or more removals (even a clean tail run), a mixed delta. The bridge
    /// converges it through its forced cold rebuild (R3).
    RebuildShaped,
    /// `warn!`: no slot table was available, so tail-ness is UNKNOWN and no
    /// convergence route may be claimed for this capture.
    UnknownWithoutSlotTable,
}

/// The tick's structural-remove log decision. PURE: it reads the capture and
/// the previous tick's capture, and nothing else. Slot-table availability is
/// the capture's own `slot_order_available` (the producer fills it), so it is
/// not a separate argument.
fn removal_log_decision(
    capture: &RemovalCapture,
    previous: Option<&RemovalCapture>,
) -> RemovalLogDecision {
    if capture.removed.is_empty() || previous == Some(capture) {
        return RemovalLogDecision::NoLog;
    }
    if is_single_tail_remove_shape(capture) {
        RemovalLogDecision::SingleTailRemove
    } else if capture.slot_order_available {
        RemovalLogDecision::RebuildShaped
    } else {
        RemovalLogDecision::UnknownWithoutSlotTable
    }
}

impl Default for RemovalCapture {
    fn default() -> Self {
        Self {
            removed: Vec::new(),
            slot_table_len: 0,
            slot_order_available: false,
            suffix: true,
            non_suffix: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct BridgeConvergenceSnapshot {
    /// `healthy` | `converging` | `held`.
    pub state: String,
    /// The held op(s) in OPERATOR language (L2 quarantine), deduped.
    pub held: Vec<String>,
    /// Unix seconds the current hold latched (`None` when healthy).
    pub held_since_unix: Option<u64>,
    /// The last APPLIED world's content key.
    pub applied_generation: Option<String>,
    /// Unix seconds the applied key last changed.
    pub last_applied_unix: Option<u64>,
    /// Card (`docs/seam_state_truthfulness_card.md`): Unix seconds this snapshot
    /// was persisted. The file is only as fresh as the last broker tick, so a
    /// reader can see STALENESS. Additive (`#[serde(default)]`) so an older
    /// snapshot still parses; always `>= last_applied_unix`.
    #[serde(default)]
    pub written_at_unix: u64,
    /// A2 (`docs/broker_applied_single_source_card.md` §2): the PROVENANCE of
    /// the current applied belief — `BASE_ADOPT` (the report = truth) |
    /// `BASE_ACK_FOLD` (interim) | `BASE_RESET_NONE` (no belief) | `None`
    /// (never set). An operator can tell an ADOPTED base from a FOLDED one.
    #[serde(default)]
    pub applied_provenance: Option<String>,
    /// A2: the last report OVERRODE a diverging interim ack-fold (the report
    /// WINS; surfaced). Repeats mean the ack-fold is drifting.
    #[serde(default)]
    pub applied_diverged: bool,
    /// A2: the resolved CAPABILITY the broker advertises (what the dataplane can
    /// apply live) — the DRIVER's contractual set.
    #[serde(default)]
    pub capability: Option<applied::BridgeCapability>,
    /// §`lqos-74t.12`: the sites DEFERRED because no circuit rides them yet (the
    /// desired≠applied POLICY gap), with the site's age in seconds. First-class
    /// and never silent (the OBS-1 lesson). Additive (`serde(default)`).
    #[serde(default)]
    pub deferred_sites: Vec<DeferredSite>,
    /// §`lqos-74t.13`/`.15`(d): applied sites DEFERRED for retirement because
    /// their applied subtree still bears circuits, with the age in seconds.
    /// Additive (`serde(default)`).
    #[serde(default)]
    pub deferred_retires: Vec<DeferredSite>,
    /// `lqos-8h8`: the currently-HELD maintenance-window pause-class publish
    /// (the pending banner). `None` = nothing held. Additive (`serde(default)`).
    #[serde(default)]
    pub deferred_maintenance: Option<DeferredMaintenanceStatus>,
    /// WP5 (`docs/control_plane_seam_program.md`): the RECONCILIATION state — a
    /// COMPANION to `RESOLVED_POSTURE` (not the config posture). The desired
    /// generation (the reconciler's input).
    #[serde(default)]
    pub desired_generation: Option<String>,
    /// (a) LKG-as-cache: the FULL desired world's content key
    /// (`content_key(&desired)`) — the bridge's cache-match label, so the boot
    /// verify needs no bridge-side fold. `None` until the first artifact read.
    #[serde(default)]
    pub desired_world_content_key: Option<String>,
    /// WP5: the pending sequence cursor (generation + `seq_pos/seq_len`) — `None` when idle.
    #[serde(default)]
    pub pending: Option<String>,
    /// WP5: the last typed reject (the outcome reason + the generation).
    #[serde(default)]
    pub last_reject: Option<String>,
    /// `lqos-74t.54`: the last structural-remove capture — the FULL removed set,
    /// the bridge dense-table size, the tail-contiguity verdict, and the
    /// non-suffix remainder (diagnostic since 2026-12-10: it is emitted, not
    /// held). Additive (`serde(default)`); answers suffix-ness at the next
    /// occurrence without re-instrumenting.
    ///
    /// It is a COPY of `BrokerState::last_removal` taken when the snapshot is
    /// written — the same lifecycle (set on a non-empty capture, survives the
    /// emit's convergence, cleared by the next removal-free diff) and, like it,
    /// no timestamp.
    #[serde(default)]
    pub last_removal: Option<RemovalCapture>,
    /// W3: placement convergence age (ms) and episode count — the operator
    /// surface for a `PLACEMENT_STALE` alert. Additive.
    #[serde(default)]
    pub placement_stale_age_ms: Option<u64>,
    #[serde(default)]
    pub placement_stale_episodes: u64,
}

static CONVERGENCE_SNAPSHOT: OnceLock<Mutex<BridgeConvergenceSnapshot>> = OnceLock::new();

fn convergence_slot() -> &'static Mutex<BridgeConvergenceSnapshot> {
    CONVERGENCE_SNAPSHOT.get_or_init(|| Mutex::new(BridgeConvergenceSnapshot::default()))
}

/// The current operator convergence snapshot (defaults before the first tick).
pub fn convergence_snapshot() -> BridgeConvergenceSnapshot {
    convergence_slot()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// `lqos-74t.118.2`: the read-only CPU & Workers snapshot.
//
// lqosd owns the broker's applied world + the bridge's worker-affinity report;
// lqos_api owns CPU usage/topology and the OpenAPI contract. The bus carries
// this snapshot as a versioned JSON document (the `ConvergenceState`
// precedent), keeping `lqos_bus` free of analytics_ipc/broker types.
// ---------------------------------------------------------------------------

/// The applied owner view: the leaf rows, inner-parent chain and computed
/// descendant-owner sets for the broker's applied world.
struct OwnerView {
    generation: String,
    rows: Vec<LeafRow>,
    inner_parents: HashMap<String, String>,
    sets: BTreeMap<String, BTreeSet<u16>>,
}

/// Build the owner view from the applied world. `Err` carries the honest-empty
/// reason. A missing owner map is UNAVAILABLE, never an empty supported world.
fn owner_view(applied: &applied::AppliedState) -> Result<OwnerView, &'static str> {
    let Some(tx) = applied.tx() else {
        return Err("no_applied_world");
    };
    let owners = applied.owners();
    if !applied.owners_reported() {
        return Err("owner_map_unavailable");
    }
    let mut leaf_parents: BTreeMap<String, String> = BTreeMap::new();
    for op in &tx.leaf_ops {
        match op {
            DataplaneLeafOp::Upsert {
                circuit_id,
                parent_node_id,
                ..
            } => {
                leaf_parents.insert(circuit_id.clone(), parent_node_id.clone());
            }
            DataplaneLeafOp::Move {
                circuit_id,
                new_parent_node_id,
            } => {
                if let Some(parent) = leaf_parents.get_mut(circuit_id) {
                    *parent = new_parent_node_id.clone();
                }
            }
            DataplaneLeafOp::Remove { circuit_id } => {
                leaf_parents.remove(circuit_id);
            }
        }
    }
    let mut inner_parents: HashMap<String, String> = HashMap::new();
    for op in &tx.inner_ops {
        match op {
            DataplaneInnerOp::Upsert {
                node_id,
                parent_node_id,
                ..
            } => {
                inner_parents.insert(node_id.clone(), parent_node_id.clone());
            }
            DataplaneInnerOp::Move {
                node_id,
                new_parent_node_id,
            } => {
                inner_parents.insert(node_id.clone(), new_parent_node_id.clone());
            }
            DataplaneInnerOp::Remove { node_id } => {
                inner_parents.remove(node_id);
            }
        }
    }
    let rows: Vec<LeafRow> = leaf_parents
        .iter()
        .map(|(circuit_id, parent)| {
            let owner = owners.get(circuit_id).copied().unwrap_or(u16::MAX);
            (circuit_id.clone(), parent.clone(), owner)
        })
        .collect();
    // `lqos-74t.118.2` pin: the `u16::MAX` sentinel is NOT a worker id. Exclude
    // unowned circuits from the node owner sets/crossings entirely; they are
    // counted separately (`unowned_circuits`) and never turn a node into a
    // crossing or appear in `worker_ids`.
    let owned_rows: Vec<LeafRow> = rows
        .iter()
        .filter(|(_, _, owner)| *owner != u16::MAX)
        .cloned()
        .collect();
    let sets = compute_owner_sets(&owned_rows, &inner_parents);
    Ok(OwnerView {
        generation: tx.generation.clone(),
        rows,
        inner_parents,
        sets,
    })
}

fn unavailable_ownership(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "available": false,
        "reason": reason,
        "generation": null,
        "circuits": null,
        "nodes": null,
        "crossings": null,
        "unowned_circuits": null,
    })
}

/// `lqos-74t.118.3`: the operator-view display names, cached ONCE per report
/// (never looked up per row). An absent/empty name is omitted (the UI falls
/// back to the stable id); no empty string is fabricated.
fn display_name_map_from_view(
    view: &lqos_config::TopologyOperatorViewFile,
) -> HashMap<String, String> {
    view.nodes
        .iter()
        .filter_map(|node| {
            let name = node.name.trim();
            if name.is_empty() {
                None
            } else {
                Some((node.id.clone(), name.to_string()))
            }
        })
        .collect()
}

fn display_name_map() -> HashMap<String, String> {
    let Ok(config) = lqos_config::load_config() else {
        return HashMap::new();
    };
    let Ok(view) = lqos_config::TopologyOperatorViewFile::load(config.as_ref()) else {
        return HashMap::new();
    };
    display_name_map_from_view(&view)
}

fn ownership_json(
    applied: &applied::AppliedState,
    names: &HashMap<String, String>,
) -> serde_json::Value {
    let view = match owner_view(applied) {
        Ok(view) => view,
        Err(reason) => return unavailable_ownership(reason),
    };
    let unowned = view
        .rows
        .iter()
        .filter(|(_, _, owner)| *owner == u16::MAX)
        .count();
    let circuits: Vec<serde_json::Value> = view
        .rows
        .iter()
        .map(|(circuit_id, parent_node_id, owner)| {
            serde_json::json!({
                "circuit_id": circuit_id,
                "parent_node_id": parent_node_id,
                "name": names.get(circuit_id.as_str()),
                "worker_id": if *owner == u16::MAX {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(owner)
                },
            })
        })
        .collect();
    let nodes: Vec<serde_json::Value> = view
        .sets
        .iter()
        .map(|(node_id, worker_ids)| {
            serde_json::json!({
                "node_id": node_id,
                "parent_node_id": view.inner_parents.get(node_id),
                "name": names.get(node_id.as_str()),
                "worker_ids": worker_ids.iter().copied().collect::<Vec<u16>>(),
                "crossing": worker_ids.len() > 1,
            })
        })
        .collect();
    let crossings: Vec<String> = crossing_nodes(&view.sets).into_iter().collect();
    serde_json::json!({
        "available": true,
        "reason": null,
        "generation": view.generation,
        "circuits": circuits,
        "nodes": nodes,
        "crossings": crossings,
        "unowned_circuits": unowned,
    })
}

fn unavailable_workers(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "available": false,
        "reason": reason,
        "schema": null,
        "rx_queue_count": null,
        "tx_queue_count": null,
        "counter_support": null,
        "rows": null,
    })
}

fn workers_json(
    applied: &applied::AppliedState,
    report: Option<&WorkerAffinityReport>,
) -> serde_json::Value {
    let Some(report) = report else {
        return unavailable_workers("bridge_report_unavailable");
    };
    let view = owner_view(applied).ok();
    let rows: Vec<serde_json::Value> = report
        .workers
        .iter()
        .map(|worker| {
            let circuit_count = view.as_ref().map(|view| {
                view.rows
                    .iter()
                    .filter(|(_, _, owner)| {
                        *owner != u16::MAX && *owner == worker.worker_id
                    })
                    .count() as u32
            });
            // Cheap pin: count only nodes this worker SOLELY owns (not shared
            // with another worker); a crossing node is not "owned".
            let solely_owned_node_count = view.as_ref().map(|view| {
                view.sets
                    .values()
                    .filter(|owners| owners.len() == 1 && owners.contains(&worker.worker_id))
                    .count() as u32
            });
            serde_json::json!({
                "worker_id": worker.worker_id,
                "lcore_id": worker.lcore_id,
                "numa_node": worker.numa_node,
                "rx_queue_ids": worker.rx_queue_ids.clone(),
                "tx_queue_id": worker.tx_queue_id,
                "shared_tx_queue": worker.shared_tx_queue,
                "circuit_count": circuit_count,
                "solely_owned_node_count": solely_owned_node_count,
                "counters": worker.counters,
                "throughput": null,
                "throughput_support": "unsupported",
                "drops": null,
                "drops_support": "unsupported",
            })
        })
        .collect();
    serde_json::json!({
        "available": true,
        "reason": null,
        "schema": report.schema,
        "rx_queue_count": report.rx_queue_count,
        "tx_queue_count": report.tx_queue_count,
        "counter_support": report.counters,
        "rows": rows,
    })
}

fn moves_json() -> serde_json::Value {
    // v1 has no source: `move_journal` is a pre-move crash oracle cleared on
    // commit, and the bridge's move history is log-only. Honest-empty, never
    // synthesized from logs. The owner-map diff ring is a later optimization.
    //
    // Four-fix item 4 deliberately does NOT fill this section: it is a
    // per-circuit ownership-move ring, while the bridge reports an aggregate
    // last batch. The transport lives in `autobalance_moves_json` below.
    serde_json::json!({
        "available": false,
        "reason": "no_history_source_v1",
        "source": null,
        "since_unix": null,
        "items": null,
    })
}

/// Four-fix item 4: the bridge's move-outcome status file, written atomically
/// by `publish_driver` (`MOVE_STATUS_PATH` on the bridge side). This is the
/// bridge→lqosd transport for the Bridge page's "Recent moves" section; the
/// bridge is the mover, and the broker outcome ring is a different source.
const MOVE_STATUS_PATH: &str = "/run/libreqos/autobalance_moves.json";

pub fn autobalance_moves_json() -> serde_json::Value {
    match std::fs::read_to_string(MOVE_STATUS_PATH) {
        Ok(raw) => parse_move_status(&raw),
        Err(error) => move_status_unavailable(&format!("bridge_move_status_unreadable: {error}")),
    }
}

fn move_status_unavailable(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "available": false,
        "reason": reason,
        "source": null,
        "since_unix": null,
        "enabled": null,
        "last": null,
        "counters": null,
    })
}

/// Parse + validate the bridge's status document. Only the named fields cross
/// the boundary (never raw file content), and an unknown schema is unavailable
/// rather than guessed.
fn parse_move_status(raw: &str) -> serde_json::Value {
    let doc: serde_json::Value = match serde_json::from_str(raw) {
        Ok(doc) => doc,
        Err(_) => return move_status_unavailable("bridge_move_status_unparseable"),
    };
    if doc.get("schema").and_then(|schema| schema.as_u64()) != Some(1) {
        return move_status_unavailable("bridge_move_status_unsupported_schema");
    }
    let last = doc.get("last").and_then(|last| last.as_object()).map(|last| {
        serde_json::json!({
            "at_unix": last.get("at_unix").and_then(|v| v.as_u64()),
            "reason": last.get("reason").and_then(|v| v.as_str()),
            "circuits": last
                .get("circuits")
                .and_then(|v| v.as_array())
                .map(|circuits| circuits.len())
                .unwrap_or(0),
        })
    });
    let counters = |field: &str| {
        doc.get(field)
            .and_then(|v| v.as_object())
            .cloned()
            .map(serde_json::Value::Object)
            .unwrap_or_else(|| serde_json::json!({}))
    };
    serde_json::json!({
        "available": true,
        "reason": null,
        "source": doc
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or("bridge_move_counters"),
        "since_unix": doc.get("since_unix").and_then(|v| v.as_u64()),
        "enabled": doc.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        "last": last,
        "counters": {
            "attempted": doc.get("attempted").and_then(|v| v.as_u64()).unwrap_or(0),
            "completed": doc.get("completed").and_then(|v| v.as_u64()).unwrap_or(0),
            "aborted": counters("aborted"),
            "gated": counters("gated"),
        },
    })
}

#[cfg(test)]
mod cpu_workers_name_tests {
    use super::*;

    #[test]
    fn display_name_map_keeps_names_and_drops_empty_ones() {
        let named: lqos_config::OperatorViewNode = serde_json::from_value(serde_json::json!({
            "id": "site:1",
            "name": "Site One",
            "type": "site"
        }))
        .expect("named node");
        let unnamed: lqos_config::OperatorViewNode = serde_json::from_value(serde_json::json!({
            "id": "site:2",
            "name": "   ",
            "type": "site"
        }))
        .expect("unnamed node");
        let view = lqos_config::TopologyOperatorViewFile {
            nodes: vec![named, unnamed],
            ..Default::default()
        };
        let names = display_name_map_from_view(&view);
        assert_eq!(names.get("site:1").map(String::as_str), Some("Site One"));
        assert!(
            !names.contains_key("site:2"),
            "an empty/whitespace name must fall back to the id, never emit an empty string"
        );
    }
}

fn bridge_json(convergence: &BridgeConvergenceSnapshot) -> serde_json::Value {
    let available = convergence.applied_generation.is_some();
    let configured = crate::node_manager::local_api::dpdk_status::configured_autobalance();
    serde_json::json!({
        "available": available,
        "reason": if available { serde_json::Value::Null } else { serde_json::json!("no_bridge_report") },
        "state": if convergence.state.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!(convergence.state.clone())
        },
        "applied_generation": convergence.applied_generation.clone(),
        "desired_generation": convergence.desired_generation.clone(),
        "applied_provenance": convergence.applied_provenance.clone(),
        "applied_diverged": if available {
            serde_json::json!(convergence.applied_diverged)
        } else {
            serde_json::Value::Null
        },
        "pending": convergence.pending.clone(),
        "last_reject": convergence.last_reject.clone(),
        "deferred_maintenance": serde_json::to_value(&convergence.deferred_maintenance)
            .unwrap_or(serde_json::Value::Null),
        "autobalance": {
            "configured": configured,
            "effective": crate::node_manager::local_api::dpdk_status::effective_autobalance(configured),
            "runtime": serde_json::Value::Null,
            "reason": "log_only",
        },
    })
}

fn cpu_workers_base() -> serde_json::Value {
    cpu_workers_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| {
            serde_json::json!({
                "workers": unavailable_workers("no_bridge_report"),
                "ownership": unavailable_ownership("no_bridge_report"),
                "moves": moves_json(),
            })
        })
}

static CPU_WORKERS_SNAPSHOT: OnceLock<Mutex<Option<serde_json::Value>>> = OnceLock::new();

fn cpu_workers_slot() -> &'static Mutex<Option<serde_json::Value>> {
    CPU_WORKERS_SNAPSHOT.get_or_init(|| Mutex::new(None))
}

/// `lqos-74t.191` P0.1: the APPLIED owner vector indexed by the bridge's
/// slot-table index (`CircuitLiveRow.bridge_circuit_id`). This is a read-only
/// projection of the adopted report's parallel `slot_order`/`owners` table —
/// the detector's only identity input. Empty until a consistent adoption.
static APPLIED_SLOT_OWNERS: OnceLock<Mutex<Vec<u16>>> = OnceLock::new();

/// `lqos-74t.219`: the APPLIED circuit-name table indexed by the bridge's
/// slot-table index (`HostId.circuit_id` on the analytics wire). Sibling of
/// [`APPLIED_SLOT_OWNERS`], from the SAME consistency-gated report. This is
/// the analytics join's fallback for tunnel-only circuits (no IPv4/IPv6 in the
/// shaped-devices catalog). Empty until a consistent adoption; readers must
/// then fail closed (drop the row) rather than guess by numeric/dense position.
///
/// Adoption skew: between the bridge publishing a slot reuse and this broker
/// adopting that report, a row on the reused slot can carry the PREVIOUS
/// occupant's name for one poll. It is bounded and self-correcting (the next
/// adoption replaces the table); it is not a permanent identity. Closing it
/// fully would require a wire slot+incarnation, deliberately out of scope.
static APPLIED_SLOT_CIRCUITS: OnceLock<Mutex<Vec<Option<String>>>> = OnceLock::new();

fn applied_slot_owners_slot() -> &'static Mutex<Vec<u16>> {
    APPLIED_SLOT_OWNERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn applied_slot_circuits_slot() -> &'static Mutex<Vec<Option<String>>> {
    APPLIED_SLOT_CIRCUITS.get_or_init(|| Mutex::new(Vec::new()))
}

/// `lqos-74t.191` P0.1: one circuit's applied placement worker by slot-table
/// index (`bridge_circuit_id`). `None` when the broker has no consistent
/// owner table yet, when the slot is the reserved best-effort slot 0, or
/// when the slot is outside the reported domain. A service id is NEVER
/// accepted here (the v2 attempt's bug).
pub fn applied_owner_of_slot(slot: u64) -> Option<u16> {
    if slot == 0 {
        return None;
    }
    let idx = usize::try_from(slot).ok()?;
    applied_slot_owners_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.get(idx).copied())
        .filter(|owner| *owner < u16::MAX)
}

/// `lqos-74t.219`: ONE snapshot of the slot->circuit table for a whole
/// analytics poll (O(circuits)), so the per-host-row join never takes the
/// broker lock per row. Empty when no consistent report is held.
pub(crate) fn applied_slot_circuits_snapshot() -> Vec<Option<String>> {
    applied_slot_circuits_slot()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// Replace the stored worker/ownership/moves snapshot after an adoption. The
/// bridge section is assembled per request from the convergence snapshot (it
/// changes independently of an adoption).
fn publish_cpu_workers_snapshot(
    applied: &applied::AppliedState,
    workers: Option<WorkerAffinityReport>,
) {
    let names = display_name_map();
    let doc = serde_json::json!({
        "workers": workers_json(applied, workers.as_ref()),
        "ownership": ownership_json(applied, &names),
        "moves": moves_json(),
    });
    if let Ok(mut slot) = cpu_workers_slot().lock() {
        *slot = Some(doc);
    }
    if let Ok(mut owners) = applied_slot_owners_slot().lock() {
        *owners = applied.slot_owners().to_vec();
    }
    if let Ok(mut circuits) = applied_slot_circuits_slot().lock() {
        *circuits = applied.slot_circuits().to_vec();
    }
}

/// Clear the stored snapshot on a re-attach/boot reset; the next adoption
/// repopulates it. Until then the endpoint is explicitly unavailable.
fn clear_cpu_workers_snapshot() {
    if let Ok(mut slot) = cpu_workers_slot().lock() {
        *slot = None;
    }
    if let Ok(mut owners) = applied_slot_owners_slot().lock() {
        owners.clear();
    }
    if let Ok(mut circuits) = applied_slot_circuits_slot().lock() {
        circuits.clear();
    }
}

/// `lqos-74t.118.2`: the bus-facing CPU & Workers document. Versioned; the API
/// parses it into its OpenAPI DTOs. Never blocks the broker actor.
pub fn cpu_workers_json() -> String {
    let base = cpu_workers_base();
    let convergence = convergence_snapshot();
    let doc = serde_json::json!({
        "schema": 1,
        "generated_at_unix": now_unix(),
        "bridge": bridge_json(&convergence),
        "workers": base.get("workers").cloned().unwrap_or(serde_json::Value::Null),
        "ownership": base.get("ownership").cloned().unwrap_or(serde_json::Value::Null),
        "moves": base.get("moves").cloned().unwrap_or(serde_json::Value::Null),
    });
    serde_json::to_string(&doc).unwrap_or_else(|_| "{}".to_string())
}

/// `lqos-8h8`: should this emitted delta be HELD by the maintenance window?
///
/// Returns `true` (HOLD — never publish) iff the delta's DERIVED pause class
/// ([`maintenance::pause_class`]) is non-`None`, the window is CLOSED, the
/// predicted pause exceeds `max_pause_ms`, and the `force_apply_hours` bound has
/// not fired. A PAUSE-FREE delta CLEARS any held change and returns `false`
/// (never deferred — §14 pin 1). Side effects: the held `deferred_maintenance`
/// is refreshed (coalesced) + a one-shot WARN per new hold / a force WARN.
fn maintenance_should_hold(
    state: &mut BrokerState,
    delta: &DataplaneTransaction,
    world: usize,
    desired_key: &str,
) -> bool {
    let class = maintenance::pause_class(
        delta,
        state.applied.tx(),
        world,
        state.maintenance_override_ops,
        state.applied.owners(),
        state.applied.provenance() == Some(applied::BaseProvenance::Report),
        state.applied.block_list().unwrap_or(&[]),
    );
    let Some(class) = class else {
        // PAUSE-FREE: never held.
        state.deferred_maintenance = None;
        state.maintenance_force_origin_unix = None;
        return false;
    };
    let now = now_unix();
    let force_origin = state
        .deferred_maintenance
        .as_ref()
        .map(|held| held.first_deferred_unix)
        .or(state.maintenance_force_origin_unix);
    // Operator OVERRIDES of the gate only (Q9/Q11): a time-boxed GLOBAL
    // break-glass (while it holds) OR a per-change apply-now keyed on the held
    // content key. Both just bypass the window ONCE — the engine's classify
    // still governs the emitted generation.
    let break_glass = state
        .break_glass_until_unix
        .is_some_and(|until| now < until);
    let apply_now = state.apply_now;
    if apply_now {
        warn!(
            event = "MAINTENANCE_WINDOW_APPLY_NOW",
            key = %desired_key,
            "operator apply-now — emitting the held pause-class publish immediately (lqos-8h8)"
        );
        state.apply_now = false;
        state.maintenance_force_origin_unix = Some(force_origin.unwrap_or(now));
    }
    if break_glass || apply_now {
        state.deferred_maintenance = None;
        return false;
    }
    if state.break_glass_until_unix.is_some_and(|until| now >= until) {
        state.break_glass_until_unix = None; // expired (self-healing)
    }
    // `max_pause_ms`: only the full-world paths have a conservative bound today
    // (install+drain hard caps). A smaller predicted pause is pause-free; the
    // classes without a measured bound stay gated.
    if let Some(predicted) = class.predicted_pause_ms()
        && predicted <= state.maintenance.max_pause_ms
    {
        state.deferred_maintenance = None;
        state.maintenance_force_origin_unix = None;
        return false;
    }
    let force_due = force_origin.is_some_and(|first| {
        now.saturating_sub(first) >= state.maintenance.force_apply_hours.saturating_mul(3600)
    });
    if state
        .maintenance
        .is_open_at(maintenance::now_local_minutes(state.maintenance_tz))
    {
        state.deferred_maintenance = None;
        state.maintenance_force_origin_unix = None;
        return false;
    }
    if force_due {
        warn!(
            event = "MAINTENANCE_WINDOW_FORCE",
            class = class.label(),
            "force-applying a held pause-class publish past force_apply_hours (lqos-8h8)"
        );
        state.maintenance_force_origin_unix = force_origin;
        state.deferred_maintenance = None;
        return false;
    }
    let first = force_origin.unwrap_or(now);
    let forced = state.maintenance_force_origin_unix.is_some();
    let held_ops = delta.inner_ops.len() + delta.leaf_ops.len() + delta.mapping_ops.len();
    let was_new = state.deferred_maintenance.is_none();
    state.deferred_maintenance = Some(maintenance::DeferredMaintenance {
        class,
        first_deferred_unix: first,
        held_ops,
        forced,
    });
    if was_new {
        warn!(
            event = "MAINTENANCE_WINDOW_HOLD",
            class = class.label(),
            held_ops,
            "maintenance window closed — holding a pause-class publish (lqos-8h8)"
        );
    }
    true
}

/// `lqos-8h8` (c): the operator OVERRIDE control-file path (the WS handler writes
/// it; the broker consumes it on its next tick). Sibling of the artifact.
pub fn maintenance_control_path(config: &lqos_config::Config) -> std::path::PathBuf {
    topology_dataplane_transaction_path(config)
        .parent()
        .map(|dir| dir.join("maintenance_control.json"))
        .unwrap_or_else(|| std::path::PathBuf::from("maintenance_control.json"))
}

/// `lqos-8h8` (c): consume the operator OVERRIDE control file ONCE (apply-now /
/// break-glass), audited. The broker owns a single-threaded `BrokerState`, so
/// the WS handler cannot mutate it directly — the control file is the seam (like
/// the artifact). A malformed file is ignored + removed (never a panic / spin).
fn refresh_maintenance_control(state: &mut BrokerState) {
    let Some(path) = state.maintenance_control_path.clone() else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return;
    };
    let _ = std::fs::remove_file(&path); // consume once (audit is below)
    let Ok(control) = serde_json::from_str::<maintenance::MaintenanceControl>(&raw) else {
        warn!(
            event = "MAINTENANCE_CONTROL_MALFORMED",
            path = %path.display(),
            "maintenance control file is malformed — ignored (lqos-8h8)"
        );
        return;
    };
    let by = control.requested_by.as_deref().unwrap_or("unknown");
    if control.apply_now {
        warn!(
            event = "MAINTENANCE_CONTROL_APPLY_NOW",
            requested_by = %by,
            "operator APPLY-NOW accepted for the held change (audit) (lqos-8h8)"
        );
        state.apply_now = true;
    }
    if let Some(until) = control.break_glass_until_unix {
        warn!(
            event = "MAINTENANCE_CONTROL_BREAK_GLASS",
            until_unix = until,
            requested_by = %by,
            "operator BREAK-GLASS armed (time-boxed global, audited) (lqos-8h8)"
        );
        state.break_glass_until_unix = Some(until);
    }
}

/// L4 §5a: publish the operator snapshot from the live broker state (called at
/// the end of every `step`).
fn publish_convergence_snapshot(state: &BrokerState) {
    let now = now_unix();
    let Ok(mut slot) = convergence_slot().lock() else {
        return;
    };
    // Card (`docs/seam_state_truthfulness_card.md`): stamp the write so a reader
    // can see the snapshot's staleness (`now >= last_applied_unix`).
    slot.written_at_unix = now;
    let is_held = !state.held_ops.is_empty();
    slot.state = if is_held {
        "held"
    } else if state.pending.is_some() {
        "converging"
    } else {
        "healthy"
    }
    .to_string();
    if is_held {
        if slot.held_since_unix.is_none() {
            slot.held_since_unix = Some(now);
        }
    } else {
        slot.held_since_unix = None;
    }
    let mut held: Vec<String> = state
        .held_ops
        .iter()
        .map(|op| op.operator_text())
        .collect();
    held.sort();
    held.dedup();
    slot.held = held;
    if slot.applied_generation.as_deref() != state.applied.key() {
        slot.last_applied_unix = Some(now);
    }
    slot.applied_generation = state.applied.key().map(str::to_string);
    // A2: the provenance + the divergence flag (the operator's missing input).
    slot.applied_provenance = state.applied.provenance().map(|p| p.as_str().to_string());
    slot.applied_diverged = state.applied.diverged();
    // A2: the resolved capability (the contractual set). Resolved once per tick
    // (cold path) from the SAME shared readers the producer/bridge use.
    slot.capability = Some(applied::BridgeCapability::resolve());
    // §`lqos-74t.12`: surface the aged pure-site deferrals (never silent).
    slot.deferred_sites = state
        .deferred_sites
        .iter()
        .map(|(site, first_seen)| DeferredSite {
            site_id: site.clone(),
            age_seconds: now.saturating_sub(*first_seen),
        })
        .collect();
    slot.deferred_sites.sort_by(|a, b| a.site_id.cmp(&b.site_id));
    slot.deferred_maintenance = state
        .deferred_maintenance
        .as_ref()
        .map(|held| DeferredMaintenanceStatus {
            class: held.class.label().to_string(),
            first_deferred_unix: held.first_deferred_unix,
            held_ops: held.held_ops,
            forced: held.forced,
        });
    // §`lqos-74t.12`: an AGE-THRESHOLD alarm — a deferral that ages past the
    // bound is operator-visible (a POLICY gap, never a silent drop). Deduped by
    // identity, so a long deferral is ONE alert, not a storm.
    if let Some(oldest) = slot.deferred_sites.iter().max_by_key(|d| d.age_seconds)
        && oldest.age_seconds >= DEFERRED_SITE_ALARM_SECONDS
    {
        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            "DEFERRED_SITE_CREATE_AGED".to_string(),
            format!(
                "New site \"{}\" has been waiting {}s to be created in the shaper because no \
                 subscribers are assigned to it yet. It will be created automatically as soon \
                 as its first subscriber circuit is added.",
                oldest.site_id, oldest.age_seconds
            ),
            None,
            Some("bridge-broker:deferred-site-aged".to_string()),
        );
    }
    // §`lqos-74t.13`/`.15`(d): surface the aged RETIRE deferrals (never silent).
    slot.deferred_retires = state
        .deferred_retires
        .iter()
        .map(|(site, first_seen)| DeferredSite {
            site_id: site.clone(),
            age_seconds: now.saturating_sub(*first_seen),
        })
        .collect();
    slot.deferred_retires.sort_by(|a, b| a.site_id.cmp(&b.site_id));
    if let Some(oldest) = slot.deferred_retires.iter().max_by_key(|d| d.age_seconds)
        && oldest.age_seconds >= DEFERRED_SITE_ALARM_SECONDS
    {
        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            "DEFERRED_SITE_RETIRE_AGED".to_string(),
            format!(
                "Removed site \"{}\" has been waiting {}s to finish retiring because active \
                 subscriber circuits are still attached to it. It will be removed automatically \
                 once those circuits move or disconnect.",
                oldest.site_id, oldest.age_seconds
            ),
            None,
            Some("bridge-broker:deferred-retire-aged".to_string()),
        );
    }
    // WP5: the reconciliation state (the companion surface; NOT the config posture).
    slot.desired_generation = state.last_desired_generation.clone();
    slot.desired_world_content_key = state.last_desired_world_key.clone();
    slot.pending = state
        .pending
        .as_ref()
        .map(|p| format!("{} {}/{}", p.generation, p.seq_pos, p.seq_len));
    slot.last_reject = outcomes::publish_outcomes()
        .into_iter()
        .find_map(|r| match r.state {
            outcomes::PublishState::Rejected { reason } => Some(format!("{reason} @ {}", r.generation)),
            _ => None,
        });
    // `lqos-74t.54`: the ALWAYS-ON structural-remove capture (the full removed
    // set, the dense-table size, the suffix verdict) — the next occurrence
    // answers suffix-ness from this snapshot, level-independent.
    slot.last_removal = state.last_removal.clone();
    slot.placement_stale_age_ms = state
        .placement_stale_since
        .map(|t| t.elapsed().as_millis() as u64);
    slot.placement_stale_episodes = state.placement_stale_episodes;
    tracing::debug!(
        event = "SEAM_STATE",
        schema = 1,
        desired_generation = ?slot.desired_generation,
        applied_generation = ?slot.applied_generation,
        applied_provenance = ?slot.applied_provenance,
        pending = ?slot.pending,
        last_reject = ?slot.last_reject,
        state = %slot.state,
        held = slot.held.len(),
        "reconciliation state (desired -> applied; the seam, NOT the config posture)"
    );
    // WP5 observability: lqosd defaults to WARN, so the `debug!`
    // above never reaches the journal at the default (release compiles it out
    // entirely). Mirror the
    // RESOLVED_POSTURE pattern — persist the snapshot to a well-known file so
    // `lqosd --print-seam-state` is level-independent + diffable.
    if let Ok(json) = serde_json::to_string_pretty(&*slot) {
        let path = std::path::Path::new(SEAM_STATE_PATH);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        write_snapshot_atomic(path, &json);
    }
}

/// Card (`docs/seam_state_truthfulness_card.md`): same-dir temp + rename, so a
/// concurrent reader never observes a partial snapshot. Extracted so the
/// concurrency oracle runs in a temp dir (the production path is `/run/libreqos`).
fn write_snapshot_atomic(path: &std::path::Path, json: &str) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn actor(
    artifact: PathBuf,
    socket_path: Option<std::path::PathBuf>,
    maintenance: lqos_config::MaintenanceWindowConfig,
    maintenance_override_ops: Option<usize>,
    peer_activity: Option<Arc<PeerActivity>>,
) {
    if maintenance.enabled && maintenance.window_minutes().is_none() {
        warn!(
            event = "MAINTENANCE_WINDOW_NORMALISED",
            start = %maintenance.start_local,
            end = %maintenance.end_local,
            "maintenance_window is disabled, malformed or zero-length — deferring NOTHING \
             (window always open) (lqos-8h8)"
        );
    }
    // (b) Q4: an explicit IANA `timezone` is DST-correct via `chrono-tz`; an
    // empty zone = server-local; an UNKNOWN name falls back to server-local with
    // a LOUD one-shot WARN (otherwise it is wrong-time SILENTLY).
    let maintenance_tz = match maintenance::resolve_timezone(&maintenance.timezone) {
        Ok(tz) => tz,
        Err(()) => {
            warn!(
                event = "MAINTENANCE_WINDOW_TZ_UNKNOWN",
                timezone = %maintenance.timezone,
                "maintenance_window.timezone is not a known IANA zone — falling back to the \
                 SERVER-LOCAL zone; the window may be at the WRONG TIME (lqos-8h8)"
            );
            None
        }
    };
    info!(
        event = "MAINTENANCE_WINDOW_RESOLVED",
        enabled = maintenance.enabled,
        start_local = %maintenance.start_local,
        end_local = %maintenance.end_local,
        max_pause_ms = maintenance.max_pause_ms,
        force_apply_hours = maintenance.force_apply_hours,
        "maintenance_window resolved (lqos-8h8)"
    );
    let mut state = BrokerState {
        segment: None,
        applied: applied::AppliedState::default(),
        pending: None,
        terminal_fence: None,
        last_desired_generation: None,
        last_desired_world_key: None,
        placement_stale_since: None,
        placement_stale_reported: false,
        placement_stale_episodes: 0,
        placement_stale_polls: 0,
        duplicate_mapping_alerts: BTreeSet::new(),
        held_ops: BTreeSet::new(),
        held_structural_key: None,
        held_retry_at: None,
        held_retries: 0,
        last_removal: None,
        deferred_sites: BTreeMap::new(),
        deferred_retires: BTreeMap::new(),
        artifact_cache: None,
        bad_layout_reported: false,
        attach_polls: 0,
        liveness_polls: 0,
        seam_replaced: None,
        slot_order: None,
        socket_path,
        rejects_consecutive: 0,
        backoff_until: None,
        report_reread_at: None,
        report_reread_due: false,
        maintenance,
        maintenance_tz,
        maintenance_override_ops,
        deferred_maintenance: None,
        maintenance_force_origin_unix: None,
        apply_now: false,
        break_glass_until_unix: None,
        maintenance_control_path: artifact
            .parent()
            .map(|dir| dir.join("maintenance_control.json")),
        blocked_prefixes: Vec::new(),
        block_list_source: BlockListSource::Live,
        block_list_load_failed: false,
    };
    let mut effective_cache = EffectiveCache::default();
    loop {
        step_with_activity(
            &artifact,
            &mut state,
            peer_activity.as_deref(),
            &mut effective_cache,
        );
        std::thread::sleep(POLL_ARTIFACT);
    }
}

/// R3: how the attach-baseline adoption resolved. `Report` = the
/// bridge's fence-committed applied state (adopt verbatim);
/// `Unavailable` carries the operator-facing reason (the fallback is
/// today's full re-emit posture + ONE named warning per attach).
enum AdoptedBaseline {
    Report {
        tx: DataplaneTransaction,
        /// WP3: the bridge's REPORTED content key (typed);
        /// empty from a pre-WP3 bridge => the broker derives it (back-compat).
        content_key: String,
        /// `lqos-101`: the DESIRED world key reported VERBATIM by the bridge
        /// (the frame key carried with the applied world). Empty from a
        /// pre-fix/boot report => the late guard falls back to `content_key`.
        desired_world_content_key: String,
        slot_order: Option<Vec<String>>,
        /// `lqos-8h8` (a): the per-slot PLACEMENT OWNER (`Vec<u16>`, parallel to
        /// `slot_order`). `None` = a pre-owner bridge (the reparent twin is
        /// inert).
        owners: Option<Vec<u16>>,
        /// `lqos-74t.191` MUST 2 (v4 review): the ACTUAL slot-table index of each
        /// `slot_order` entry (`Vec<u64>`, parallel). `None` = a pre-MUST-2
        /// bridge; the owner table is then rejected whole.
        slot_numbers: Option<Vec<u64>>,
        /// `lqos-74t.118.1`/`.118.2`: the bridge's worker-affinity report.
        /// `None` = a pre-`.118.1` bridge or an unwired registry; the API must
        /// render it unavailable, never as zeros.
        workers: Option<WorkerAffinityReport>,
    },
    Unavailable(String),
}

fn adopt_bridge_baseline(socket: &std::path::Path) -> AdoptedBaseline {
    match analytics_ipc::connect_state(socket) {
        Ok(report) => {
            if report.report_schema != 1 {
                return AdoptedBaseline::Unavailable(format!(
                    "unknown report schema {}",
                    report.report_schema
                ));
            }
            let slot_order: Option<Vec<String>> = if report.slot_order.is_empty() {
                None
            } else {
                match ciborium::from_reader::<Vec<String>, _>(&report.slot_order[..]) {
                    Ok(order) => Some(order),
                    Err(error) => {
                        return AdoptedBaseline::Unavailable(format!(
                            "the slot_order bytes do not parse: {error:?}"
                        ));
                    }
                }
            };
            // `lqos-8h8` (a): the per-slot owner (parallel to `slot_order`).
            let owners: Option<Vec<u16>> = if report.owners.is_empty() {
                None
            } else {
                ciborium::from_reader::<Vec<u16>, _>(&report.owners[..]).ok()
            };
            // MUST 2 (v4 review): the actual slot-table index per name. A
            // pre-MUST-2 bridge leaves this empty; the broker then rejects
            // the owner table whole (no dense-position guess).
            let slot_numbers: Option<Vec<u64>> = if report.slot_numbers.is_empty() {
                None
            } else {
                ciborium::from_reader::<Vec<u64>, _>(&report.slot_numbers[..]).ok()
            };
            match ciborium::from_reader::<DataplaneTransaction, _>(&report.transaction[..]) {
                Ok(tx) => {
                    // §8 (c): note the bridge's APPLIED capacity so the emitter's
                    // derived bound never shrinks across a bridge restart.
                    lqos_topology::note_applied_circuit_capacity(
                        report.applied_circuit_capacity,
                    );
                    AdoptedBaseline::Report {
                        tx,
                        content_key: report.content_key,
                        desired_world_content_key: report.desired_world_content_key,
                        slot_order,
                        owners,
                        slot_numbers,
                        workers: report.workers,
                    }
                }
                Err(error) => AdoptedBaseline::Unavailable(format!(
                    "the report's transaction bytes do not parse: {error:?}"
                )),
            }
        }
        Err(analytics_ipc::IpcError::StateUnavailable(reason)) => {
            AdoptedBaseline::Unavailable(format!("typed unavailable: {reason:?}"))
        }
        Err(error @ analytics_ipc::IpcError::MalformedStateFrame { .. }) => {
            // `lqos-74t.15.3` MalformedFrame localization (diagnostic only): the
            // broker's state-report read failed at a NAMED sub-arm + the request
            // kind — so the head-vs-P1 parse divergence is attributable.
            warn!(
                target: "lqos_state_report_diag",
                error = ?error,
                "MalformedFrame at the broker state-report read (named sub-arm + RequestKind)"
            );
            AdoptedBaseline::Unavailable(format!("{error:?}"))
        }
        Err(error) => AdoptedBaseline::Unavailable(format!("{error:?}")),
    }
}

/// R3c-3 (remove_lpm_completeness_card): the adoption-time classification
/// of the bridge's slot table against the report's applied fold. THE
/// MATRIX:
/// - `Proceed { paradox: false }` — fold order == slot order (the healthy
///   L1-invariant world).
/// - `Proceed { paradox: true }` — same set, REORDERED: the L1
///   belief-breaker, instrumented. PROCEED on slot_order for pops AND
///   views (every drawable position has content; the compile lands
///   exact) + the PARADOX urgent.
/// - `Stray` — MEMBERSHIP divergence: the slot table names circuits the
///   fold never saw (e.g. an install-completed/fence-lost crash window).
///   The walk has NO drawable arm — skipping a position shifts every
///   later survivor down one slot (the F1 harm inside the paradox
///   state). ABORT to the restart-class path; never drain through a
///   world the broker cannot draw.
/// - `Absent` — the report carried no slot table (old bridge): fold-order
///   fallback + the named degrade.
#[derive(Debug, PartialEq)]
enum SlotOrderClass {
    Proceed { paradox: bool },
    Stray(Vec<String>),
    Absent,
}

fn classify_slot_order(
    tx: &DataplaneTransaction,
    slot_order: &Option<Vec<String>>,
) -> SlotOrderClass {
    let Some(order) = slot_order else {
        return SlotOrderClass::Absent;
    };
    // rev 322: the matrix classifies on the COMPOSED universe — the
    // same order source semantic_diff walks (table ++ baseline tail).
    // At adoption the baseline IS the report tx, so the tail contributes
    // nothing new; composition here keeps the classifier and the walker
    // ONE mechanism at two scopes.
    let composed = translate::compose_order(Some(order), Some(tx));
    let tx_names: std::collections::BTreeSet<&String> = tx
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert { circuit_id, .. } => Some(circuit_id),
            _ => None,
        })
        .collect();
    let strays: Vec<String> = composed
        .iter()
        .filter(|name| !tx_names.contains(*name))
        .cloned()
        .collect();
    if !strays.is_empty() {
        return SlotOrderClass::Stray(strays);
    }
    let fold_order: Vec<String> = tx
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert { circuit_id, .. } => Some(circuit_id.clone()),
            _ => None,
        })
        .collect();
    SlotOrderClass::Proceed {
        paradox: &fold_order != &composed,
    }
}

/// A3 (`docs/broker_applied_single_source_card.md` §2): reconcile the broker's
/// applied belief from the bridge's report — the TRUTH. Shared by the attach
/// path and the periodic/after-reject CADENCE. The report WINS over the interim
/// ack-fold; a divergence is surfaced. Returns `true` when a base was adopted.
///
/// `cadence` distinguishes the periodic re-read (quieter: it does not re-raise
/// the `BRIDGE_STATE_REPORT_UNAVAILABLE` urgent — the A1 surface already stands
/// while there is no base) from the attach read.
#[cfg(test)]
fn reconcile_from_report(state: &mut BrokerState, cadence: bool) -> bool {
    reconcile_from_report_with(state, cadence, None, None)
}

/// The pending publish identity an ACK-silence late-adopt report must match:
/// the generation and captured desired-world key from the in-flight attempt,
/// not the live (possibly moved) desired key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LateAdoptIdentity<'a> {
    generation: &'a str,
    desired_key: &'a str,
}

/// The report-reconcile implementation with the effective desired world for
/// this step (peer-cap overlay included) when one is available. When
/// `late_expected` is present this call is an ACK-silence late-adopt probe and
/// only a report matching that exact pending identity may adopt.
fn reconcile_from_report_with(
    state: &mut BrokerState,
    cadence: bool,
    effective: Option<&EffectiveDesired>,
    late_expected: Option<&LateAdoptIdentity<'_>>,
) -> bool {
    let Some(socket) = state.socket_path.clone() else {
        return false;
    };
    let (
        tx,
        content_key,
        desired_world_content_key,
        slot_order,
        owners,
        slot_numbers,
        workers,
    ) = match adopt_bridge_baseline(&socket) {
        AdoptedBaseline::Report {
            tx,
            content_key,
            desired_world_content_key,
            slot_order,
            owners,
            slot_numbers,
            workers,
        } => (
            tx,
            content_key,
            desired_world_content_key,
            slot_order,
            owners,
            slot_numbers,
            workers,
        ),
            AdoptedBaseline::Unavailable(reason) => {
                // A1: a missing base is a HOLD + surface + RE-ASK (this cadence),
                // never a fabricated full-world (the last live non-incremental emit).
                warn!("BRIDGE_STATE_REPORT_UNAVAILABLE: {reason} — the broker holds and re-asks");
                if !cadence {
                    urgent::submit(
                        UrgentSource::System,
                        UrgentSeverity::Warning,
                        "BRIDGE_STATE_REPORT_UNAVAILABLE".to_string(),
                        format!(
                            "Could not read the current shaper state from the dataplane ({reason}). \
                             Traffic shaping continues with the existing configuration, and updates \
                             will resume automatically once the dataplane responds."
                        ),
                        None,
                        Some("bridge-broker:state-report-unavailable".to_string()),
                    );
                }
                return false;
            }
        };
    // R3c-3: the paradox classification — the report's fold order vs the
    // bridge's slot table (the matrix, pure fn above).
    let slot_order = match classify_slot_order(&tx, &slot_order) {
        SlotOrderClass::Stray(strays) => {
            urgent::submit(
                UrgentSource::System,
                UrgentSeverity::Warning,
                "BRIDGE_SLOT_ORDER_STRAY".to_string(),
                format!(
                    "The dataplane reported {} unexpected circuit(s) not present in the current \
                     topology ({}). Traffic continues with the existing shaper state, but circuit \
                     removals require a dataplane reload to resynchronize.",
                    strays.len(),
                    strays.join(", ")
                ),
                None,
                Some("bridge-broker:slot-stray".to_string()),
            );
            warn!("BRIDGE_SLOT_ORDER_STRAY: {strays:?} — baseline NOT adopted (HOLD)");
            return false;
        }
        SlotOrderClass::Proceed { paradox } => {
            if paradox {
                urgent::submit(
                    UrgentSource::System,
                    UrgentSeverity::Warning,
                    "BRIDGE_SLOT_ORDER_PARADOX".to_string(),
                    "The dataplane's active circuit order differs slightly from the control \
                     plane's expected order. Continuing using the dataplane's live circuit order; \
                     no action is required unless this repeats."
                        .to_string(),
                    None,
                    Some("bridge-broker:slot-paradox".to_string()),
                );
            }
            slot_order
        }
        SlotOrderClass::Absent => {
            // Absent-branch adopt MUST still carry the BASE_ADOPT marker (the reviewer
            // rev 4757 REQUIRED): the named degrade is the slot order, not the base.
            warn!(
                "BRIDGE_SLOT_ORDER_ABSENT: the report carries no slot table — drains/views \
                 key on the fold order (one named degrade)"
            );
            None
        }
    };
    let generation = tx.generation.clone();
    let inners = tx.inner_ops.len();
    let leaves = tx.leaf_ops.len();
    let has_slot_order = slot_order.is_some();
    // WP3 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md` §2): ADOPT via the
    // typed `AppliedGeneration` — the ONLY input an adopt may take (the bridge's
    // REPORTED applied; never assumed). A report that DISAGREES with the interim
    // ack-fold WINS and returns `true` (the divergence to surface).
    // WP3: adopt the bridge's REPORTED content key
    // VERBATIM (the typed field). A pre-WP3 bridge sends an EMPTY key => derive
    // it from the reported transaction (the back-compat arm). The shared
    // `lqos_dataplane_types::content_key` is the ONE home.
    let content_key = if content_key.is_empty() {
        translate::content_key(&tx)
    } else {
        content_key
    };
    // `lqos-101`: the report's DESIRED identity. The bridge carries the frame
    // key VERBATIM in the additive field; a pre-fix/boot report has an empty
    // field => fall back to the folded `content_key` (old behavior, including
    // the old late-adopt rejection). The applied belief below still uses the
    // folded `content_key` (cache/integrity/divergence unchanged).
    let desired_world_content_key = if desired_world_content_key.is_empty() {
        content_key.clone()
    } else {
        desired_world_content_key
    };
    // `lqos-74t.101`: the ACK-silence late-adopt path may only accept the
    // bridge's report when it proves the PENDING attempt's world (its captured
    // desired-world key + generation). The live desired key can move with
    // peer-cap overlay churn while a publish is in flight, so it is not the
    // attempt identity. An old/partial/unrelated report is not a late apply;
    // returning false keeps the pending attempt held without a false terminal
    // reject.
    let late = late_expected.is_some();
    if let Some(expected) = late_expected
        && (desired_world_content_key != expected.desired_key
            || tx.generation != expected.generation)
    {
        return false;
    }
    let reported = applied::AppliedGeneration {
        generation: tx.generation.clone(),
        content_key,
        desired_world_content_key: Some(desired_world_content_key.clone()),
        slot_order: slot_order.clone(),
        owners: owners.clone(),
        slot_numbers: slot_numbers.clone(),
    };
    // PLACEMENT_STALE latch fix: the converged-map snapshot is judged against
    // the desired world the broker last read (the effective artifact, peer-cap
    // overlay included). None before the first artifact read: then nothing is
    // snapshotted.
    let fallback_effective = if effective.is_none() {
        state
            .artifact_cache
            .as_ref()
            .map(|(_, _, artifact)| EffectiveDesired::from_base(Arc::clone(artifact)))
    } else {
        None
    };
    let desired_world = effective.or(fallback_effective.as_ref());
    let desired_tx = desired_world.map(EffectiveDesired::tx);
    let diverged = if late {
        state.applied.adopt_late(reported, tx, desired_tx);
        false
    } else {
        state.applied.adopt(reported, tx, desired_tx)
    };
    // `lqos-74t.118.2`: publish the workers/ownership snapshot after every
    // adoption (the workers report may change only at boot, but ownership
    // changes with each applied world). Cold path; no per-packet work.
    publish_cpu_workers_snapshot(&state.applied, workers);
    // Four-fix item 1 (driver ruling 2026-11-27): converge the applied
    // identities at REPORT ADOPTION, not only in the idle 2 s step. The bridge
    // re-reports its own (often old) folded identity every minute, so a
    // convergence that ran only in the idle step was re-armed by the next
    // report. Adopt the DESIRED identities iff the normalized op sets are
    // equal — never on `delta == None` (which also means "no base"). A held op
    // is an explicit residual: the desired world is not appliable as-is.
    if let Some(desired) = desired_tx
        && state.held_ops.is_empty()
        && let Some(desired_world) = desired_world
    {
        let desired_key = desired_world.content_key();
        match state
            .applied
            .converge_to_desired(desired, desired_key)
        {
            Ok(true) => info!(
                event = "BASE_CONVERGED",
                generation = %generation,
                desired_key = %desired_key,
                "report op-set equals the desired world — applied identities converged (no emit)"
            ),
            Ok(false) => {}
            Err(first_differing_op) => info!(
                event = "BASE_CONVERGE_RESIDUAL",
                generation = %generation,
                applied_key = state.applied.key().unwrap_or(""),
                desired_key = %desired_key,
                first_differing_op = %first_differing_op,
                "report op-set differs from the desired world — NOT adopting"
            ),
        }
    }
    state.slot_order = slot_order;
    // AUDIT GAP 3: the base SETTER marker — ADOPTED from the bridge's report.
    info!(
        event = "BASE_ADOPT",
        cadence,
        generation = %generation,
        inners,
        leaves,
        has_slot_order,
        "Bridge baseline ADOPTED from the applied-state report"
    );
    if diverged {
        // A3 criterion 1/3: the report OVERRODE a diverging interim ack-fold.
        // The report is authoritative; the divergence is surfaced.
        warn!(
            event = "BASE_DIVERGENCE",
            "the applied-state report overrode a diverging interim ack-fold"
        );
        urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            "BRIDGE_APPLIED_DIVERGENCE".to_string(),
            "The dataplane's reported shaping state differed from what the control plane expected. \
             The control plane has resynchronized to the dataplane's live state and will re-apply \
             any remaining changes on the next check."
                .to_string(),
            None,
            Some("bridge-broker:applied-divergence".to_string()),
        );
    }
    true
}

/// `lqos-74t.101`: before an ACK-silence attempt can be called terminal,
/// re-read the bridge's applied report. If it proves the PENDING attempt's
/// desired-world key and generation, adopt it as a LATE APPLY; no reject, no
/// terminal fence, and no `BRIDGE_APPLIED_DIVERGENCE` (the interim ack-fold was
/// never the truth). A missing pending identity or a non-matching/old/partial
/// report returns false and leaves the attempt fail-closed; only a
/// bridge-reported fence may terminal it.
fn adopt_late_from_report(
    state: &mut BrokerState,
    effective: Option<&EffectiveDesired>,
    pending_generation: &str,
    pending_desired_key: Option<&str>,
) -> bool {
    if state.socket_path.is_none() {
        return false;
    }
    let Some(desired_key) = pending_desired_key else {
        // A pending publish with no captured frame identity cannot prove the
        // attempt was applied late; stay fail-closed.
        return false;
    };
    let expected = LateAdoptIdentity {
        generation: pending_generation,
        desired_key,
    };
    let adopted = reconcile_from_report_with(state, true, effective, Some(&expected));
    if adopted {
        info!(
            event = "ACK_SILENCE_LATE_ADOPT",
            generation = %pending_generation,
            desired_key = %desired_key,
            "bridge applied report proves the in-flight desired world after ACK_SILENCE — \
             adopted as a late apply (no terminal reject, no divergence surface)"
        );
    }
    adopted
}

/// A3 cadence (`docs/broker_applied_single_source_card.md` §2 criterion 2): the
/// applied-state report RE-READ. The report is authoritative, so the broker
/// re-reads it (calls [`reconcile_from_report`]) — it never re-runs
/// `semantic_diff` with `base==None` (that is a permanent hold). Three triggers:
///   * `report_reread_due` — a terminal reject (the MINIMUM cadence);
///   * NO base (the A1 HOLD) — on the SHORTER retry so recovery is AUTOMATIC;
///   * otherwise — the periodic drift reconcile.
fn maybe_reread_report(state: &mut BrokerState, effective: Option<&EffectiveDesired>) {
    if state.socket_path.is_none() {
        return;
    }
    let now = Instant::now();
    let deadline_due = state.report_reread_at.is_none_or(|deadline| now >= deadline);
    if !(state.report_reread_due || deadline_due) {
        return;
    }
    state.report_reread_due = false;
    reconcile_from_report_with(state, true, effective, None);
    state.report_reread_at = Some(Instant::now() + next_report_reread_delay(state));
}

/// The next re-read delay. The long drift-reconcile period applies only to a
/// base the bridge's REPORT confirmed; no base, or an interim ACK-folded base
/// (A3: the fold is a projection until the report reconciles it), re-asks on
/// the short retry. Without this, an ACK fold right after a re-read waited the
/// full 60 s period for confirmation — longer than the 30 s
/// `PLACEMENT_STALE_AFTER` bound, so every bridge start raised a self-clearing
/// PLACEMENT_STALE with IDENTICAL keys (PLACEMENT_STALE_DIAGNOSIS.md).
fn next_report_reread_delay(state: &BrokerState) -> Duration {
    if state.applied.has_base()
        && state.applied.provenance() == Some(applied::BaseProvenance::Report)
    {
        REPORT_REREAD_PERIOD
    } else {
        REPORT_REREAD_RETRY
    }
}

/// Names the convergence term that failed, for the PLACEMENT_STALE text (the
/// keys alone hide an identity or provenance failure behind identical keys).
fn placement_unconverged_reason(
    state: &BrokerState,
    applied_key: Option<&str>,
    desired_key: Option<&str>,
    desired: Option<&DataplaneTransaction>,
) -> String {
    if desired_key.is_none() {
        return "no target shaping configuration is loaded yet".to_string();
    }
    if applied_key != desired_key {
        return "the dataplane is still running an older shaping configuration than requested"
            .to_string();
    }
    match state.applied.provenance() {
        Some(applied::BaseProvenance::Report) => {}
        _ => {
            return "waiting for the dataplane to confirm the latest update".to_string();
        }
    }
    if !state.applied.owners_reported() {
        return "the dataplane has not reported worker assignments yet".to_string();
    }
    match desired.map(|desired| placement_identity_check(&state.applied, desired)) {
        Some(Err(mismatch)) => mismatch.to_string(),
        Some(Ok(())) => "configuration now matches and will clear on the next check".to_string(),
        None => "the target shaping configuration is temporarily unavailable".to_string(),
    }
}

/// W3: the placement identity the broker can prove from the applied report:
/// the desired world's live leaf names == the report's `slot_order` names, the
/// report's folded leaf multiset == the desired world's, the ordered slot-table
/// indices are parallel to the owners, every live owner is a real worker (holes
/// are allowed only in the slot-indexed table), and a non-empty world carries
/// the owner table. The incarnations remain the bridge-side S2b backstop.
fn placement_identity_matches(state: &BrokerState, desired: &DataplaneTransaction) -> bool {
    placement_identity_check(&state.applied, desired).is_ok()
}

/// How many example names a name-count [`IdentityMismatch`] term carries.
const IDENTITY_EXAMPLE_NAMES: usize = 3;

/// Which placement-identity term failed, with the counts that localize it.
/// Diagnostic only: it names the failing term for the PLACEMENT_STALE text and
/// `lqosd --print-applied-report`. The terms keep their original order, but the
/// old name-SET projection gained a counted leaf-multiset term, so the rule is
/// intentionally stricter than the pre-instrument boolean (LibreQoS#1189).
#[derive(Clone, Debug, PartialEq, Eq)]
enum IdentityMismatch {
    /// The base is not report-proven.
    NotReportProvenance,
    /// The last report carried no owner table.
    OwnersNotReported,
    /// The desired leaf names and the report's `slot_order` names differ.
    NameSet {
        desired: usize,
        applied: usize,
        desired_only: usize,
        applied_only: usize,
        desired_only_examples: Vec<String>,
        applied_only_examples: Vec<String>,
    },
    /// The report's folded leaf `Upsert` MULTISET differs from the desired
    /// world's (LibreQoS#1189): a leaf applied one extra time, a name applied
    /// that the world does not carry, or a different multiplicity for the same
    /// name. Counted, so equal totals with different names still fail.
    LeafMultiset {
        /// Counted desired leaf upserts (multiplicity, not unique names).
        desired: usize,
        /// Counted applied-report leaf upserts.
        applied: usize,
        /// Names the report applies fewer times than the desired world.
        applied_fewer: usize,
        /// Names the report applies more times than the desired world.
        applied_more: usize,
        /// `name (want xN)` examples, up to [`IDENTITY_EXAMPLE_NAMES`]: `N` is
        /// the desired multiplicity the report applies fewer times.
        applied_fewer_examples: Vec<String>,
        /// `name (got xN)` examples, up to [`IDENTITY_EXAMPLE_NAMES`]: `N` is
        /// the report's applied multiplicity for that name (not the excess over
        /// desired).
        applied_more_examples: Vec<String>,
    },
    /// `slot_order` / `slot_numbers` / owner map are not the same length.
    ParallelLengths {
        slot_order: usize,
        slot_numbers: usize,
        owners: usize,
    },
    /// A non-empty world but the slot-table owner map was rejected/empty.
    OwnerTableEmpty {
        desired: usize,
        slot_order: usize,
        slot_numbers: usize,
    },
    /// The slot table is not sized to the highest live slot.
    TableSize { table: usize, max_live: u64 },
    /// Live slot-table rows with no owner, and/or owned rows at non-live slots.
    TableRows {
        live_holes: usize,
        stale_rows: usize,
        first_slot: usize,
    },
    /// Owned live rows do not match the live slot count.
    LiveCount { table_live: usize, live: usize },
    /// The ordered map changed under the same (desired key, generation).
    SlotMapDiverged,
}

impl std::fmt::Display for IdentityMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotReportProvenance => {
                write!(f, "waiting for the dataplane to confirm the latest update")
            }
            Self::OwnersNotReported => {
                write!(f, "the dataplane has not reported worker assignments yet")
            }
            Self::NameSet {
                desired,
                applied,
                desired_only,
                applied_only,
                desired_only_examples,
                applied_only_examples,
            } => {
                let missing = if desired_only_examples.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", desired_only_examples.join(", "))
                };
                let extra = if applied_only_examples.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", applied_only_examples.join(", "))
                };
                write!(
                    f,
                    "active circuits differ (expected {desired}, active {applied}; \
                     {desired_only} missing from dataplane{missing}, \
                     {applied_only} extra on dataplane{extra})"
                )
            }
            Self::LeafMultiset {
                desired,
                applied,
                applied_fewer,
                applied_more,
                applied_fewer_examples,
                applied_more_examples,
            } => {
                let examples = |names: &[String]| {
                    if names.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", names.join(", "))
                    }
                };
                write!(
                    f,
                    "applied leaf multiset differs (expected {desired} leaf upsert(s), applied \
                     {applied} leaf upsert(s); {applied_fewer} name(s) applied fewer times{}, \
                     {applied_more} name(s) applied more times{})",
                    examples(applied_fewer_examples),
                    examples(applied_more_examples)
                )
            }
            Self::ParallelLengths {
                slot_order,
                slot_numbers,
                owners,
            } => write!(
                f,
                "dataplane circuit assignment list is inconsistent (circuits {slot_order}, \
                 slots {slot_numbers}, workers {owners})"
            ),
            Self::OwnerTableEmpty {
                desired,
                slot_order,
                slot_numbers,
            } => write!(
                f,
                "dataplane reported no worker assignments for {desired} expected circuit(s) \
                 (circuits {slot_order}, slots {slot_numbers})"
            ),
            Self::TableSize { table, max_live } => write!(
                f,
                "dataplane circuit table size ({table}) does not match the highest active \
                 circuit slot ({max_live})"
            ),
            Self::TableRows {
                live_holes,
                stale_rows,
                first_slot,
            } => write!(
                f,
                "dataplane circuit assignment table has {live_holes} unassigned active \
                 circuit(s) and {stale_rows} stale entry(ies) (first at slot {first_slot})"
            ),
            Self::LiveCount { table_live, live } => write!(
                f,
                "dataplane assigned worker count ({table_live}) does not match active \
                 circuit count ({live})"
            ),
            Self::SlotMapDiverged => write!(
                f,
                "dataplane circuit assignments changed unexpectedly while applying the \
                 same configuration"
            ),
        }
    }
}

/// The W3 identity rule, naming the first failing term: the core terms of
/// [`placement_identity_core`] in their original order, then the
/// same-generation divergence term. Stricter than the pre-instrument boolean
/// since LibreQoS#1189 added the counted leaf-multiset term.
fn placement_identity_check(
    applied: &applied::AppliedState,
    desired: &DataplaneTransaction,
) -> Result<(), IdentityMismatch> {
    placement_identity_core(applied, desired)?;
    // A same (desired key, generation) map change is a divergence; a new
    // key/generation is a new world and resets the converged map.
    if applied.slot_map_diverged() {
        return Err(IdentityMismatch::SlotMapDiverged);
    }
    Ok(())
}

/// Counted leaf `Upsert` names (`name -> multiplicity`). [`upsert_names`] is the
/// SET projection the report probe uses; the identity term below needs the
/// multiplicity, because a set cannot see a duplicated applied leaf
/// (LibreQoS#1189). Cold path: one `O(leaf_ops)` pass per identity evaluation.
fn upsert_name_counts(tx: &DataplaneTransaction) -> BTreeMap<&str, usize> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for op in &tx.leaf_ops {
        if let DataplaneLeafOp::Upsert { circuit_id, .. } = op {
            *counts.entry(circuit_id.as_str()).or_insert(0) += 1;
        }
    }
    counts
}

/// Every W3 identity term EXCEPT the same-generation divergence: provenance,
/// owner table, name set, leaf multiset, parallel lists and the slot-indexed
/// owner table. The adopt path also uses it to decide whether a report's map
/// may become the converged snapshot (a report that fails it was never
/// converged).
fn placement_identity_core(
    applied: &applied::AppliedState,
    desired: &DataplaneTransaction,
) -> Result<(), IdentityMismatch> {
    if applied.provenance() != Some(applied::BaseProvenance::Report) {
        return Err(IdentityMismatch::NotReportProvenance);
    }
    if !applied.owners_reported() {
        return Err(IdentityMismatch::OwnersNotReported);
    }
    let desired_names: BTreeSet<&str> = desired
        .leaf_ops
        .iter()
        .filter_map(|op| match op {
            DataplaneLeafOp::Upsert { circuit_id, .. } => Some(circuit_id.as_str()),
            _ => None,
        })
        .collect();
    let applied_names: BTreeSet<&str> = applied.slot_order().iter().map(String::as_str).collect();
    if desired_names != applied_names {
        let desired_only: Vec<&str> = desired_names.difference(&applied_names).copied().collect();
        let applied_only: Vec<&str> = applied_names.difference(&desired_names).copied().collect();
        return Err(IdentityMismatch::NameSet {
            desired: desired_names.len(),
            applied: applied_names.len(),
            desired_only: desired_only.len(),
            applied_only: applied_only.len(),
            desired_only_examples: desired_only
                .iter()
                .take(IDENTITY_EXAMPLE_NAMES)
                .map(|name| (*name).to_string())
                .collect(),
            applied_only_examples: applied_only
                .iter()
                .take(IDENTITY_EXAMPLE_NAMES)
                .map(|name| (*name).to_string())
                .collect(),
        });
    }
    // The report's FOLDED leaf multiset must equal the desired world's leaf
    // upsert multiset. The slot-row name SET above is the bridge's slot-table
    // projection, so it cannot see an applied leaf with no row, or one name
    // applied twice (LibreQoS#1189). A missing report transaction carries no
    // applied leaf, which the same term reports.
    let desired_counts = upsert_name_counts(desired);
    // A `Report`-provenance state without a tx is unreachable through every
    // writer (`install_report` / `fold_ack_with_desired` / `converge_to_desired`
    // each store one before setting provenance), so the empty fallback is
    // defensive only, not a modelled world.
    let applied_counts = applied.tx().map(upsert_name_counts).unwrap_or_default();
    if desired_counts != applied_counts {
        // Count EVERY mismatched name; collect at most
        // [`IDENTITY_EXAMPLE_NAMES`] examples per side.
        let mut applied_fewer = 0usize;
        let mut applied_more = 0usize;
        let mut fewer: Vec<String> = Vec::new();
        let mut more: Vec<String> = Vec::new();
        for (name, &wanted) in &desired_counts {
            let count = applied_counts.get(name).copied().unwrap_or(0);
            if count < wanted {
                applied_fewer += 1;
                if fewer.len() < IDENTITY_EXAMPLE_NAMES {
                    fewer.push(format!("{name} (want x{wanted})"));
                }
            } else if count > wanted {
                applied_more += 1;
                if more.len() < IDENTITY_EXAMPLE_NAMES {
                    more.push(format!("{name} (got x{count})"));
                }
            }
        }
        for (name, &count) in &applied_counts {
            if !desired_counts.contains_key(name) {
                applied_more += 1;
                if more.len() < IDENTITY_EXAMPLE_NAMES {
                    more.push(format!("{name} (got x{count})"));
                }
            }
        }
        return Err(IdentityMismatch::LeafMultiset {
            desired: desired_counts.values().sum(),
            applied: applied_counts.values().sum(),
            applied_fewer,
            applied_more,
            applied_fewer_examples: fewer,
            applied_more_examples: more,
        });
    }
    if applied.slot_order().len() != applied.slot_numbers().len()
        || applied.slot_numbers().len() != applied.owners().len()
    {
        return Err(IdentityMismatch::ParallelLengths {
            slot_order: applied.slot_order().len(),
            slot_numbers: applied.slot_numbers().len(),
            owners: applied.owners().len(),
        });
    }
    // The slot-indexed table's holes are LEGAL (a removed circuit's row);
    // a hole in a LIVE slot, or a stale live row at a non-live slot,
    // is not. Index 0 is the reserved best-effort row.
    let numbers = applied.slot_numbers();
    let table = applied.slot_owners();
    if !desired_names.is_empty() && table.is_empty() {
        return Err(IdentityMismatch::OwnerTableEmpty {
            desired: desired_names.len(),
            slot_order: applied.slot_order().len(),
            slot_numbers: numbers.len(),
        });
    }
    if !numbers.is_empty() {
        let max_live = numbers.iter().copied().max().unwrap_or(0);
        if table.len() != max_live as usize + 1 {
            return Err(IdentityMismatch::TableSize {
                table: table.len(),
                max_live,
            });
        }
    }
    let live: BTreeSet<usize> = numbers
        .iter()
        .filter_map(|n| usize::try_from(*n).ok())
        .collect();
    let mut table_live = 0usize;
    let mut live_holes = 0usize;
    let mut stale_rows = 0usize;
    let mut first_slot: Option<usize> = None;
    for (idx, &owner) in table.iter().enumerate() {
        if idx == 0 {
            continue; // reserved best-effort row
        }
        if live.contains(&idx) {
            if owner == u16::MAX {
                live_holes += 1; // a hole in a LIVE slot
                first_slot.get_or_insert(idx);
            } else {
                table_live += 1;
            }
        } else if owner != u16::MAX {
            stale_rows += 1; // a stale live row at a non-live numeric
            first_slot.get_or_insert(idx);
        }
    }
    if live_holes > 0 || stale_rows > 0 {
        return Err(IdentityMismatch::TableRows {
            live_holes,
            stale_rows,
            first_slot: first_slot.unwrap_or(0),
        });
    }
    if table_live != live.len() {
        return Err(IdentityMismatch::LiveCount {
            table_live,
            live: live.len(),
        });
    }
    Ok(())
}

/// W3: the ONE placement-convergence rule. Compares the desired world key with
/// the applied report's desired key AND the applied ordered slot map (names,
/// numerics, owners; holes allowed) against the desired leaf projection, then
/// runs the bounded stale timer. It never suppresses emission: a mismatch only
/// starts the timer; at the bound it submits one `PLACEMENT_STALE`, forces a
/// report re-read, and keeps the normal diff cadence.
fn refresh_placement_stale(state: &mut BrokerState, desired_now: Option<&DataplaneTransaction>) {
    let Some(desired) = desired_now else {
        return;
    };
    let desired_key = state.last_desired_world_key.clone();
    let applied_key = state.applied.desired_key().map(str::to_owned);
    let converged = desired_key.is_some()
        && applied_key.as_deref() == desired_key.as_deref()
        && placement_identity_matches(state, desired);
    if converged {
        let was_stale = state.placement_stale_since.is_some() || state.placement_stale_reported;
        state.placement_stale_since = None;
        state.placement_stale_reported = false;
        state.placement_stale_polls = 0;
        if was_stale {
            let _ = urgent::clear_by_identity("PLACEMENT_STALE", "bridge-broker:placement-stale");
        }
        return;
    }
    // An intentional, non-forced `[maintenance_window]` hold is not a failed
    // convergence: suppress/clear `PLACEMENT_STALE` while the hold is active,
    // healthy (attached, has base, nothing in flight, not fenced), and still
    // within `force_apply_hours`.
    let maintenance_hold_active = state.deferred_maintenance.as_ref().is_some_and(|held| {
        !held.forced
            && now_unix().saturating_sub(held.first_deferred_unix)
                < state.maintenance.force_apply_hours.saturating_mul(3600)
    }) && state.pending.is_none()
        && state.segment.is_some()
        && state.applied.has_base()
        && state.terminal_fence.is_none();
    if maintenance_hold_active {
        let was_stale = state.placement_stale_since.is_some() || state.placement_stale_reported;
        state.placement_stale_since = None;
        state.placement_stale_reported = false;
        state.placement_stale_polls = 0;
        if was_stale {
            let _ = urgent::clear_by_identity("PLACEMENT_STALE", "bridge-broker:placement-stale");
        }
        return;
    }
    let now = Instant::now();
    // The IDENTICAL-KEYS race (PLACEMENT_STALE_DIAGNOSIS.md): the keys match but
    // the base is still the interim ACK fold, so only the authoritative report
    // can prove convergence. Ask for it NOW, on the first unconverged tick,
    // instead of waiting out the periodic re-read (60 s > the 30 s bound). A
    // report that never confirms still alerts at the bound (the semantics are
    // unchanged: only a Report-proven identity converges).
    if state.placement_stale_since.is_none()
        && applied_key.is_some()
        && applied_key == desired_key
        && state.applied.provenance() != Some(applied::BaseProvenance::Report)
    {
        state.report_reread_due = true;
    }
    let since = *state.placement_stale_since.get_or_insert(now);
    state.placement_stale_polls = state.placement_stale_polls.saturating_add(1);
    let elapsed = now.saturating_duration_since(since);
    if !state.placement_stale_reported
        && (elapsed >= PLACEMENT_STALE_AFTER || state.placement_stale_polls >= PLACEMENT_STALE_POLLS)
    {
        state.placement_stale_reported = true;
        state.placement_stale_episodes = state.placement_stale_episodes.saturating_add(1);
        let _ = urgent::submit(
            UrgentSource::System,
            UrgentSeverity::Warning,
            "PLACEMENT_STALE".to_string(),
            format!(
                "The dataplane has not finished applying the latest shaping configuration after \
                 {}s ({}). Re-checking the dataplane state and retrying automatically.",
                elapsed.as_secs(),
                placement_unconverged_reason(
                    state,
                    applied_key.as_deref(),
                    desired_key.as_deref(),
                    Some(desired),
                ),
            ),
            None,
            Some("bridge-broker:placement-stale".to_string()),
        );
        state.report_reread_due = true;
        state.report_reread_at = Some(now);
    }
}

/// Raise `BRIDGE_SEAM_REPLACED` once, only when the replaced seam has not been
/// re-attached within [`SEAM_RECOVERY_BOUND`] (the bridge did not come back).
fn maybe_report_seam_unrecovered(state: &mut BrokerState, now: Instant) {
    let Some(replaced) = state.seam_replaced.as_mut() else {
        return;
    };
    let waited = now.saturating_duration_since(replaced.since);
    if replaced.reported || waited < SEAM_RECOVERY_BOUND {
        return;
    }
    replaced.reported = true;
    urgent::submit(
        UrgentSource::System,
        UrgentSeverity::Warning,
        "BRIDGE_SEAM_REPLACED".to_string(),
        format!(
            "The dataplane bridge restarted {}s ago and has not reconnected yet, so configuration \
             updates cannot be applied. Check `systemctl status libreqos-bridge` and \
             `journalctl -u libreqos-bridge`.",
            waited.as_secs()
        ),
        None,
        Some("bridge-broker:seam-replaced".to_string()),
    );
}

/// A successful attach after a replaced seam: the restart recovered. Log it and
/// clear any not-recovered alert.
fn note_seam_reattached(state: &mut BrokerState) {
    if let Some(replaced) = state.seam_replaced.take() {
        info!(
            event = "BRIDGE_RESTART_RECOVERED",
            after_secs = Instant::now().saturating_duration_since(replaced.since).as_secs(),
            alerted = replaced.reported,
            "bridge restart recovered: the control seam is re-attached"
        );
        let _ = urgent::clear_by_identity("BRIDGE_SEAM_REPLACED", "bridge-broker:seam-replaced");
    }
}

/// Issue #339 U3 (A2): resolves the desired block list from its configured
/// source. Called once per step, before any emit decision — the list is read at
/// the emit boundary, never captured at broker start.
///
/// A config LOAD FAILURE keeps the previous list and reports once: publishing an
/// EMPTY list would CLEAR the operator's block table, so a transient read error
/// must never be mistaken for "the operator removed every rule".
fn refresh_block_list(state: &mut BrokerState) {
    match &state.block_list_source {
        #[cfg(test)]
        BlockListSource::Fixed(list) => {
            let list = list.clone();
            apply_block_list(state, Ok(list));
        }
        BlockListSource::Live => {
            let loaded = lqos_config::load_config()
                .map(|config| config.blocked_prefixes_parsed())
                .map_err(|error| format!("{error:?}"));
            apply_block_list(state, loaded);
        }
    }
}

/// The half of [`refresh_block_list`] that a test can drive: install a resolved
/// list, or keep the previous one when the config could not be read.
///
/// Issue #339 U3 (review REV-T4): the source resolution (`load_config`) is the
/// only part left untested — it needs the process-global config — while the
/// state transition that matters (a load failure is NEVER an empty list, so it
/// must never clear the operator's block table) is pinned here.
///
/// Side effects: writes `blocked_prefixes` and `block_list_load_failed`; on the
/// FIRST failed load it emits one warn (not one per 2 s step).
fn apply_block_list(
    state: &mut BrokerState,
    loaded: Result<Vec<lqos_config::BlockedPrefix>, String>,
) {
    match loaded {
        Ok(list) => {
            state.blocked_prefixes = list;
            state.block_list_load_failed = false;
        }
        Err(error) => {
            if !state.block_list_load_failed {
                state.block_list_load_failed = true;
                warn!(
                    event = "BLOCK_LIST_CONFIG_UNREADABLE",
                    "the block list could not be read from the config ({error}); keeping the \
                     last known list — a load failure is never an empty list (issue #339 U3)"
                );
            }
        }
    }
}

#[cfg(test)]
fn step(artifact: &PathBuf, state: &mut BrokerState) {
    let mut effective_cache = EffectiveCache::default();
    step_with_activity(artifact, state, None, &mut effective_cache);
}

fn step_with_activity(
    artifact: &PathBuf,
    state: &mut BrokerState,
    peer_activity: Option<&PeerActivity>,
    effective_cache: &mut EffectiveCache,
) {
    // Issue #339 U3 (A2): resolve the DESIRED block list at the emit boundary —
    // the list is operator config, so the read happens HERE (per step), not at
    // broker start.
    refresh_block_list(state);
    // `lqos-8h8` (c): consume any operator override (apply-now / break-glass).
    refresh_maintenance_control(state);
    // 1. Seam liveness/attach (10s cadence while absent).
    // A re-attach adopts the bridge's report against the effective desired
    // world derived from the cached artifact (peer-cap overlay included).
    let attach_base = if peer_activity.is_some() {
        state
            .artifact_cache
            .as_ref()
            .map(|(_, _, artifact)| Arc::clone(artifact))
    } else {
        None
    };
    let attach_effective = attach_base
        .map(|base| effective_cache.resolve(base, peer_activity, Instant::now()));
    if state.segment.is_none() {
        maybe_report_seam_unrecovered(state, Instant::now());
        state.attach_polls += 1;
        if state.attach_polls >= RETRY_ATTACH_EVERY {
            state.attach_polls = 0;
            match SeamSegment::attach(SEGMENT_NAME) {
                Ok(segment) => {
                    let boot = segment.boot_id;
                    state.segment = Some(segment);
                    // G2: a different bridge boot invalidated the
                    // baseline — RESET the belief (A3 owner) and re-reconcile.
                    state.applied.reset();
                    clear_cpu_workers_snapshot();
                    // AUDIT GAP 3 (the reviewer rev 4754): the base SETTER marker — a
                    // re-attach RESET to None (the third setter; R2b covers the ack
                    // fold, the adopt is marker 2).
                    info!(
                        event = "BASE_RESET_NONE",
                        "broker base reset to None on re-attach (A3 owner)"
                    );
                    state.pending = None;
                    state.terminal_fence = None;
                    state.deferred_maintenance = None;
                    state.maintenance_force_origin_unix = None;
                    // L2-5: a re-attach clears the held set (the bridge re-ran
                    // its site layer or restarted — retry everything).
                    state.held_ops.clear();
                    state.held_structural_key = None;
                    state.held_retry_at = None;
                    state.held_retries = 0;
                    state.bad_layout_reported = false;
                    // U1/W5: a successful attach means the pair now agrees —
                    // clear the protocol-mismatch + bad-layout surfaces.
                    let _ = urgent::clear_by_identity(
                        "BRIDGE_PROTOCOL_MISMATCH",
                        "bridge-broker:protocol-mismatch",
                    );
                    note_seam_reattached(state);
                    info!(
                        "Bridge broker attached (boot_id {:02x?}); baseline reset — \
                         full desired state will be (re)emitted",
                        boot
                    );
                    // R3 + A3: ADOPT / RECONCILE the bridge's fence-committed
                    // applied state as the baseline (the report is the TRUTH).
                    // The shared cadence re-reads this periodically so a failed
                    // adopt RECOVERS automatically (A1 HOLD + re-ask).
                    reconcile_from_report_with(state, false, attach_effective.as_deref(), None);
                }
                Err(AttachError::Absent) => {}
                Err(AttachError::ProtocolMismatch { bridge, expected }) => {
                    if !state.bad_layout_reported {
                        // U1/W5 (the atomic-upgrade guard): the bridge's
                        // PROTOCOL_VERSION differs from this lqosd's. The attach
                        // is REFUSED (no silent ack-ring stride mismatch) and
                        // surfaced LOUDLY + actionably.
                        warn!(
                            "BRIDGE_PROTOCOL_MISMATCH: bridge protocol {bridge} != lqosd \
                             {expected} — attach refused (fail-closed)"
                        );
                        urgent::submit(
                            UrgentSource::System,
                            UrgentSeverity::Error,
                            "BRIDGE_PROTOCOL_MISMATCH".to_string(),
                            format!(
                                "Version mismatch between the dataplane bridge (protocol {bridge}) \
                                 and lqosd (protocol {expected}). Configuration updates are paused \
                                 until both the libreqos and libreqos-dataplane packages are \
                                 upgraded to matching versions."
                            ),
                            None,
                            Some("bridge-broker:protocol-mismatch".to_string()),
                        );
                        state.bad_layout_reported = true;
                    }
                }
                Err(AttachError::BadLayout(why)) => {
                    if !state.bad_layout_reported {
                        // Review fix 5: surface ONCE (warn + urgent),
                        // not every 10s cadence.
                        warn!("Bridge seam attach failed (bad layout): {why}");
                        urgent::submit(
                            UrgentSource::System,
                            UrgentSeverity::Warning,
                            "BRIDGE_SEAM_BAD_LAYOUT".to_string(),
                            format!(
                                "The dataplane control channel has an incompatible layout ({why}), \
                                 so configuration updates cannot be applied. Verify that libreqos \
                                 and libreqos-dataplane are running matching versions and restart \
                                 both services."
                            ),
                            None,
                            Some("bridge-broker:bad-layout".to_string()),
                        );
                        state.bad_layout_reported = true;
                    }
                }
            }
        }
    } else if state.pending.is_none() {
        // 1b. Idle-path liveness (ghost-segment card §3, fix shape (i)):
        // the attach poll above runs only while absent and the G4 arm only
        // with a pending, so a bridge-only restart in steady state is
        // otherwise invisible indefinitely. On the same ~10s cadence, poll
        // the seam's inode identity; a replaced (or absent) segment drops
        // to None so the existing attach/G2/re-emit machinery recovers.
        state.liveness_polls += 1;
        if state.liveness_polls >= RETRY_ATTACH_EVERY {
            state.liveness_polls = 0;
            if let Some(segment) = state.segment.as_ref()
                && segment.is_replaced(SEGMENT_NAME)
            {
                // A bridge restart is EXPECTED: log it and re-attach. Only a
                // bridge that does not come back within SEAM_RECOVERY_BOUND is
                // surfaced (`maybe_report_seam_unrecovered`).
                warn!("Bridge seam replaced while idle (bridge restart) — re-attaching");
                state.seam_replaced.get_or_insert(SeamReplaced {
                    since: Instant::now(),
                    reported: false,
                });
                state.segment = None;
            }
        }
    }

    // 2a. `lqos-74t.102` §2.4(10): refresh the CURRENT artifact identity on
    // EVERY step, before the report reconcile. It is also before resolving an
    // in-flight publish so §2.4(14) can compare the trigger key with the c5
    // desired key on the same step the ack resolves.
    let desired_now = read_artifact_cached(artifact, &mut state.artifact_cache);
    // Derive the effective world (pristine cached artifact plus the peer-cap
    // overlay) before recording the desired key or running any adoption,
    // projection, diff, or encode. Disabled/no-active-peer cases borrow the
    // original cached artifact without a scan or key recompute.
    let effective_now = desired_now
        .as_ref()
        .map(|base| effective_cache.resolve(Arc::clone(base), peer_activity, Instant::now()));
    if let Some(effective) = effective_now.as_deref() {
        state.last_desired_generation = Some(effective.tx().generation.clone());
        // W2: the key was computed once from this exact parse (or from the
        // capped effective overlay), never per op per tick.
        state.last_desired_world_key = Some(effective.content_key().to_string());
    }
    // Publish the peer-cap reservation map from the AUTHORITATIVE desired
    // effective world only (never the preliminary attach resolution above).
    // An unavailable desired world clears the snapshot so stale values cannot
    // remain; disabled peer coordination publishes and allocates nothing.
    if peer_activity.is_some() {
        let reservations = effective_now
            .as_deref()
            .and_then(EffectiveDesired::reservations);
        crate::peer_coordination::publish_peer_reserved_kbps(reservations);
    }

    // 2. Resolve any in-flight publish first (G3: newest-wins only
    //    after the current ack resolves).
    if let Some(pending) = state.pending.take() {
        match resolve_pending(state, pending, effective_now.as_deref()) {
            Resolve::Retained(pending) => state.pending = Some(*pending),
            Resolve::Cleared => {}
        }
    }

    // 2b. A3 cadence (`docs/broker_applied_single_source_card.md` §2 criterion
    //     2): re-read the applied-state report (the TRUTH) while idle, so a
    //     failed adopt recovers AUTOMATICALLY and the interim ack-fold cannot
    //     drift within a session. A pending sequence owns the base — do not
    //     re-base mid-flight. This runs AFTER 2a so the c5 key is live.
    if state.pending.is_none() {
        maybe_reread_report(state, effective_now.as_deref());
    }

    // 2c. W3: ONE convergence rule. The capture no longer arms a gate; a
    // mismatch starts the bounded stale timer and never suppresses emission.
    refresh_placement_stale(state, effective_now.as_deref().map(EffectiveDesired::tx));

    // 3. Start a new publish when idle. C3(b): a consecutive-reject backoff
    // throttles the re-diff instead of a per-tick reject storm.
    let backoff_active = state
        .backoff_until
        .is_some_and(|deadline| std::time::Instant::now() < deadline);
    if state.pending.is_none()
        && !backoff_active
        && let Some(effective) = effective_now.as_deref()
    {
        let desired = effective.tx();
        // R3 rider (F8): the steady key must be FLOOR-CONSISTENT —
        // semantic_diff floors desired at entry, and post-adoption the
        // baseline holds PUBLISHED (already-floored) content. Keying the
        // RAW desired made any suspended (0/0) circuit in config force
        // an empty re-diff on every 2s poll, forever.
        let desired_structural = translate::structural_identity(desired);
        // Duplicate mapping identities (card `docs/duplicate_mapping_alerts_card.md`):
        // an identity bound to >1 circuit is silently misclassified by the LPM.
        // Warn once per identity; CLEAR when it resolves (the issue TTL is 24h, so
        // clear-on-resolve is load-bearing). Cold path; NO hold, NO reject, NO hot
        // path. Ignored subnets are filtered upstream (U4) ⇒ no 192.168.x false hit.
        let duplicates = translate::duplicate_mapping_identities(desired);
        let current: BTreeSet<String> = duplicates
            .iter()
            .map(|(identity, _)| identity.clone())
            .collect();
        for (identity, circuits) in &duplicates {
            urgent::submit(
                UrgentSource::System,
                UrgentSeverity::Warning,
                "DUPLICATE_MAPPING_IDENTITY".to_string(),
                format!(
                    "IP or address \"{identity}\" is assigned to {} circuits ({}). Traffic for \
                     this address can only be shaped under one circuit; remove the duplicate \
                     assignment in ShapedDevices.csv or your CRM integration.",
                    circuits.len(),
                    circuits.join(", ")
                ),
                None,
                Some(identity.clone()),
            );
        }
        for identity in state.duplicate_mapping_alerts.difference(&current) {
            let _ = urgent::clear_by_identity("DUPLICATE_MAPPING_IDENTITY", identity);
        }
        state.duplicate_mapping_alerts = current;
        // L2-5: when the desired STRUCTURE changes, drop the held set so the
        // quarantined op is re-attempted (it may now be appliable). A re-attach
        // clears it too (above).
        if state
            .held_structural_key
            .as_deref()
            .is_some_and(|held| held != desired_structural.as_str())
        {
            state.held_ops.clear();
            state.held_structural_key = None;
            state.held_retry_at = None;
            state.held_retries = 0;
        }
        // CARD §2 + URGENT (jackrabbit stall): bounded AUTO-RETRY — past the retry
        // cadence, drop the hold for ONE attempt so a TRANSIENT cause self-clears
        // without a re-attach. CAPPED at `HELD_RETRY_MAX`: a GENUINELY-unappliable
        // op (a span-changing generated move, a retire whose applied subtree is
        // non-empty) never clears by re-emitting, so after the cap the broker
        // STOPS retrying (keeps the hold; the fence is a bug-catcher, not a
        // reject loop) — it clears only on a structural change or re-attach.
        if !state.held_ops.is_empty()
            && state
                .held_retry_at
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.held_retry_at = None;
            if state.held_retries < HELD_RETRY_MAX {
                state.held_retries += 1;
                state.held_ops.clear();
                state.held_structural_key = None;
            }
        }
        // LKG-as-cache (`docs/lkg_as_cache_card.md` §5): the empty-seed
        // CONTINGENCY is DELETED — under the cache model the bridge always
        // REBUILDS from the desired + reports, so the no-base HOLD resolves by
        // ADOPT; an empty-seed is a second-truth fallback (retired).
        // L2-2/L2-3: publish the APPLIABLE PROJECTION — desired minus the held
        // op(s) and their dependents — so rates and unaffected structural work
        // keep applying (Linux parity: never freeze the qdisc).
        // A1 (`docs/broker_applied_single_source_card.md`): a MISSING applied base
        // is SURFACED (and the producer holds + RE-ASKS) — never fabricate a
        // full-world. The A3 cadence (step 2b) re-reads the report so recovery is
        // automatic and the surface clears when a base returns.
        if !state.applied.has_base() {
            state.deferred_maintenance = None;
            let _ = urgent::submit(
                UrgentSource::System,
                UrgentSeverity::Warning,
                "BRIDGE_APPLIED_UNAVAILABLE".to_string(),
                "Could not read the active shaping state from the dataplane. Existing traffic \
                 shaping continues normally, and configuration updates will resume automatically \
                 once the dataplane responds."
                    .to_string(),
                None,
                Some("bridge-broker:applied-unavailable".to_string()),
            );
        } else {
            let _ = urgent::clear_by_identity(
                "BRIDGE_APPLIED_UNAVAILABLE",
                "bridge-broker:applied-unavailable",
            );
        }
        // P7/B3 retired (R3 card §2, DRIVER (b)): the projection is always
        // `desired − held` (the REJECT-driven hold) — never a full-desired bypass.
        // W1: both steps BORROW on the steady path (nothing held, nothing to
        // floor — the artifact is floored at the source), so an idle tick copies
        // no world. A held op or a suspended pair is the only way to flip
        // `Cow::Owned`, and both are rare by construction.
        let projected = translate::project_desired(desired, state.applied.tx(), &state.held_ops);
        let floored = translate::apply_suspend_floor(&projected);
        let desired_key = translate::content_key(&floored);
        // Issue #339 U3: the block list's convergence term, BESIDE the world
        // key. The list is config that rides every emitted transaction in full,
        // so it must be published when the bridge's applied list is UNKNOWN (a
        // fresh broker, or a boot/attach reset — the A3 bridge-restart case)
        // or when it differs from the configured list. `None` (unknown) counts
        // as "needs publish" in both directions: never assume, always re-assert.
        let desired_blocked = translate::blocked_prefixes_for_wire(&state.blocked_prefixes);
        let block_list_needs_publish = state
            .applied
            .block_list()
            .is_none_or(|applied| applied != desired_blocked.as_slice());
        let already_applied = state.applied.key() == Some(desired_key.as_str())
            && !block_list_needs_publish;
        if already_applied {
            state.deferred_maintenance = None;
            state.maintenance_force_origin_unix = None;
        }
        // WP2 (`docs/wp2_wp3_fence_convergence_and_adopt_card.md`): the TERMINAL
        // fence is keyed on the STRUCTURAL identity (never the shaping
        // generation, never the rate-inclusive content key). The M-A Baseline
        // fence-open hunk is DROPPED here — C-A deleted that arm.
        let failed_this_generation =
            terminal_fenced(state.terminal_fence.as_deref(), &desired_structural);
        if failed_this_generation {
            state.deferred_maintenance = None;
        }
        // AVAIL 0(c) MINT seam: the identity is the artifact content key vs
        // the last-applied key; matching identities CONVERGE (reset).
        // L2: NO world-freeze — the projection is always attempted; a held op
        // simply does not appear in it.
        if !already_applied && !failed_this_generation {
            let outcome = translate::semantic_diff(
                &projected,
                state.applied.tx(),
                state.slot_order.as_deref(),
                // Issue #339 U1 (#339 U3: the list itself is read at the emit
                // boundary, never captured here): the operator's list, in
                // operator order. The diff never reads the process-global
                // config (review REV-C4).
                &state.blocked_prefixes,
                block_list_needs_publish,
            );
            // lqos-74t.54 (#1189): ALWAYS-ON structural-remove capture. The
            // verdict describes TAIL-CONTIGUITY only; the full removed set is
            // emitted either way, so this is diagnostic (rationale:
            // `docs/lqos_74t_54c_removednottail_rebuild_card.md`).
            if outcome.removal_capture.removed.is_empty() {
                state.last_removal = None;
            } else {
                let capture = outcome.removal_capture.clone();
                // Log on a CHANGE only: the same capture repeats every tick
                // while the emitted remove is in flight (the rebuild-latency
                // window), and a routine transient must not log each time. The
                // capture itself is still published on every tick.
                match removal_log_decision(&capture, state.last_removal.as_ref()) {
                    RemovalLogDecision::SingleTailRemove => {
                        info!(
                            event = "STRUCTURAL_REMOVE_CAPTURE",
                            removed = ?capture.removed,
                            slot_table_len = capture.slot_table_len,
                            slot_order_available = capture.slot_order_available,
                            suffix = capture.suffix,
                            "single tail structural remove captured (lqos-74t.54)"
                        );
                    }
                    RemovalLogDecision::RebuildShaped
                    | RemovalLogDecision::UnknownWithoutSlotTable => {
                        // Every other shape — an interior member, two or more
                        // removals (even a clean tail run), or a mixed delta —
                        // is converged by the bridge's rebuild, not in place.
                        // WITHOUT a slot table that route is not KNOWN, and the
                        // diagnostic must not assert it (review REV-C2).
                        let route = if capture.slot_order_available {
                            "the bridge converges it through its forced cold rebuild (R3); \
                             no hold, no fence"
                        } else {
                            "with no slot table the route is UNKNOWN — it may apply in \
                             place or take the forced rebuild; no hold, no fence"
                        };
                        warn!(
                            event = "NON_SUFFIX_STRUCTURAL_REMOVE",
                            removed = ?capture.removed,
                            removed_count = capture.removed.len(),
                            slot_table_len = capture.slot_table_len,
                            slot_order_available = capture.slot_order_available,
                            suffix = capture.suffix,
                            not_incrementally_appliable = ?capture.non_suffix,
                            "structural remove set is not a single tail remove — the FULL \
                             set is emitted and {route} (lqos-74t.54, #1189)"
                        );
                    }
                    RemovalLogDecision::NoLog => {}
                }
                state.last_removal = Some(capture);
            }
            // §`lqos-74t.12`: refresh the aged pure-site deferral set — stamp a
            // site's first-seen time, clear it once a circuit rides it, and emit
            // ONE loud event per newly-deferred site (never silent).
            let now = now_unix();
            let deferred_now: BTreeSet<&str> =
                outcome.deferred_sites.iter().map(String::as_str).collect();
            state
                .deferred_sites
                .retain(|site, _| deferred_now.contains(site.as_str()));
            for site in &outcome.deferred_sites {
                if !state.deferred_sites.contains_key(site) {
                    state.deferred_sites.insert(site.clone(), now);
                    warn!(
                        event = "DEFERRED_SITE_CREATE",
                        site = %site,
                        "new site has no circuit yet — deferring its create (zero dataplane \
                         effect); it emits with its first circuit add (lqos-74t.12)"
                    );
                }
            }
            // §`lqos-74t.13`/`.15`(d): track the RETIRE deferrals the same way —
            // a site whose applied subtree still bears circuits is deferred one
            // generation (surfaced, never silent).
            let deferred_retires_now: BTreeSet<&str> =
                outcome.deferred_retires.iter().map(String::as_str).collect();
            state
                .deferred_retires
                .retain(|site, _| deferred_retires_now.contains(site.as_str()));
            for site in &outcome.deferred_retires {
                if !state.deferred_retires.contains_key(site) {
                    state.deferred_retires.insert(site.clone(), now);
                    warn!(
                        event = "DEFERRED_SITE_RETIRE",
                        site = %site,
                        "retired site still bears applied circuits — deferring the site Remove \
                         one generation (lqos-74t.13/.15)"
                    );
                }
            }
            // F3-P: ONE coherent delta (or `None` = hold/steady). The broker no
            // longer drains a sequence; the bridge reconciles the change-set
            // against its own applied base.
            //
            // `lqos-74t.102` / #1189: the normal delta IS the remove payload —
            // the FULL removed set rides it. The bridge's detector runs before
            // any mutation and routes it to the cold rebuild, whose
            // `REBUILD_REQUIRED` ack the broker neither holds nor fences.
            let delta = outcome.delta;
            if let Some(delta) = delta {
                let baseline = outcome.baseline.unwrap_or_else(|| {
                    // Defensive (the emit path always carries a baseline when a
                    // delta exists): keep the applied world as the honest
                    // interim. The fold baseline is unused on a
                    // REBUILD_REQUIRED ack.
                    state
                        .applied
                        .tx()
                        .cloned()
                        .unwrap_or_else(|| desired.clone())
                });
                match seam::encode_transaction(&delta, state.last_desired_world_key.as_deref()) {
                    Ok(frames) => {
                        // `lqos-8h8`: the maintenance-window GATE (§14). A
                        // PAUSE-class delta while the window is CLOSED (and not
                        // forced) is HELD — the desired stays UNAPPLIED and is
                        // re-evaluated each tick; `semantic_diff` coalesces the
                        // net change at window-open. A PAUSE-FREE delta (the
                        // daily churn, `lpm_delta`, same-owner reparent) is
                        // NEVER held (pin 1).
                        if maintenance_should_hold(
                            state,
                            &delta,
                            projected.leaf_ops.len(),
                            &desired_key,
                        ) {
                            let _ = frames;
                        } else {
                            debug!(
                                "Bridge broker emitting {} op(s) for generation {} ({} frame(s))",
                                delta.inner_ops.len()
                                    + delta.leaf_ops.len()
                                    + delta.mapping_ops.len(),
                                delta.generation,
                                frames.len()
                            );
                            outcomes::record_emit(&delta.generation, 1, 1);
                            state.pending = Some(Pending {
                                frames,
                                pushed: 0,
                                awaiting_ack: false,
                                generation: delta.generation.clone(),
                                structural_key: desired_structural.clone(),
                                current_tx: delta,
                                seq_pos: 1,
                                seq_len: 1,
                                applied_after_current: baseline,
                                desired_key: state.last_desired_world_key.clone(),
                                attempt_retries: 0,
                                ack_timeouts: 0,
                            });
                        }
                    }
                    Err(_) => {
                        warn!(
                            "Bridge broker: transaction too large for the seam (generation {}); \
                             skipped until config changes",
                            delta.generation
                        );
                        outcomes::record_rejected(&delta.generation, "TOO_LARGE_FOR_SEAM");
                        // TERMINAL fence: keyed on the STRUCTURAL identity (WP2 /
                        // review) so a RATE-ONLY churn does NOT clear it.
                        state.terminal_fence = Some(desired_structural.clone());
                        state.deferred_maintenance = None;
                    }
                }
            } else {
                state.deferred_maintenance = None;
            }
        }
    }

    // L4 §5a + WP5: publish the operator SEAM_STATE snapshot the Bridge page reads.
    publish_convergence_snapshot(state);
}

enum Resolve {
    Retained(Box<Pending>),
    Cleared,
}

/// E3b: the operator-facing reason string for a terminal non-applied
/// outcome (surfaced verbatim by the UI, never retried).
/// `lqos-zxc.6`: the ack's declared drop source/timing + count, when present
/// (`AckDropsKind::None`/absent ⇒ `None` — nothing to render).
fn ack_drops(
    ack: &lqos_dataplane_types::wire::AckFrame,
) -> Option<(lqos_dataplane_types::wire::AckDropsKind, u32)> {
    ack.drops_kind()
        .filter(|kind| !matches!(kind, lqos_dataplane_types::wire::AckDropsKind::None))
        .map(|kind| (kind, ack.dropped_packets()))
}

/// The operator-facing name for a broker outcome: the contract crate's
/// [`AckOutcome::wire_name`] for every wire outcome, so this cannot diverge from
/// the producer's `outcome_name`. A `Rejected` name is already one of those, or
/// the broker-local `UNKNOWN_OUTCOME` for a code this build cannot decode.
fn reject_reason(outcome: &ack_map::PublishOutcome) -> &'static str {
    match outcome {
        ack_map::PublishOutcome::Applied => AckOutcome::Applied.wire_name(),
        ack_map::PublishOutcome::AttemptExhausted => AckOutcome::AttemptExhausted.wire_name(),
        ack_map::PublishOutcome::ObserveMode => AckOutcome::RejectedObserveMode.wire_name(),
        ack_map::PublishOutcome::RebuildRequired => AckOutcome::RebuildRequired.wire_name(),
        ack_map::PublishOutcome::Rejected(name) => name,
    }
}

/// F3-B §3b (`docs/f3b_r3_runtime_rebuild_and_s3b_work_order.md` required 4): the
/// PURE routing disposition `resolve_pending` applies to a typed ack outcome.
/// A mechanics `REJECTED_STRUCTURAL_OP` quarantines + surfaces + retries;
/// `REBUILD_REQUIRED` does NEITHER (the bridge cold-rebuilds; the broker waits
/// for the post-rebuild report).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutcomeDisposition {
    /// Quarantine the rejected ops (`held_ops_from_tx` + `HELD_RETRY`).
    quarantine: bool,
    /// Set the generation `terminal_fence`.
    fence: bool,
    /// Record a terminal reject / surface it as one.
    reject: bool,
}

fn outcome_disposition(outcome: ack_map::PublishOutcome) -> OutcomeDisposition {
    match outcome {
        ack_map::PublishOutcome::Applied
        | ack_map::PublishOutcome::AttemptExhausted
        | ack_map::PublishOutcome::ObserveMode
        | ack_map::PublishOutcome::RebuildRequired => OutcomeDisposition {
            quarantine: false,
            fence: false,
            reject: false,
        },
        ack_map::PublishOutcome::Rejected(ack_map::STRUCTURAL_REJECT) => OutcomeDisposition {
            quarantine: true,
            fence: false,
            reject: true,
        },
        ack_map::PublishOutcome::Rejected(_) => OutcomeDisposition {
            quarantine: false,
            fence: true,
            reject: true,
        },
    }
}


fn resolve_pending(
    state: &mut BrokerState,
    mut pending: Pending,
    effective: Option<&EffectiveDesired>,
) -> Resolve {
    let Some(segment) = state.segment.as_mut() else {
        // No segment: drop the in-flight frames; the artifact diff
        // regenerates them after the next successful attach. The
        // operator surface settles this attempt honestly — the
        // generation re-emits (and re-pends) after re-attach.
        outcomes::record_rejected(&pending.generation, "SEAM_LOST");
        // §2.4(9): losing the push before a real attach is not permission
        // to lose the trigger. Keep the gate and replay after attach.
        return Resolve::Cleared;
    };
    // Push-once (review fix 1): write only unwritten frames; once the
    // transaction is fully in the ring, WAIT ONLY — re-pushing on ack
    // silence would queue a duplicate publish and misattribute its
    // stale ack to the next transaction.
    while pending.pushed < pending.frames.len() {
        match segment.push_frame(&pending.frames[pending.pushed]) {
            Ok(()) => pending.pushed += 1,
            Err(_) => {
                warn!(
                    "Bridge seam ring full pushing generation {} (frame {}/{}); \
                     will resume where it left off",
                    pending.generation,
                    pending.pushed,
                    pending.frames.len()
                );
                return Resolve::Retained(Box::new(pending));
            }
        }
    }
    pending.awaiting_ack = true;
    let Some(ack) = segment.wait_ack(ack_timeout()) else {
        pending.ack_timeouts += 1;
        // G4: liveness — a replaced segment (bridge restart) means
        // these frames went nowhere; re-attach and re-baseline.
        if segment.is_replaced(SEGMENT_NAME) {
            info!("Bridge seam replaced mid-publish (ack silence) — re-attaching");
            outcomes::record_rejected(&pending.generation, "SEAM_LOST");
                state.segment = None;
            return Resolve::Cleared;
        }
        if pending.ack_timeouts >= ACK_SILENCE_MAX_TIMEOUTS {
            // `lqos-74t.101`: ACK silence is NOT a bridge-reported fence. The
            // bridge may have applied late (the 90 s convergence bound is
            // inside this 120 s ACK window), so re-read the applied report
            // BEFORE any terminal decision. A matching late report is adopted
            // as the truth; no reject/fence/divergence is raised.
            if adopt_late_from_report(
                state,
                effective,
                &pending.generation,
                pending.desired_key.as_deref(),
            ) {
                state.record_applied_reset();
                outcomes::record_applied(&pending.generation);
                state.report_reread_due = false;
                state.deferred_maintenance = None;
                state.maintenance_force_origin_unix = None;
                return Resolve::Cleared;
            }
            // No matching late apply: stay fail-closed. Keep the attempt
            // open (no new publish, no terminal fence, no BRIDGE_PUBLISH_
            // REJECTED) and keep re-reading. Only a bridge-reported fence may
            // terminal an ACK-silence attempt.
            state.report_reread_due = true;
            state.report_reread_at = Some(Instant::now() + REPORT_REREAD_RETRY);
                warn!(
                event = "ACK_SILENCE_LATE_WAIT",
                generation = %pending.generation,
                timeouts = pending.ack_timeouts,
                "no matching late-applied report in the broker ACK window; keeping the \
                 attempt fail-closed (no terminal reject / no fence) and re-reading"
            );
            pending.ack_timeouts = 0;
            return Resolve::Retained(Box::new(pending));
        }
        // Still waiting: NO re-push — the bridge may still be
        // processing the attempt in flight.
        return Resolve::Retained(Box::new(pending));
    };
    let outcome = ack_map::classify(ack.outcome_code());
    match outcome {
        ack_map::PublishOutcome::Applied => {
            ack_map::record_applied();
            state.record_applied_reset();
            // AVAIL 0(c): a successful apply is CONVERGENCE on the publish +
            // ack legs (the diff closes -> reset).
            debug!(
                "Bridge applied generation {} (fence {})",
                ack.generation_str(),
                ack.fence_epoch()
            );
            // the sidebar UI-hygiene card: the seam-replaced red lives only while actually
            // degraded — the first generation applied after re-attach + full
            // re-emission clears it (the 24h TTL still retires genuinely
            // unresolved classes). Idempotent when nothing was raised.
            let _ = urgent::clear_by_identity("BRIDGE_SEAM_REPLACED", "bridge-broker:seam-replaced");
            // ROOT-2 heal: a structural reject is cleared once a world APPLIES
            // (the bridge re-ran the site layer, or an operator reloaded it).
            // L2: a projection apply does NOT clear a held op (the op is still
            // quarantined) — clear the structural urgent only once the hold is
            // gone (real convergence). A re-attach also clears the hold.
            if state.held_ops.is_empty() {
                let _ = urgent::clear_by_identity(
                    "BRIDGE_PUBLISH_REJECTED",
                    "bridge-broker:structural",
                );
                // The SAME real-convergence gate heals the rebuild alert: a world
                // APPLIED (the cold rebuild ran and the post-rebuild report landed)
                // ⇒ the request is served. Its stable identity means ONE item,
                // cleared here — it never accumulates per generation.
                let _ = urgent::clear_by_identity(
                    "BRIDGE_REBUILD_REQUIRED",
                    "bridge-broker:rebuild",
                );
            }
            // Review fix 2: fold THIS transaction's baseline in
            // immediately — the baseline tracks the applied prefix, so
            // a later failure re-diffs to only the remaining work.
            // A3: the fold is the INTERIM projection (the report reconciles it
            // on the next cadence; a divergence surfaces and the report wins).
            // `lqos-101`: use the DESIRED world key STORED ON THE PENDING at
            // encode time — UNCONDITIONALLY. A mid-flight artifact advance can
            // change `last_desired_world_key`; the ack must label the world it
            // actually applied (the frame key), not the newer desired world.
            // `None` (sequence/replay/pre-fix) folds to the applied key.
            state.applied.fold_ack_with_desired(
                pending.applied_after_current.clone(),
                pending.desired_key.clone(),
                // Issue #339 U3: the block list this ACKed frame carried is now
                // the bridge's applied list (the install seam adopts a broker
                // frame's list verbatim, empty included).
                pending.current_tx.blocked_prefixes.clone(),
            );
            // AUDIT GAP 3: the base SETTER marker — folded from an APPLIED ack.
            debug!(
                event = "BASE_ACK_FOLD",
                generation = %pending.generation,
                inners = pending.applied_after_current.inner_ops.len(),
                "broker base folded from an applied ack"
            );
            // F3-P: ONE coherent delta ⇒ the pending publish is COMPLETE on its
            // ack — there is no per-step sequence to drain. The final fold above
            // is the projection. Mark an authoritative report re-read due right
            // away so step 2b upgrades provenance from `AckFold` to `Report` on
            // the same tick (avoiding 2s `PLACEMENT_STALE` blips when the stale
            // timer was already armed before the emit).
            state.report_reread_due = true;
            state.deferred_maintenance = None;
            state.maintenance_force_origin_unix = None;
            outcomes::record_applied(&pending.generation);
            Resolve::Cleared
        }
        ack_map::PublishOutcome::AttemptExhausted => {
            ack_map::surface(
                outcome,
                &pending.generation,
                ack.fence_epoch(),
                ack.reason(),
                &ack.identity_str(),
                ack_drops(&ack),
            );
            // AVAIL 0(c) VALIDATE seam: the bridge's bounded retries are
            // exhausted (the transaction could not be applied).
            pending.attempt_retries += 1;
            if pending.attempt_retries >= ATTEMPT_EXHAUSTED_MAX_RETRIES {
                outcomes::record_rejected(&pending.generation, AckOutcome::AttemptExhausted.wire_name());
                state.terminal_fence = Some(pending.structural_key.clone());
                state.deferred_maintenance = None;
                state.record_reject();
                // A3 cadence: a terminal reject marks a report re-read DUE.
                state.report_reread_due = true;
                // §2.4(19): AttemptExhausted is the same wait hazard as
                // ACK_SILENCE while the non-suffix gate is armed.
                        return Resolve::Cleared;
            }
            outcomes::record_retry(
                &pending.generation,
                pending.attempt_retries,
                ATTEMPT_EXHAUSTED_MAX_RETRIES,
            );
            std::thread::sleep(ATTEMPT_BACKOFF);
            // The ack proves the bridge consumed the attempt ("not
            // applied; retry") — a retry is a NEW delivery: reset the
            // push-once cursor and write again.
            pending.pushed = 0;
            pending.awaiting_ack = false;
            Resolve::Retained(Box::new(pending))
        }
        ack_map::PublishOutcome::RebuildRequired => {
            // F3-B §3b: the delta is not delta-expressible (a StructurallyInvalid
            // class) OR an owner-set/span mechanics violation — the bridge takes
            // its COLD, content-keyed REBUILD. EXPLICITLY do NOT quarantine
            // (`held_ops_from_tx`), arm `HELD_RETRY`, set `terminal_fence`, or
            // record a reject; surface the rebuild and wait for the post-rebuild
            // report (re-diff on the next tick).
            ack_map::surface(
                outcome,
                &pending.generation,
                ack.fence_epoch(),
                ack.reason(),
                &ack.identity_str(),
                ack_drops(&ack),
            );
            info!(
                event = "REBUILD_REQUIRED",
                generation = %pending.generation,
                "bridge reports REBUILD_REQUIRED — routing to the cold rebuild arm \
                 (no quarantine / no fence); awaiting the post-rebuild report"
            );
            // A3 cadence: re-read the report so the rebuilt key is observed.
            state.report_reread_due = true;
            Resolve::Cleared
        }
        other => {
            ack_map::surface(
                other,
                &pending.generation,
                ack.fence_epoch(),
                ack.reason(),
                &ack.identity_str(),
                ack_drops(&ack),
            );
            // AVAIL 0(c) VALIDATE seam: a typed bridge reject.
            outcomes::record_rejected(&pending.generation, reject_reason(&other));
            let disposition = outcome_disposition(other);
            if disposition.quarantine {
                // L2-1 (segment bookkeeping): QUARANTINE the rejected segment's
                // op(s) — do NOT freeze the world, and do NOT generation-fence
                // (the projection must publish on the NEXT tick for the SAME
                // generation). The held set clears when the desired structure
                // changes (L2-5) or on re-attach.
                state.held_ops.extend(translate::held_ops_from_tx(
                    &pending.current_tx,
                    state.applied.tx(),
                ));
                state.held_structural_key = Some(pending.structural_key.clone());
                // CARD §2: arm the bounded auto-retry so a transient cause clears
                // without an operator re-attach.
                state.held_retry_at = Some(Instant::now() + HELD_RETRY_BACKOFF);
            } else if disposition.fence {
                // A non-structural typed reject (bad frame/JSON, LPM prepare,
                // version mismatch, envelope) is not projection-fixable —
                // keep the generation fence.
                state.terminal_fence = Some(pending.structural_key.clone());
                state.deferred_maintenance = None;
            }
            state.record_reject();
            // A3 cadence: a terminal reject marks a report re-read DUE.
            state.report_reread_due = true;
            Resolve::Cleared
        }
    }
}

/// A parsed artifact: the world every consumer reads, plus the one content key
/// computed from it.
///
/// Shared by `Arc` for both parts (W1): the broker has exactly ONE actor thread,
/// so the "contention" is a refcount bump, and the whole point of the cache is to
/// avoid re-reading the file — re-cloning its contents per 2s poll defeated that.
/// The key is a PURE function of `tx`, computed once at parse, so it can never
/// disagree with the world it is cached beside (unlike a separately-keyed memo).
struct CachedArtifact {
    tx: DataplaneTransaction,
    content_key: String,
}

/// The effective desired world for one broker step: the pristine cached
/// artifact, optionally overlaid with peer caps on leaf rates.
///
/// The pristine artifact and cache are never mutated; `capped` is present only
/// when at least one leaf pair actually changed. `reservations` is `None` on
/// the disabled path (no allocation) and `Some` whenever the world was resolved
/// with peer coordination enabled, carrying the sparse peer-cap reservations.
struct EffectiveDesired {
    base: Arc<CachedArtifact>,
    capped: Option<CappedWorld>,
    reservations: Option<Arc<PeerReservations>>,
}

struct CappedWorld {
    tx: DataplaneTransaction,
    content_key: String,
}

impl EffectiveDesired {
    fn from_base(base: Arc<CachedArtifact>) -> Self {
        Self {
            base,
            capped: None,
            reservations: None,
        }
    }

    fn tx(&self) -> &DataplaneTransaction {
        match &self.capped {
            Some(capped) => &capped.tx,
            None => &self.base.tx,
        }
    }

    fn content_key(&self) -> &str {
        match &self.capped {
            Some(capped) => &capped.content_key,
            None => &self.base.content_key,
        }
    }

    fn reservations(&self) -> Option<&Arc<PeerReservations>> {
        self.reservations.as_ref()
    }
}

/// Per-actor cache of the derived effective artifact. A hit requires the exact
/// same cached base artifact (Arc identity) and the same activity revision.
/// The revision is obtained from `PeerActivity::pruned_revision_and_counts`
/// under the activity guard, so time-expired peers bump it even when the
/// network actor is stalled; on a miss that call materializes directional
/// counts once under the same guard, then the guard is released before the
/// cap overlay and content key are computed.
#[derive(Default)]
struct EffectiveCache {
    base: Option<Arc<CachedArtifact>>,
    /// `None` = disabled (neither peer activity nor an overlay); `Some` = the
    /// activity revision the capped effective world was derived from.
    activity_revision: Option<u64>,
    effective: Option<Arc<EffectiveDesired>>,
}

impl EffectiveCache {
    fn resolve(
        &mut self,
        base: Arc<CachedArtifact>,
        peer_activity: Option<&PeerActivity>,
        now: Instant,
    ) -> Arc<EffectiveDesired> {
        let Some(activity) = peer_activity else {
            if let (Some(cached_base), Some(cached_effective)) = (&self.base, &self.effective)
                && self.activity_revision.is_none()
                && Arc::ptr_eq(cached_base, &base)
            {
                return Arc::clone(cached_effective);
            }
            // Disabled: no scan, no clone, no content-key recompute.
            let effective = Arc::new(EffectiveDesired::from_base(base.clone()));
            self.base = Some(base);
            self.activity_revision = None;
            self.effective = Some(Arc::clone(&effective));
            return effective;
        };
        let known_revision = self
            .base
            .as_ref()
            .zip(self.effective.as_ref())
            .filter(|(cached_base, _)| Arc::ptr_eq(cached_base, &base))
            .and(self.activity_revision);
        let (revision, counts) = activity.pruned_revision_and_counts(now, known_revision);
        if let Some(cached_effective) = self.effective.as_ref()
            && known_revision == Some(revision)
        {
            return Arc::clone(cached_effective);
        }
        let counts = counts.expect("a cache miss materializes directional active counts");
        let effective = Arc::new(build_effective_desired(base.clone(), &counts));
        self.base = Some(base);
        self.activity_revision = Some(revision);
        self.effective = Some(Arc::clone(&effective));
        effective
    }
}

fn build_effective_desired(
    base: Arc<CachedArtifact>,
    counts: &crate::peer_coordination::allocation::ActiveDirectionCounts,
) -> EffectiveDesired {
    let (capped, reservations) =
        crate::peer_coordination::allocation::apply_peer_caps(
            &base.tx,
            |circuit_id, direction| counts.count(circuit_id, direction),
        );
    let reservations = Some(Arc::new(reservations));
    match capped {
        Cow::Borrowed(_) => EffectiveDesired {
            base,
            capped: None,
            reservations,
        },
        Cow::Owned(tx) => {
            let content_key = translate::content_key(&tx);
            EffectiveDesired {
                base,
                capped: Some(CappedWorld { tx, content_key }),
                reservations,
            }
        }
    }
}

/// Reads + parses the artifact unless its stat identity (mtime, size)
/// matches the last successful parse (review fix 3) — the poll is 2s
/// and a re-read/re-parse of an unchanged file every tick is waste.
fn read_artifact_cached(
    path: &PathBuf,
    cache: &mut Option<(std::time::SystemTime, u64, Arc<CachedArtifact>)>,
) -> Option<Arc<CachedArtifact>> {
    if let Ok(meta) = std::fs::metadata(path)
        && let Ok(mtime) = meta.modified()
        && let Some((cached_mtime, cached_size, cached)) = cache.as_ref()
        && mtime == *cached_mtime
        && meta.len() == *cached_size
    {
        return Some(Arc::clone(cached));
    }
    match std::fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<DataplaneTransaction>(&raw) {
            Ok(tx) => {
                let artifact = Arc::new(CachedArtifact {
                    content_key: translate::content_key(&tx),
                    tx,
                });
                if let Ok(meta) = std::fs::metadata(path)
                    && let Ok(mtime) = meta.modified()
                {
                    *cache = Some((mtime, meta.len(), Arc::clone(&artifact)));
                }
                Some(artifact)
            }
            Err(err) => {
                warn!(
                    "Bridge broker: artifact {} is unparseable ({err:?}); waiting \
                     for the next publish",
                    path.display()
                );
                None
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!("Bridge broker: cannot read {}: {err:?}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod artifact_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A temp artifact owned by the test. The name is unique (nanos + counter,
    /// like `shaped_devices_tracker/mod.rs`) and `Drop` removes it, so a failing
    /// assert cannot leave the fixture behind (REV-T3).
    struct TempArtifact {
        path: PathBuf,
    }

    impl TempArtifact {
        fn with_contents(contents: &str) -> Self {
            let fixture = Self {
                path: unique_artifact_path(),
            };
            fixture.write(contents);
            fixture
        }

        fn write(&self, contents: &str) {
            std::fs::write(&self.path, contents).expect("write the fixture artifact");
        }

        fn path(&self) -> &PathBuf {
            &self.path
        }
    }

    impl Drop for TempArtifact {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn unique_artifact_path() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be monotonic enough for tests")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "lqosd-artifact-cache-{}-{unique}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn fixture_world(generation: &str, leaves: usize) -> DataplaneTransaction {
        let rate = || lqos_dataplane_types::DataplaneRatePair {
            commit_kbps: 10_000,
            ceil_kbps: 20_000,
        };
        DataplaneTransaction {
            generation: generation.to_string(),
            inner_ops: Vec::new(),
            leaf_ops: (0..leaves)
                .map(|i| DataplaneLeafOp::Upsert {
                    circuit_id: format!("c{i}"),
                    parent_node_id: "site-1".to_string(),
                    download: rate(),
                    upload: rate(),
                    aqm: lqos_dataplane_types::DataplaneLeafAqm::None,
                    admin_up: true,
                })
                .collect(),
            mapping_ops: vec![lqos_dataplane_types::DataplaneMappingOp::Clear],
            lpm_delta: Vec::new(),
            steering_vlans: Vec::new(),
            schema_version: Some(2),
            apply_mode: Default::default(),
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        }
    }

    fn fixture_json(world: &DataplaneTransaction) -> String {
        serde_json::to_string(world).expect("serialize the fixture world")
    }

    /// W1: an UNCHANGED artifact is shared, never re-parsed or deep-cloned. The
    /// pointer identity is the contract — a `.clone()` reintroduced here would
    /// hand every reader its own copy of the world again.
    #[test]
    fn an_unchanged_artifact_is_shared_not_cloned() {
        let world = fixture_world("gen-shared", 0);
        let fixture = TempArtifact::with_contents(&fixture_json(&world));

        let mut cache = None;
        let first = read_artifact_cached(fixture.path(), &mut cache).expect("first read");
        let second = read_artifact_cached(fixture.path(), &mut cache).expect("cached read");
        assert!(
            Arc::ptr_eq(&first, &second),
            "a cached artifact must be SHARED, not cloned"
        );
        assert_eq!(first.tx.generation, "gen-shared");
        // The key travels WITH the parse it was computed from.
        assert_eq!(first.content_key, translate::content_key(&world));
    }

    /// REV-T2(a): a changed `(mtime, len)` identity is RE-READ, not served from
    /// the cache. Serving the cached world here is the stale-shaping failure
    /// mode, invisible to every test above because they never move the file.
    #[test]
    fn a_changed_artifact_is_reparsed_and_the_new_generation_is_visible() {
        let fixture = TempArtifact::with_contents(&fixture_json(&fixture_world("gen-1", 1)));
        let mut cache = None;
        let first = read_artifact_cached(fixture.path(), &mut cache).expect("first read");
        assert_eq!(first.tx.generation, "gen-1");

        // One more leaf changes the file LENGTH, so the miss cannot depend on
        // the filesystem's mtime granularity.
        let second_world = fixture_world("gen-2", 2);
        fixture.write(&fixture_json(&second_world));
        let second = read_artifact_cached(fixture.path(), &mut cache).expect("re-read");
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a changed artifact must be re-parsed, not shared"
        );
        assert_eq!(second.tx.generation, "gen-2");
        assert_eq!(second.content_key, translate::content_key(&second_world));

        // The re-parse REPLACES the cache entry, so the next poll is a hit again.
        let third = read_artifact_cached(fixture.path(), &mut cache).expect("cached read");
        assert!(Arc::ptr_eq(&second, &third));
    }

    /// REV-T2(b): an unparseable artifact returns `None` and must NOT evict the
    /// last good parse — a torn write during publish is transient, and dropping
    /// the world would leave the broker with nothing to re-diff against.
    #[test]
    fn an_unparseable_artifact_returns_none_and_keeps_the_previous_parse_cached() {
        let fixture = TempArtifact::with_contents(&fixture_json(&fixture_world("gen-1", 1)));
        let mut cache = None;
        let first = read_artifact_cached(fixture.path(), &mut cache).expect("first read");

        fixture.write("{ this is not a transaction");
        assert!(read_artifact_cached(fixture.path(), &mut cache).is_none());

        let (_, _, cached) = cache.as_ref().expect("the previous parse must stay cached");
        assert!(
            Arc::ptr_eq(cached, &first),
            "an unparseable publish must not evict the last good parse"
        );
    }

    /// REV-T2(c): a missing artifact is `None` (boot ordering, a producer that
    /// has not published yet) — never a panic and never a cached world.
    #[test]
    fn a_missing_artifact_returns_none() {
        let path = unique_artifact_path();
        let mut cache = None;
        assert!(read_artifact_cached(&path, &mut cache).is_none());
        assert!(cache.is_none());
    }
}

#[cfg(test)]
mod r3_tests {
    use super::*;
    use lqos_dataplane_types::{DataplaneLeafOp, DataplaneMappingOp};

    /// Serves a fixed StateReply (once per request, for up to two
    /// requests) over a real analytics socket, for the adoption tests.
    pub(super) fn state_socket(
        dir: &std::path::Path,
        reply: analytics_ipc::StateReply,
    ) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
        let socket = dir.join("state.sock");
        let (snapshot_requester, _snapshot_rx) =
            analytics_ipc::snapshot_channel(std::time::Duration::from_secs(1));
        let (health_requester, _health_rx) =
            analytics_ipc::health_channel(std::time::Duration::from_secs(1));
        let (state_requester, state_rx) =
            analytics_ipc::state_channel(std::time::Duration::from_secs(1));
        let service = analytics_ipc::SnapshotService::bind(
            &socket,
            snapshot_requester,
            health_requester,
            state_requester,
        )
        .expect("bind");
        std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o666))
            .ok();
        // serve() loops forever; the test server thread is detached (the
        // process exits after the test).
        std::thread::spawn(move || {
            let _ = service.serve();
        });
        // Feed the collector side: one reply per request, twice.
        let feeder = std::thread::spawn(move || {
            if let Ok(request) = state_rx.recv() {
                let _ = request.reply.try_send(reply);
            }
        });
        (socket, feeder)
    }

    pub(super) fn report_tx_bytes(tx: &DataplaneTransaction) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::into_writer(tx, &mut bytes).unwrap();
        bytes
    }

    pub(super) fn slot_order_bytes(circuits: &[&str]) -> Vec<u8> {
        let order: Vec<String> = circuits.iter().map(|c| (*c).to_string()).collect();
        let mut bytes = Vec::new();
        ciborium::into_writer(&order, &mut bytes).unwrap();
        bytes
    }

    /// Serves a SEQUENCE of StateReplies — one per request — over a real
    /// analytics socket (the A3 cadence needs more than one read).
    pub(super) fn state_socket_seq(
        dir: &std::path::Path,
        replies: Vec<analytics_ipc::StateReply>,
    ) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
        let socket = dir.join("state.sock");
        let (snapshot_requester, _snapshot_rx) =
            analytics_ipc::snapshot_channel(std::time::Duration::from_secs(1));
        let (health_requester, _health_rx) =
            analytics_ipc::health_channel(std::time::Duration::from_secs(1));
        let (state_requester, state_rx) =
            analytics_ipc::state_channel(std::time::Duration::from_secs(1));
        let service = analytics_ipc::SnapshotService::bind(
            &socket,
            snapshot_requester,
            health_requester,
            state_requester,
        )
        .expect("bind");
        std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o666))
            .ok();
        std::thread::spawn(move || {
            let _ = service.serve();
        });
        let feeder = std::thread::spawn(move || {
            for reply in replies {
                match state_rx.recv() {
                    Ok(request) => {
                        let _ = request.reply.try_send(reply);
                    }
                    Err(_) => break,
                }
            }
        });
        (socket, feeder)
    }

    /// A bare broker state with the A3 owner + the given socket (the cadence
    /// tests do not need an artifact/segment).
    fn bare_state(socket: Option<std::path::PathBuf>) -> BrokerState {
        BrokerState {
            segment: None,
            applied: applied::AppliedState::default(),
            pending: None,
            terminal_fence: None,
            last_desired_generation: None,
        last_desired_world_key: None,
        placement_stale_since: None,
        placement_stale_reported: false,
        placement_stale_episodes: 0,
        placement_stale_polls: 0,
        duplicate_mapping_alerts: BTreeSet::new(),
            held_ops: BTreeSet::new(),
            held_structural_key: None,
            held_retry_at: None,
            held_retries: 0,
            last_removal: None,
            deferred_sites: BTreeMap::new(),
            deferred_retires: BTreeMap::new(),
                slot_order: None,
            socket_path: socket,
            artifact_cache: None,
            bad_layout_reported: false,
            attach_polls: 0,
            liveness_polls: 0,
            seam_replaced: None,
            rejects_consecutive: 0,
            backoff_until: None,
            report_reread_at: None,
            report_reread_due: false,
            maintenance: lqos_config::MaintenanceWindowConfig::default(),
            maintenance_tz: None,
            maintenance_override_ops: None,
            deferred_maintenance: None,
            maintenance_force_origin_unix: None,
            apply_now: false,
            break_glass_until_unix: None,
            maintenance_control_path: None,
            blocked_prefixes: Vec::new(),
            block_list_source: BlockListSource::Fixed(Vec::new()),
            block_list_load_failed: false,
        }
    }

    #[test]
    fn maintenance_hold_respects_max_pause_ms() {
        use lqos_dataplane_types::{ApplyMode, DataplaneLeafAqm, DataplaneRatePair};

        let mut state = bare_state(None);
        let now = maintenance::now_local_minutes(None);
        let start = (now + 5) % 1440;
        let end = (now + 10) % 1440;
        state.maintenance.start_local = format!("{:02}:{:02}", start / 60, start % 60);
        state.maintenance.end_local = format!("{:02}:{:02}", end / 60, end % 60);

        let mut delta = DataplaneTransaction {
            generation: String::new(),
            inner_ops: Vec::new(),
            leaf_ops: Vec::new(),
            mapping_ops: Vec::new(),
            lpm_delta: Vec::new(),
            steering_vlans: Vec::new(),
            schema_version: None,
            apply_mode: ApplyMode::Incremental,
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        };
        for i in 0..500 {
            delta.leaf_ops.push(DataplaneLeafOp::Upsert {
                circuit_id: format!("c-{i}"),
                parent_node_id: "root".to_string(),
                download: DataplaneRatePair {
                    commit_kbps: 1,
                    ceil_kbps: 100,
                },
                upload: DataplaneRatePair {
                    commit_kbps: 1,
                    ceil_kbps: 100,
                },
                aqm: DataplaneLeafAqm::Cake {
                    diffserv4: true,
                    rtt_ms: None,
                },
                admin_up: true,
            });
        }

        state.maintenance.max_pause_ms = 25;
        assert!(maintenance_should_hold(&mut state, &delta, 500, "k"));
        assert_eq!(
            state.deferred_maintenance.as_ref().map(|held| held.class),
            Some(maintenance::PauseClass::FullWorld)
        );

        state.deferred_maintenance = None;
        state.maintenance.max_pause_ms = 180_000;
        assert!(!maintenance_should_hold(&mut state, &delta, 500, "k"));
    }

    /// `lqos-74t.101`: a matching late-applied report after ACK_SILENCE adopts
    /// the desired world without a terminal fence, reject, or divergence.
    #[test]
    fn ack_silence_late_report_adopts_without_divergence() {
        let dir = std::env::temp_dir().join(format!(
            "lqosd-ack-late-adopt-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let world = base_tx();
        let key = translate::content_key(&world);
        let report = analytics_ipc::StateReport {
            generation: world.generation.clone(),
            report_schema: 1,
            transaction: report_tx_bytes(&world),
            slot_order: Vec::new(),
            content_key: key.clone(),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket(&dir, analytics_ipc::StateReply::Report(report));
        let mut state = bare_state(Some(socket));
        // An interim ack-fold of a DIFFERENT world would normally diverge; the
        // late-adopt path must not surface that false divergence.
        let mut interim = world.clone();
        interim.leaf_ops.truncate(1);
        interim.mapping_ops.truncate(1);
        state.applied.fold_ack_with_desired(interim, None, Vec::new());
        state.last_desired_generation = Some(world.generation.clone());
        state.last_desired_world_key = Some(key.clone());

        assert!(
            adopt_late_from_report(&mut state, None, &world.generation, Some(&key)),
            "matching key+generation must be adopted"
        );
        assert_eq!(state.applied.key(), Some(key.as_str()));
        assert!(
            !state.applied.diverged(),
            "a late apply is not an applied divergence"
        );
        assert!(
            state.terminal_fence.is_none(),
            "a late apply must not leave a terminal fence"
        );
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lqos-101` gate-B/F1a equality: the report's `content_key` is the
    /// DESIRED world key carried VERBATIM by the bridge (the folded transaction
    /// it reports can have a DIFFERENT own key). The late adopt must accept it
    /// — this is the exact live mismatch the folded-key report hit.
    #[test]
    fn ack_silence_late_adopt_accepts_the_verbatim_desired_key_over_a_folded_tx() {
        let dir = std::env::temp_dir().join(format!(
            "lqosd-ack-late-desired-key-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let folded = base_tx();
        let mut desired = folded.clone();
        desired.leaf_ops.truncate(1);
        desired.mapping_ops.truncate(1);
        let desired_key = translate::content_key(&desired);
        let folded_key = translate::content_key(&folded);
        assert_ne!(desired_key, folded_key, "the fixture must fork the keys");
        let report = analytics_ipc::StateReport {
            generation: desired.generation.clone(),
            report_schema: 1,
            // The APPLIED/FOLDED world (its own key is `folded_key`)...
            transaction: report_tx_bytes(&folded),
            slot_order: Vec::new(),
            // ...the applied/cache identity stays folded...
            content_key: folded_key.clone(),
            // ...while the desired identity is the frame key, verbatim.
            desired_world_content_key: desired_key.clone(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket(&dir, analytics_ipc::StateReply::Report(report));
        let mut state = bare_state(Some(socket));
        state.last_desired_generation = Some(desired.generation.clone());
        state.last_desired_world_key = Some(desired_key.clone());

        assert!(
            adopt_late_from_report(
                &mut state,
                None,
                &desired.generation,
                Some(&desired_key),
            ),
            "the verbatim desired key is the identity the late guard must accept"
        );
        assert_eq!(state.applied.key(), Some(folded_key.as_str()));
        assert_eq!(state.applied.desired_key(), Some(desired_key.as_str()));
        assert!(
            !state.applied.diverged(),
            "a late apply is never an applied divergence"
        );
        assert!(state.terminal_fence.is_none());
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lqos-101` negative: an OLD/partial report whose `content_key` is the
    /// folded key (the pre-fix shape) must still be rejected when the broker's
    /// desired key differs. The key check is NOT dropped.
    #[test]
    fn ack_silence_late_adopt_rejects_the_folded_key_when_the_desired_key_differs() {
        let dir = std::env::temp_dir().join(format!(
            "lqosd-ack-late-folded-key-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let folded = base_tx();
        let mut desired = folded.clone();
        desired.leaf_ops.truncate(1);
        desired.mapping_ops.truncate(1);
        let desired_key = translate::content_key(&desired);
        let folded_key = translate::content_key(&folded);
        assert_ne!(desired_key, folded_key, "the fixture must fork the keys");
        let report = analytics_ipc::StateReport {
            generation: desired.generation.clone(),
            report_schema: 1,
            transaction: report_tx_bytes(&folded),
            slot_order: Vec::new(),
            content_key: folded_key,
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket(&dir, analytics_ipc::StateReply::Report(report));
        let mut state = bare_state(Some(socket));
        state.last_desired_generation = Some(desired.generation.clone());
        state.last_desired_world_key = Some(desired_key.clone());

        assert!(
            !adopt_late_from_report(
                &mut state,
                None,
                &desired.generation,
                Some(&desired_key),
            ),
            "the folded/old report key must not satisfy the desired-key guard"
        );
        assert!(!state.applied.has_base(), "the old applied belief is kept");
        assert!(state.terminal_fence.is_none());
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lqos-74t.101` pin: the PRODUCTION late-adopt path rejects a report
    /// that matches only one of content key / generation.
    #[test]
    fn ack_silence_late_adopt_rejects_wrong_key_or_generation() {
        let dir = std::env::temp_dir().join(format!(
            "lqosd-ack-late-mismatch-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let world = base_tx();
        let key = translate::content_key(&world);
        let mut wrong_generation = world.clone();
        wrong_generation.generation = "wrong-generation".to_string();
        let mut wrong_world = world.clone();
        wrong_world.leaf_ops.truncate(1);
        wrong_world.mapping_ops.truncate(1);
        let wrong_key = translate::content_key(&wrong_world);
        let key_match_bad_gen = analytics_ipc::StateReport {
            generation: wrong_generation.generation.clone(),
            report_schema: 1,
            transaction: report_tx_bytes(&wrong_generation),
            slot_order: Vec::new(),
            content_key: key.clone(),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let gen_match_bad_key = analytics_ipc::StateReport {
            generation: world.generation.clone(),
            report_schema: 1,
            transaction: report_tx_bytes(&wrong_world),
            slot_order: Vec::new(),
            content_key: wrong_key,
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket_seq(
            &dir,
            vec![
                analytics_ipc::StateReply::Report(key_match_bad_gen),
                analytics_ipc::StateReply::Report(gen_match_bad_key),
            ],
        );
        let mut state = bare_state(Some(socket));
        state.last_desired_generation = Some(world.generation.clone());
        state.last_desired_world_key = Some(key.clone());

        assert!(
            !adopt_late_from_report(&mut state, None, &world.generation, None),
            "a pending attempt without a captured desired key must fail closed"
        );
        assert!(
            !adopt_late_from_report(
                &mut state,
                None,
                &world.generation,
                Some(&key),
            ),
            "matching content key but wrong generation must not late-adopt"
        );
        assert!(
            !adopt_late_from_report(
                &mut state,
                None,
                &world.generation,
                Some(&key),
            ),
            "matching generation but wrong content key must not late-adopt"
        );
        assert!(!state.applied.has_base(), "the old applied belief is kept");
        assert!(state.terminal_fence.is_none());
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lqos-74t.101` pin: the broker ACK window is 4 x 30 s and strictly
    /// covers the bridge's derived 20 s fail-closed bound.
    #[test]
    fn broker_ack_window_covers_bridge_bound_without_terminal() {
        assert_eq!(ACK_SILENCE_MAX_TIMEOUTS, 4);
        assert!(
            ACK_TIMEOUT.as_millis() * u128::from(ACK_SILENCE_MAX_TIMEOUTS) > 20_000,
            "the broker ACK window must outlive the bridge 20 s convergence bound"
        );
    }

    fn base_tx() -> DataplaneTransaction {
        serde_json::from_str(
            r#"{
                "generation": "gen-adopt",
                "inner_ops": [
                    {"op": "upsert", "node_id": "s1", "parent_node_id": "root",
                     "download": {"commit_kbps": 100000, "ceil_kbps": 200000},
                     "upload": {"commit_kbps": 50000, "ceil_kbps": 100000}}
                ],
                "leaf_ops": [
                    {"op": "upsert", "circuit_id": "c1", "parent_node_id": "s1",
                     "download": {"commit_kbps": 10000, "ceil_kbps": 20000},
                     "upload": {"commit_kbps": 5000, "ceil_kbps": 10000},
                     "aqm": {"kind": "none"}, "admin_up": true},
                    {"op": "upsert", "circuit_id": "c2", "parent_node_id": "s1",
                     "download": {"commit_kbps": 10000, "ceil_kbps": 20000},
                     "upload": {"commit_kbps": 5000, "ceil_kbps": 10000},
                     "aqm": {"kind": "none"}, "admin_up": true}
                ],
                "mapping_ops": [
                    {"op": "map", "prefix_len": 32, "ip": "192.0.2.1", "circuit_id": "c1", "device_id": "d1"},
                    {"op": "map", "prefix_len": 32, "ip": "192.0.2.2", "circuit_id": "c2", "device_id": "d2"}
                ],
                "schema_version": 2
            }"#,
        )
        .unwrap()
    }


    /// THE gate: attach adopts the bridge-reported applied state, so a
    /// circuit removed from the config WHILE THE BROKER WAS DOWN diffs
    /// to Remove + Del naming the departed prefix (today it silently
    /// lingers forever — the G2 blindness, both axes).
    #[test]
    fn adoption_makes_removed_while_down_diff_to_remove_with_dels() {
        let dir = std::env::temp_dir().join(format!("r3-adopt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = base_tx();
        let report = analytics_ipc::StateReport {
            generation: "gen-adopt".to_string(),
            report_schema: 1,
            transaction: report_tx_bytes(&base),
            slot_order: Vec::new(),
            content_key: crate::bridge_broker::translate::content_key(&base),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket(&dir, analytics_ipc::StateReply::Report(report));
        let adopted = match adopt_bridge_baseline(&socket) {
            AdoptedBaseline::Report { tx, .. } => tx,
            AdoptedBaseline::Unavailable(reason) => panic!("must adopt: {reason}"),
        };
        // The desired world AFTER the operator removed c2 while down.
        let mut desired = base_tx();
        desired.generation = "gen-desired".to_string();
        desired.leaf_ops.retain(|op| match op {
            DataplaneLeafOp::Upsert { circuit_id, .. } => circuit_id != "c2",
            _ => true,
        });
        desired
            .mapping_ops
            .retain(|op| match op {
                DataplaneMappingOp::Map { circuit_id, .. } => circuit_id != "c2",
                _ => true,
            });
        let outcome = translate::semantic_diff(&desired, Some(&adopted), None, &[], false);
        assert_eq!(outcome.deltas().len(), 1, "one drain tx");
        let has_remove = outcome.deltas()[0]
            .leaf_ops
            .iter()
            .any(|op| matches!(op, DataplaneLeafOp::Remove { circuit_id } if circuit_id == "c2"));
        let has_del = outcome.deltas()[0]
            .mapping_ops
            .iter()
            .any(|op| matches!(op, DataplaneMappingOp::Del { ip, .. } if ip.to_string() == "192.0.2.2"));
        assert!(has_remove, "the departed circuit diff removes: {:?}", outcome.deltas()[0].leaf_ops);
        assert!(has_del, "the departed PREFIX diff deletes (F2: removes need the baseline's mappings)");
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `lqos-74t.102`: while the non-suffix gate is armed, a report that is NOT
    /// the full desired R3 world must not advance the applied state or clear the
    #[test]
    fn adoption_degrades_on_typed_unavailable() {
        let dir = std::env::temp_dir().join(format!("r3-unavail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (socket, feeder) = state_socket(
            &dir,
            analytics_ipc::StateReply::Unavailable(
                analytics_ipc::StateUnavailableReason::NoReportYet,
            ),
        );
        match adopt_bridge_baseline(&socket) {
            AdoptedBaseline::Report { .. } => panic!("unavailable must not adopt"),
            AdoptedBaseline::Unavailable(reason) => {
                assert!(reason.contains("NoReportYet"), "{reason}");
            }
        }
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A3 criterion 2 (`docs/broker_applied_single_source_card.md` §2): the
    /// cadence MUST RE-READ THE REPORT. A failed adopt (typed `Unavailable` —
    /// the REAL seam, no test bypass) leaves NO base (A1: HOLD + surface; never
    /// fabricate a full-world); the cadence then re-reads and the base RETURNS —
    /// recovery is AUTOMATIC. (A re-run of `semantic_diff` with `base==None`
    /// would instead be a PERMANENT hold; this asserts the report re-read.)
    #[test]
    fn cadence_rereads_the_report_and_recovers_from_a_hold() {
        let dir = std::env::temp_dir().join(format!("a3-reread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let recovered = base_tx();
        let report = analytics_ipc::StateReport {
            generation: "gen-recovered".to_string(),
            report_schema: 1,
            transaction: report_tx_bytes(&recovered),
            slot_order: Vec::new(),
            content_key: crate::bridge_broker::translate::content_key(&recovered),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket_seq(
            &dir,
            vec![
                analytics_ipc::StateReply::Unavailable(
                    analytics_ipc::StateUnavailableReason::NoReportYet,
                ),
                analytics_ipc::StateReply::Report(report),
            ],
        );
        let mut state = bare_state(Some(socket));
        // First read: the real seam says unavailable — A1 HOLD, no fabrication.
        assert!(
            !reconcile_from_report(&mut state, false),
            "an unavailable report must not adopt"
        );
        assert!(
            !state.applied.has_base(),
            "no base after a failed adopt (A1 HOLD; never fabricate)"
        );
        // The cadence re-read (not a semantic_diff with base==None): the report
        // returned, so the base is adopted — automatic recovery.
        maybe_reread_report(&mut state, None);
        assert!(
            state.applied.has_base(),
            "the cadence re-read must adopt the returned report"
        );
        assert_eq!(
            state.applied.provenance().map(|p| p.as_str()),
            Some("BASE_ADOPT")
        );
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A3 criterion 1/3 (end-to-end through the real socket): a report that
    /// DISAGREES with the interim ack-fold WINS and the divergence is SURFACED.
    #[test]
    fn reconcile_surfaces_a_report_that_disagrees_with_the_folded_ack() {
        let dir = std::env::temp_dir().join(format!("a3-diverge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = bare_state(None);
        // The interim ack-fold claims the two-circuit world (c1, c2).
        state.applied.fold_ack_with_desired(base_tx(), None, Vec::new());
        // The report disagrees: a one-circuit world.
        let mut report_world = base_tx();
        report_world.leaf_ops.truncate(1);
        let report = analytics_ipc::StateReport {
            generation: "gen-report".to_string(),
            report_schema: 1,
            transaction: report_tx_bytes(&report_world),
            slot_order: Vec::new(),
            content_key: crate::bridge_broker::translate::content_key(&report_world),
            desired_world_content_key: String::new(),
            applied_circuit_capacity: None,
            owners: Vec::new(),
            slot_numbers: Vec::new(),
            workers: None,
        };
        let (socket, feeder) = state_socket(&dir, analytics_ipc::StateReply::Report(report));
        state.socket_path = Some(socket);
        assert!(
            reconcile_from_report(&mut state, false),
            "the diverging report must adopt (the report is authoritative)"
        );
        assert!(
            state.applied.diverged(),
            "the report-vs-fold divergence must be surfaced (report wins)"
        );
        assert_eq!(
            state.applied.provenance().map(|p| p.as_str()),
            Some("BASE_ADOPT")
        );
        feeder.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F8 rider: the steady key is FLOOR-CONSISTENT — a suspended (0/0)
    /// circuit in config no longer forces an empty re-diff every poll.
    #[test]
    fn steady_key_is_floor_consistent() {
        let mut desired = base_tx();
        if let DataplaneLeafOp::Upsert {
            download, upload, ..
        } = &mut desired.leaf_ops[0]
        {
            download.commit_kbps = 0;
            download.ceil_kbps = 0;
            upload.commit_kbps = 0;
            upload.ceil_kbps = 0;
        }
        // The PUBLISHED baseline holds the FLOORED content (what the
        // bridge applied).
        let floored = translate::apply_suspend_floor(&desired);
        let baseline_key = translate::content_key(&floored);
        // The broker's poll keys the floored desired now — the keys MATCH.
        assert_eq!(
            translate::content_key(&translate::apply_suspend_floor(&desired)),
            baseline_key,
            "an already-applied suspended config must key steady"
        );
    }

    /// §`lqos-74t.30` (encode-once): the world-compile source now emits the
    /// FLOORED (1024) pair for a suspended circuit, so `apply_suspend_floor` is an
    /// IDEMPOTENT NO-OP — `content_key(artifact) ==
    /// content_key(apply_suspend_floor(artifact))`. This is the property that
    /// removes the RAW-vs-FLOORED fork: the report (bridge LKG), the R3 install,
    /// the advertised seam key, and the broker fold all key the SAME world.
    #[test]
    fn floored_artifact_keys_identically_to_its_suspend_floor() {
        let mut desired = base_tx();
        if let DataplaneLeafOp::Upsert {
            download, upload, ..
        } = &mut desired.leaf_ops[0]
        {
            // The FLOORED pair the compiler now emits (not 0/0).
            download.commit_kbps = 1024;
            download.ceil_kbps = 1024;
            upload.commit_kbps = 1024;
            upload.ceil_kbps = 1024;
        }
        assert_eq!(
            translate::content_key(&desired),
            translate::content_key(&translate::apply_suspend_floor(&desired)),
            "an already-floored artifact must key idempotently (no RAW/FLOORED fork)"
        );
    }

    /// `lqos-101` STALE-GENERATION pin: the ack-fold uses the key STORED on the
    /// Pending at encode, never the CURRENT `last_desired_world_key`. A config
    /// churn that advances the artifact mid-flight must not relabel the world
    /// this ack actually applied.
    #[test]
    fn stale_generation_fold_uses_the_pending_key_not_the_newer_desired() {
        let b = base_tx();
        let mut c = b.clone();
        c.leaf_ops.truncate(1);
        c.mapping_ops.truncate(1);
        let b_key = translate::content_key(&b);
        let c_key = translate::content_key(&c);
        assert_ne!(b_key, c_key, "the fixture must fork the desired keys");

        let mut state = bare_state(None);
        // The artifact advanced to C while B's ack was still in flight.
        state.last_desired_generation = Some("gen-c".to_string());
        state.last_desired_world_key = Some(c_key.clone());
        // The pending captured B at encode; the ack path passes THAT key.
        state
            .applied
            .fold_ack_with_desired(b.clone(), Some(b_key.clone()), Vec::new());

        assert_eq!(state.applied.desired_key(), Some(b_key.as_str()));
        assert_ne!(
            state.applied.desired_key(),
            Some(c_key.as_str()),
            "the newer desired key must NOT relabel the in-flight B ack"
        );
        assert_eq!(
            state.applied.key(),
            Some(translate::content_key(&b).as_str()),
            "the applied/cache key stays folded"
        );
    }
}

#[cfg(test)]
mod r3c_matrix_tests {
    use super::*;

    fn fold_tx(order: &[&str]) -> DataplaneTransaction {
        DataplaneTransaction {
            generation: "gen-matrix".to_string(),
            inner_ops: vec![],
            leaf_ops: order
                .iter()
                .map(|name| DataplaneLeafOp::Upsert {
                    circuit_id: (*name).to_string(),
                    parent_node_id: "s1".to_string(),
                    download: lqos_dataplane_types::DataplaneRatePair {
                        commit_kbps: 10_000,
                        ceil_kbps: 20_000,
                    },
                    upload: lqos_dataplane_types::DataplaneRatePair {
                        commit_kbps: 5_000,
                        ceil_kbps: 10_000,
                    },
                    aqm: lqos_dataplane_types::DataplaneLeafAqm::None,
                    admin_up: true,
                })
                .collect(),
            mapping_ops: vec![],
            schema_version: Some(2),
        
            steering_vlans: Vec::new(), lpm_delta: Vec::new(), apply_mode: Default::default(), circuit_capacity: None, blocked_prefixes: Vec::new(), }
    }

    /// §2.4 matrix — pure reorder (same set): PROCEED with the paradox
    /// flag — the L1 belief-breaker instrumented, not fatal.
    #[test]
    fn matrix_pure_reorder_proceeds_flagged() {
        let tx = fold_tx(&["c1", "c2", "c3"]);
        let order = Some(vec!["c3".to_string(), "c1".to_string(), "c2".to_string()]);
        assert_eq!(
            classify_slot_order(&tx, &order),
            SlotOrderClass::Proceed { paradox: true }
        );
    }

    /// §2.4 matrix — identity order: proceed, no paradox.
    #[test]
    fn matrix_identity_order_proceeds_clean() {
        let tx = fold_tx(&["c1", "c2"]);
        let order = Some(vec!["c1".to_string(), "c2".to_string()]);
        assert_eq!(
            classify_slot_order(&tx, &order),
            SlotOrderClass::Proceed { paradox: false }
        );
    }

    /// §2.4 matrix — a STRAY (the table names a circuit the fold never
    /// saw — e.g. an install-completed/fence-lost crash window): ABORT
    /// to restart-class; the walk has no drawable arm.
    #[test]
    fn matrix_stray_aborts_to_restart_class() {
        let tx = fold_tx(&["c1", "c2"]);
        let order = Some(vec![
            "c1".to_string(),
            "c2".to_string(),
            "cX".to_string(),
        ]);
        assert_eq!(
            classify_slot_order(&tx, &order),
            SlotOrderClass::Stray(vec!["cX".to_string()])
        );
    }

    /// §2.4 matrix — the ABSENT table (old bridge): the fold-order
    /// fallback degrade.
    #[test]
    fn matrix_absent_table_falls_back() {
        let tx = fold_tx(&["c1", "c2"]);
        assert_eq!(classify_slot_order(&tx, &None), SlotOrderClass::Absent);
    }
}

#[cfg(test)]
mod ghost_segment_tests {
    use super::seam::{AckFrame, create_full_test_segment, create_test_segment, unlink_test_segment};
    use super::*;
    use lqos_dataplane_types::DataplaneLeafOp;

    /// A1: a step with NO base HOLDS, so the publish-path tests seed the empty
    /// applied world (site-1, no circuits). The idle arm checks
    /// `SEGMENT_NAME`, so `seam_segment_lock` serializes the segment owners.
    fn test_state(segment: Option<SeamSegment>) -> BrokerState {
        super::test_fixtures::broker_state(segment, fence_tx(&[]))
    }

    fn ghost_lock() -> std::sync::MutexGuard<'static, ()> {
        super::test_fixtures::seam_segment_lock()
    }

    fn absent_artifact() -> PathBuf {
        std::env::temp_dir().join(format!("lqosd-ghost-absent-{}.json", std::process::id()))
    }

    /// Issue #339 U3 (review REV-T6): the segment (`/dev/shm/SEGMENT_NAME`) and
    /// the fence artifact are cleaned on EVERY exit, including a panicking
    /// assertion — `ghost_lock` serializes the segment owners but cannot remove
    /// what a panicking test leaves behind, and the next run would inherit a
    /// live segment.
    struct SegmentCleanup(PathBuf);

    impl Drop for SegmentCleanup {
        fn drop(&mut self) {
            unlink_test_segment(SEGMENT_NAME);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// C3(b): consecutive terminal rejects arm a growing (capped) backoff; an
    /// APPLIED ack resets it.
    #[test]
    fn consecutive_rejects_arm_a_bounded_backoff_and_applied_clears_it() {
        let mut state = test_state(None);
        for _ in 0..(REJECT_BACKOFF_THRESHOLD - 1) {
            state.record_reject();
        }
        assert!(
            state.backoff_until.is_none(),
            "below the threshold no backoff is armed"
        );
        state.record_reject();
        let first = state.backoff_until.expect("the threshold arms a backoff");
        state.record_reject();
        let second = state.backoff_until.expect("still armed");
        assert!(
            second > first,
            "the backoff grows with each consecutive reject"
        );

        state.record_applied_reset();
        assert!(state.backoff_until.is_none());
        assert_eq!(state.rejects_consecutive, 0);
    }

    fn fence_tx(circuits: &[&str]) -> DataplaneTransaction {
        use lqos_dataplane_types::{DataplaneInnerOp, DataplaneLeafAqm, DataplaneRatePair};
        let pair = DataplaneRatePair {
            commit_kbps: 1_000,
            ceil_kbps: 2_000,
        };
        DataplaneTransaction {
            generation: "gen-fence-test".to_string(),
            inner_ops: vec![DataplaneInnerOp::Upsert {
                node_id: "site-1".to_string(),
                parent_node_id: "root".to_string(),
                download: pair,
                upload: pair,
            }],
            leaf_ops: circuits
                .iter()
                .map(|c| DataplaneLeafOp::Upsert {
                    circuit_id: (*c).to_string(),
                    parent_node_id: "site-1".to_string(),
                    download: pair,
                    upload: pair,
                    aqm: DataplaneLeafAqm::None,
                    admin_up: true,
                })
                .collect(),
            mapping_ops: vec![],
            schema_version: Some(2),
            steering_vlans: Vec::new(),
            lpm_delta: Vec::new(),
            apply_mode: Default::default(),
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        }
    }

    fn write_fence_artifact(path: &PathBuf, tx: &DataplaneTransaction) {
        std::fs::write(path, serde_json::to_string(tx).expect("serialize"))
            .expect("write fence artifact");
    }

    /// Issue #339 U1 + U3 (A2): the PRODUCER seam end-to-end — the broker's
    /// resolved block list rides `step`'s real diff into the emitted
    /// transaction, normalized and in operator order, and the list is resolved
    /// at the EMIT boundary: changing the source between two steps changes what
    /// the next step emits. Without this pin, a regression that re-captures the
    /// list at start, empties the resolution, or drops the `step` argument
    /// leaves every other suite green while the shipped list never reaches the
    /// wire.
    #[test]
    fn step_emits_the_configured_block_list_normalized_and_in_order() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!(
            "lqosd-block-list-{}.json",
            std::process::id()
        ));
        create_test_segment(SEGMENT_NAME, [13u8; 16]);
        let _cleanup = SegmentCleanup(path.clone());
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        // One IPv4 and one IPv6 prefix, in this order.
        state.block_list_source = BlockListSource::Fixed(vec![
            lqos_config::BlockedPrefix {
                address: "203.0.113.0".parse().expect("v4 network address"),
                prefix_len: 24,
            },
            lqos_config::BlockedPrefix {
                address: "2001:db8::".parse().expect("v6 network address"),
                prefix_len: 32,
            },
        ]);
        let desired = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &desired);
        step(&path, &mut state);
        let pending = state
            .pending
            .take()
            .expect("the structured delta must emit");
        assert_eq!(
            pending.current_tx.blocked_prefixes,
            vec![
                (
                    96 + 24,
                    [
                        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                        203, 0, 113, 0
                    ]
                ),
                (
                    32,
                    [
                        0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
                    ]
                ),
            ],
            "the emitted transaction carries the captured list, normalized, in operator order"
        );
        // (`_cleanup` unlinks the segment and the artifact on every exit path.)
    }

    /// Issue #339 U3 (review REV-T4): the Config → `BrokerState` capture, driven
    /// from a `Config` fixture through `blocked_prefixes_parsed()` rather than by
    /// writing `state.blocked_prefixes` directly, plus the load-failure rule: a
    /// config that cannot be read keeps the last known list — never an empty one
    /// (an empty list would CLEAR the operator's block table).
    ///
    /// NOT pinned here: `lqos_config::load_config()` itself (process-global
    /// config); its one-line use is the `Live` arm of `refresh_block_list`.
    #[test]
    fn the_configured_list_reaches_the_state_and_a_load_failure_keeps_the_last_one() {
        let mut state = test_state(None);
        let config = lqos_config::Config {
            blocked_prefixes: vec![
                "203.0.113.0/24".to_string(),
                "2001:db8::/32".to_string(),
            ],
            ..Default::default()
        };
        let configured = config.blocked_prefixes_parsed();
        assert_eq!(configured.len(), 2, "the fixture list parses");

        apply_block_list(&mut state, Ok(configured.clone()));
        assert_eq!(
            state.blocked_prefixes, configured,
            "the configured list reaches the state the diff reads"
        );
        assert!(!state.block_list_load_failed);

        // A read failure keeps the list AND arms the once-only report.
        apply_block_list(&mut state, Err("config unreadable".to_string()));
        assert_eq!(
            state.blocked_prefixes, configured,
            "a load failure is never an empty list"
        );
        assert!(state.block_list_load_failed);

        // A later success clears the report latch.
        apply_block_list(&mut state, Ok(configured.clone()));
        assert!(!state.block_list_load_failed);
        assert_eq!(state.blocked_prefixes, configured);
    }

    /// Issue #339 repair 5 (review REV-T3): the PRODUCTION arm of the block-list
    /// source — `BlockListSource::Live` → `lqos_config::load_config()` — driven
    /// through ONE real `step`.
    ///
    /// Every other broker test resolves the list from `BlockListSource::Fixed`,
    /// so hollowing the `Live` arm (the line that makes "apply without a
    /// restart" true) left every suite green and shipped an EMPTY list. This
    /// installs the shipped example config with two prefixes through the
    /// process-global config (the same hermetic harness the U5 save round trip
    /// uses: `runtime_config_test_lock` + `LQOS_CONFIG`), steps once, and reads
    /// the EMITTED transaction.
    #[test]
    fn step_resolves_the_live_block_list_from_the_process_config() {
        let _ghost = ghost_lock();
        let _config_guard = crate::test_support::runtime_config_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Hermetic runtime dir + the shipped example config, with the operator
        // list added at the top level (the same key `apply` writes).
        let runtime_dir = std::env::temp_dir().join(format!(
            "lqosd-block-list-live-src-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&runtime_dir);
        std::fs::create_dir_all(runtime_dir.join("state")).expect("create the state directory");
        let raw = include_str!("../../../lqos_config/src/etc/v15/example.toml")
            .replace("/opt/libreqos/src", &runtime_dir.display().to_string())
            .replace(
                "/opt/libreqos/state",
                &runtime_dir.join("state").display().to_string(),
            )
            .replace("node_id = \"0000-0000-0000\"", "node_id = \"block-list-live\"");
        let config_path = runtime_dir.join("lqos.conf");
        // The list rides the TOP of the file: after the first `[table]` header a
        // bare key would belong to that table, not the document.
        std::fs::write(
            &config_path,
            format!("blocked_prefixes = [\"203.0.113.0/24\", \"2001:db8::/32\"]\n{raw}"),
        )
        .expect("write the config fixture");
        let old_config = std::env::var_os("LQOS_CONFIG");
        let old_directory = std::env::var_os("LQOS_DIRECTORY");
        // SAFETY: the env is process-global; `runtime_config_test_lock`
        // serializes every test that mutates it, and both are restored below.
        unsafe {
            std::env::set_var("LQOS_CONFIG", &config_path);
            std::env::set_var("LQOS_DIRECTORY", &runtime_dir);
        }
        lqos_config::clear_cached_config();
        let _restore = EnvRestore {
            old_config,
            old_directory,
            runtime_dir: runtime_dir.clone(),
        };

        let path = std::env::temp_dir().join(format!(
            "lqosd-block-list-live-src-step-{}.json",
            std::process::id()
        ));
        create_test_segment(SEGMENT_NAME, [19u8; 16]);
        let _cleanup = SegmentCleanup(path.clone());
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        let desired = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &desired);
        // The world is already applied and the broker believes the list is
        // empty: the crate's default. Nothing but the LIST can publish.
        state.applied.fold_ack_with_desired(desired.clone(), None, Vec::new());
        state.block_list_source = BlockListSource::Live;

        step(&path, &mut state);
        assert_eq!(
            state.blocked_prefixes.len(),
            2,
            "the LIVE arm resolved the operator's list out of the process config"
        );
        let pending = state
            .pending
            .take()
            .expect("the LIVE list must publish (it is not the believed one)");
        assert_eq!(
            pending.current_tx.blocked_prefixes,
            vec![
                (
                    96 + 24,
                    [
                        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
                        203, 0, 113, 0
                    ]
                ),
                (
                    32,
                    [
                        0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
                    ]
                ),
            ],
            "the emitted transaction carries the config's prefixes, normalized, in operator order"
        );

        // Second step: the list is now believed applied — no churn. (The ack
        // fold is what a real bridge sends: the FULL world it applied plus the
        // list it installed; drive it directly.)
        let believed = translate::blocked_prefixes_for_wire(&state.blocked_prefixes);
        state
            .applied
            .fold_ack_with_desired(desired.clone(), None, believed);
        step(&path, &mut state);
        assert!(
            state.pending.is_none(),
            "a converged list must not re-emit (the backoff warning's cause)"
        );
        assert_eq!(
            state.rejects_consecutive, 0,
            "no reject streak: the observe bridge APPLIES the list-only frame, so the \
             'control channel is not converging' backoff never arms"
        );
        assert!(state.backoff_until.is_none());
    }

    /// Restores the process-global config env after the `Live`-source test and
    /// drops its hermetic directory. Held by value so every exit path (including
    /// a panicking assertion) unwinds through it.
    struct EnvRestore {
        old_config: Option<std::ffi::OsString>,
        old_directory: Option<std::ffi::OsString>,
        runtime_dir: PathBuf,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.old_config {
                Some(value) => unsafe { std::env::set_var("LQOS_CONFIG", value) },
                None => unsafe { std::env::remove_var("LQOS_CONFIG") },
            }
            match &self.old_directory {
                Some(value) => unsafe { std::env::set_var("LQOS_DIRECTORY", value) },
                None => unsafe { std::env::remove_var("LQOS_DIRECTORY") },
            }
            lqos_config::clear_cached_config();
            let _ = std::fs::remove_dir_all(&self.runtime_dir);
        }
    }

    /// Issue #339 U3 (A1 + A2 + A3) — the LIVE-APPLY contract, one test because
    /// the three legs are one property ("a configured list reaches a converged
    /// bridge"):
    ///
    /// (A1) a LIST-ONLY config edit emits a transaction — the world is already
    ///      applied, so the ONLY change is the list;
    /// (A2) the list is read at the EMIT boundary: the source is re-resolved on
    ///      every step, so changing it changes what the next step emits;
    /// (A3) after a bridge (re)start the belief is UNKNOWN (`AppliedState::reset`
    ///      is what the attach arm does on a boot_id change), and the very next
    ///      report-adopt re-asserts the configured list even though the world is
    ///      unchanged — a restarting bridge must never keep an empty table.
    ///
    /// The negative control is the first step: a converged world with a list the
    /// broker believes is applied emits NOTHING (no churn).
    #[test]
    fn a_list_only_edit_emits_and_a_bridge_restart_re_asserts_the_configured_list() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!(
            "lqosd-block-list-live-{}.json",
            std::process::id()
        ));
        create_test_segment(SEGMENT_NAME, [17u8; 16]);
        let _cleanup = SegmentCleanup(path.clone());
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        let desired = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &desired);
        // The bridge reported exactly this world and the broker has no list
        // configured: everything is converged.
        state.applied.fold_ack_with_desired(desired.clone(), None, Vec::new());
        state.block_list_source = BlockListSource::Fixed(Vec::new());

        step(&path, &mut state);
        assert!(
            state.pending.is_none(),
            "a converged world with a converged (empty) list emits NOTHING"
        );

        // (A2) The operator adds a rule. The list is read at the emit boundary,
        // so THIS step (no artifact change, no world change) publishes it.
        let configured = vec![lqos_config::BlockedPrefix {
            address: "203.0.113.0".parse().expect("v4 network address"),
            prefix_len: 24,
        }];
        state.block_list_source = BlockListSource::Fixed(configured.clone());
        step(&path, &mut state);
        let pending = state
            .pending
            .take()
            .expect("a list-only edit must emit a transaction");
        assert!(
            pending.current_tx.inner_ops.is_empty()
                && pending.current_tx.leaf_ops.is_empty()
                && pending.current_tx.mapping_ops.is_empty(),
            "the emitted delta carries no ops: only the list changed"
        );
        assert_eq!(
            pending.current_tx.blocked_prefixes,
            translate::blocked_prefixes_for_wire(&configured),
            "the emitted transaction carries the configured list"
        );
        // The ack applies it: the broker now BELIEVES the bridge has the list.
        state
            .applied
            .fold_ack_with_desired(
                pending.applied_after_current.clone(),
                pending.desired_key.clone(),
                pending.current_tx.blocked_prefixes.clone(),
            );
        step(&path, &mut state);
        assert!(
            state.pending.is_none(),
            "an applied list is not re-sent (the convergence gate closes)"
        );

        // (A3) The bridge RESTARTS: the seam boot id changes, so the attach arm
        // resets the applied belief, then adopts the fresh boot report. The
        // report cannot carry the block list (the persisted fold excludes
        // operator config), so the list is UNKNOWN and must be re-asserted.
        state.applied.reset();
        let key = translate::content_key(&desired);
        state.applied.adopt(
            applied::AppliedGeneration {
                generation: desired.generation.clone(),
                content_key: key.clone(),
                desired_world_content_key: Some(key),
                slot_order: None,
                owners: None,
                slot_numbers: None,
            },
            desired.clone(),
            Some(&desired),
        );
        step(&path, &mut state);
        let reasserted = state
            .pending
            .take()
            .expect("a restart with an unknown applied list must re-send it");
        assert_eq!(
            reasserted.current_tx.blocked_prefixes,
            translate::blocked_prefixes_for_wire(&configured),
            "the restart re-asserts the operator's list"
        );
        assert!(
            reasserted.current_tx.mapping_ops.is_empty(),
            "and nothing else: the world is already applied"
        );
        // (`_cleanup` unlinks the segment and the artifact on every exit path.)
    }

    /// `lqos-101` AT-PUSH equality: the Pending STORES the desired key at
    /// encode, and it is the SAME value the frames carry (`last_desired_world_key`
    /// is the encode argument). This is the identity the ack-fold later uses.
    #[test]
    fn pending_stores_the_frame_desired_key_at_encode() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!(
            "lqosd-pending-key-{}.json",
            std::process::id()
        ));
        create_test_segment(SEGMENT_NAME, [11u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        let desired = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &desired);
        step(&path, &mut state);
        let pending = state
            .pending
            .take()
            .expect("the structured delta must emit");
        assert_eq!(
            pending.desired_key, state.last_desired_world_key,
            "the Pending stores the SAME key the frames carry"
        );
        assert_eq!(
            pending.desired_key.as_deref(),
            Some(translate::content_key(&desired).as_str()),
            "the stored key is the desired world's, not a folded value"
        );
        let _ = std::fs::remove_file(&path);
        unlink_test_segment(SEGMENT_NAME);
    }



    /// L2 (`docs/control_plane_structural_convergence_card.md` §3): a structural
    /// reject QUARANTINES the offending op instead of freezing the world. With a
    /// held op the broker publishes the APPLIABLE PROJECTION (an unaffected op
    /// still applies); a structural change clears the hold (retry) and re-emits;
    /// a re-attach clears the hold too. (Replaces the old world-freeze test.)
    #[test]
    fn structural_hold_quarantines_the_op_and_never_freezes_the_world() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!("lqosd-hold-{}.json", std::process::id()));
        create_test_segment(SEGMENT_NAME, [7u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));

        let tx1 = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &tx1);

        // L2: with a held op matching the desired structure, publish the
        // PROJECTION — c1 quarantined, c2 still applies (NO world-freeze).
        state.held_ops.insert(translate::HeldOp::Leaf {
            circuit_id: "c1".to_string(),
        });
        state.held_structural_key = Some(translate::structural_identity(&tx1));
        step(&path, &mut state);
        let pending = state
            .pending
            .take()
            .expect("the projection must still publish (no world-freeze)");
        assert!(
            !pending.current_tx.leaf_ops.iter().any(
                |op| matches!(op, DataplaneLeafOp::Upsert { circuit_id, .. } if circuit_id == "c1")
            ),
            "the held op is quarantined (not emitted)"
        );
        assert!(
            pending.current_tx.leaf_ops.iter().any(
                |op| matches!(op, DataplaneLeafOp::Upsert { circuit_id, .. } if circuit_id == "c2")
            ),
            "the unaffected op still applies in the projection"
        );

        // L2-5: a structural change clears the hold and re-emits the full world.
        let tx2 = fence_tx(&["c1", "c2", "c3"]);
        write_fence_artifact(&path, &tx2);
        state.held_ops.insert(translate::HeldOp::Leaf {
            circuit_id: "c1".to_string(),
        });
        state.held_structural_key = Some(translate::structural_identity(&tx1));
        step(&path, &mut state);
        assert!(
            state.held_ops.is_empty(),
            "a structural change clears the hold (retry)"
        );
        assert!(state.pending.is_some(), "and re-emits the full desired");

        // Re-attach clears the hold too.
        state.held_ops.insert(translate::HeldOp::Leaf {
            circuit_id: "c1".to_string(),
        });
        state.held_structural_key = Some(translate::structural_identity(&tx2));
        state.segment = None;
        state.attach_polls = RETRY_ATTACH_EVERY - 1;
        create_test_segment(SEGMENT_NAME, [8u8; 16]);
        step(&path, &mut state);
        assert!(state.held_ops.is_empty(), "a re-attach clears the hold");

        unlink_test_segment(SEGMENT_NAME);
        let _ = std::fs::remove_file(&path);
    }

    /// CARD §2 (`docs/broker_single_structural_op_sequencing_card.md`): the
    /// bounded AUTO-RETRY — a held op past its retry deadline is dropped for ONE
    /// attempt (so a transient cause self-clears without an operator re-attach).
    #[test]
    fn held_op_auto_retries_after_the_backoff_deadline() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!("lqosd-retry-{}.json", std::process::id()));
        create_test_segment(SEGMENT_NAME, [9u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        let tx1 = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &tx1);
        state.held_ops.insert(translate::HeldOp::Leaf {
            circuit_id: "c1".to_string(),
        });
        state.held_structural_key = Some(translate::structural_identity(&tx1));
        // Past the deadline: the retry drops the hold for one attempt.
        state.held_retry_at = Some(std::time::Instant::now() - HELD_RETRY_BACKOFF);
        step(&path, &mut state);
        assert!(
            state.held_ops.is_empty(),
            "the held op is re-attempted past the deadline (no re-attach)"
        );
        assert!(state.pending.is_some(), "the full desired is attempted");

        unlink_test_segment(SEGMENT_NAME);
        let _ = std::fs::remove_file(&path);
    }

    /// URGENT (jackrabbit stall): the auto-retry is CAPPED — a
    /// genuinely-unappliable hold is NOT re-emitted forever.
    #[test]
    fn held_op_stops_retrying_after_the_cap() {
        let _guard = ghost_lock();
        let path = std::env::temp_dir().join(format!("lqosd-retrycap-{}.json", std::process::id()));
        create_test_segment(SEGMENT_NAME, [10u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        let tx1 = fence_tx(&["c1", "c2"]);
        write_fence_artifact(&path, &tx1);
        state.held_ops.insert(translate::HeldOp::Leaf {
            circuit_id: "c1".to_string(),
        });
        state.held_structural_key = Some(translate::structural_identity(&tx1));
        // Past the deadline AND past the retry cap: the hold is KEPT (no re-emit).
        state.held_retries = HELD_RETRY_MAX;
        state.held_retry_at = Some(std::time::Instant::now() - HELD_RETRY_BACKOFF);
        step(&path, &mut state);
        assert!(
            !state.held_ops.is_empty(),
            "past the cap the genuinely-unappliable hold is KEPT, not re-emitted"
        );

        unlink_test_segment(SEGMENT_NAME);
        let _ = std::fs::remove_file(&path);
    }

    /// (1) idle-replacement: an attached, idle broker detects a replaced
    /// segment and drops it to None (the existing attach machinery recovers).
    #[test]
    fn idle_replacement_drops_segment_to_none() {
        let _guard = ghost_lock();
        create_test_segment(SEGMENT_NAME, [1u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        state.liveness_polls = RETRY_ATTACH_EVERY - 1;
        // The bridge restart: unconditional unlink + recreate (new inode).
        create_test_segment(SEGMENT_NAME, [2u8; 16]);
        step(&absent_artifact(), &mut state);
        assert!(
            state.segment.is_none(),
            "a replaced idle seam must drop to None"
        );
        assert_eq!(state.liveness_polls, 0, "the counter resets on the poll");
        unlink_test_segment(SEGMENT_NAME);
    }

    /// (2) no churn: an intact segment is a no-op (retained, counter resets).
    #[test]
    fn idle_intact_segment_is_a_noop() {
        let _guard = ghost_lock();
        create_test_segment(SEGMENT_NAME, [3u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        state.liveness_polls = RETRY_ATTACH_EVERY - 1;
        step(&absent_artifact(), &mut state);
        assert!(state.segment.is_some(), "an intact seam must be retained");
        assert_eq!(state.liveness_polls, 0);
        unlink_test_segment(SEGMENT_NAME);
    }

    /// (3) COLD/FIRST TICK (bootstrap rule): the poll is bounded by the ~10s
    /// cadence — no-op steps until the first cadence, then detection.
    #[test]
    fn idle_replacement_detected_on_the_first_cadence() {
        let _guard = ghost_lock();
        create_test_segment(SEGMENT_NAME, [4u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        create_test_segment(SEGMENT_NAME, [5u8; 16]); // replaced before the first poll
        for _ in 0..(RETRY_ATTACH_EVERY - 1) {
            step(&absent_artifact(), &mut state);
            assert!(state.segment.is_some(), "not yet at the cadence");
        }
        step(&absent_artifact(), &mut state);
        assert!(state.segment.is_none(), "detected on the first cadence");
        unlink_test_segment(SEGMENT_NAME);
    }

    /// (4) absent-name (bridge down mid-idle): is_replaced is fail-true, so
    /// the idle arm also covers bridge death; the Absent retry arm holds.
    #[test]
    fn idle_absent_segment_drops_to_none() {
        let _guard = ghost_lock();
        create_test_segment(SEGMENT_NAME, [6u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach");
        let mut state = test_state(Some(segment));
        state.liveness_polls = RETRY_ATTACH_EVERY - 1;
        unlink_test_segment(SEGMENT_NAME);
        step(&absent_artifact(), &mut state);
        assert!(state.segment.is_none(), "an absent seam must drop to None");
    }

    fn seam_alerts() -> usize {
        urgent::list()
            .iter()
            .filter(|issue| issue.code == "BRIDGE_SEAM_REPLACED")
            .count()
    }

    /// BRIDGE_SEAM_REPLACED (2026-11-26): an expected bridge restart that comes
    /// back within the bound raises NOTHING (it used to alert on every restart
    /// and stay until the next applied publish, up to the 24 h TTL).
    #[test]
    fn seam_restart_that_recovers_within_the_bound_raises_nothing() {
        let _urgent = urgent::test_lock();
        let _ = urgent::clear_by_identity("BRIDGE_SEAM_REPLACED", "bridge-broker:seam-replaced");
        let mut state = test_state(None);
        let since = Instant::now();
        state.seam_replaced = Some(SeamReplaced { since, reported: false });
        maybe_report_seam_unrecovered(&mut state, since + Duration::from_secs(10));
        assert_eq!(seam_alerts(), 0, "a restart inside the bound is not an alert");
        note_seam_reattached(&mut state);
        assert!(state.seam_replaced.is_none(), "the re-attach retires the episode");
        maybe_report_seam_unrecovered(&mut state, since + SEAM_RECOVERY_BOUND * 2);
        assert_eq!(seam_alerts(), 0, "a recovered restart never alerts later");
    }

    /// A bridge that does NOT come back alerts exactly once past the bound,
    /// and the eventual re-attach clears it.
    #[test]
    fn seam_restart_not_recovered_past_the_bound_alerts_once_and_clears_on_reattach() {
        let _urgent = urgent::test_lock();
        let _ = urgent::clear_by_identity("BRIDGE_SEAM_REPLACED", "bridge-broker:seam-replaced");
        let mut state = test_state(None);
        let since = Instant::now();
        state.seam_replaced = Some(SeamReplaced { since, reported: false });
        maybe_report_seam_unrecovered(&mut state, since + SEAM_RECOVERY_BOUND);
        assert_eq!(seam_alerts(), 1, "not back at the bound => one alert");
        maybe_report_seam_unrecovered(&mut state, since + SEAM_RECOVERY_BOUND * 3);
        assert_eq!(seam_alerts(), 1, "never re-raised for the same episode");
        note_seam_reattached(&mut state);
        assert_eq!(seam_alerts(), 0, "the re-attach clears the alert");
        assert!(state.seam_replaced.is_none());
    }

    /// Cold/first tick (bootstrap rule): a broker that never saw a replaced
    /// seam (fresh start, segment absent) never alerts from this path.
    #[test]
    fn seam_never_replaced_never_alerts() {
        let _urgent = urgent::test_lock();
        let _ = urgent::clear_by_identity("BRIDGE_SEAM_REPLACED", "bridge-broker:seam-replaced");
        let mut state = test_state(None);
        maybe_report_seam_unrecovered(&mut state, Instant::now() + SEAM_RECOVERY_BOUND * 10);
        note_seam_reattached(&mut state);
        assert_eq!(seam_alerts(), 0);
    }

    /// NON-VACUOUS (#4, the coordinator rev 4845): `posture::log_posture` actually EMITS
    /// the `RESOLVED_POSTURE` event carrying the resolved fields — a
    /// commit-message claim is not a surface. A regression that drops the log
    /// FAILS here.
    #[test]
    fn resolved_posture_is_emitted_as_a_logged_event() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
            type Writer = CaptureWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CaptureWriter(buf.clone()))
            .with_ansi(false)
            .finish();
        let posture = posture::resolve_posture(posture::PostureInput {
            queue_mode_observe: false,
            dataplane_bridge_present: false,
        });
        tracing::subscriber::with_default(subscriber, || posture::log_posture(&posture));
        let out = String::from_utf8(buf.lock().unwrap().clone()).unwrap_or_default();
        assert!(
            out.contains("RESOLVED_POSTURE"),
            "the event must be emitted: {out}"
        );
        assert!(
            out.contains("baseline_max_circuits="),
            "the resolved fields must be emitted: {out}"
        );
        assert!(
            out.contains("side=\"lqosd\""),
            "the side must be emitted: {out}"
        );
    }
    fn map_report(
        generation: &str,
        key: &str,
        names: &[&str],
        owners: &[u16],
        numbers: &[u64],
    ) -> applied::AppliedGeneration {
        applied::AppliedGeneration {
            generation: generation.to_string(),
            content_key: key.to_string(),
            desired_world_content_key: Some(key.to_string()),
            slot_order: Some(names.iter().map(|n| (*n).to_string()).collect()),
            owners: Some(owners.to_vec()),
            slot_numbers: Some(numbers.to_vec()),
        }
    }

    /// W3 (pin 2): a middle remove leaves a numeric-table hole; the matching
    /// live names/owners must still CONVERGE (holes are legal in the numeric
    /// table). This is the anti-permanent-false-stale case.
    #[test]
    fn placement_identity_accepts_a_middle_remove_hole() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c3"]);
        let key = "remove-key";
        state.last_desired_world_key = Some(key.to_string());
        state.applied.adopt(
            map_report("g-remove", key, &["c1", "c3"], &[0, 0], &[1, 3]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_none(),
            "a hole at numeric 2 is legal; c1@1/c3@3 converged"
        );
        assert!(!state.placement_stale_reported);
    }

    /// LibreQoS#1189: the report's FOLDED leaf multiset is compared, not only
    /// the slot-row name set. The slot rows/owners match the desired 3 leaves
    /// while the report's transaction carries a 4th applied leaf, so every term
    /// before this one passes and the broker used to call it converged.
    #[test]
    fn placement_identity_names_an_extra_applied_leaf() {
        let mut state = test_state(None);
        let key = "tx-1189";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.last_desired_world_key = Some(key.to_string());
        state.applied.adopt(
            map_report("g-1189", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]),
            fence_tx(&["c1", "c2", "c3", "c4"]),
            Some(&desired),
        );
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("an extra applied leaf must fail the identity");
        assert_eq!(
            err,
            super::IdentityMismatch::LeafMultiset {
                desired: 3,
                applied: 4,
                applied_fewer: 0,
                applied_more: 1,
                applied_fewer_examples: vec![],
                applied_more_examples: vec!["c4 (got x1)".to_string()],
            }
        );
        let text = err.to_string();
        assert!(
            text.contains("leaf multiset") && text.contains("c4 (got x1)"),
            "the diagnostic names the term and the extra leaf: {text}"
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_some(),
            "an extra applied leaf is not a converged world"
        );
    }

    /// LibreQoS#1189, duplicate multiplicity: the report applies `c3` twice, so
    /// the term counts occurrences (four applied upserts against three desired).
    #[test]
    fn placement_identity_names_a_duplicated_applied_leaf() {
        let mut state = test_state(None);
        let key = "tx-1189-dup";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.last_desired_world_key = Some(key.to_string());
        state.applied.adopt(
            map_report("g-dup", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]),
            fence_tx(&["c1", "c2", "c3", "c3"]),
            Some(&desired),
        );
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("a duplicated applied leaf must fail the identity");
        assert_eq!(
            err,
            super::IdentityMismatch::LeafMultiset {
                desired: 3,
                applied: 4,
                applied_fewer: 0,
                applied_more: 1,
                applied_fewer_examples: vec![],
                applied_more_examples: vec!["c3 (got x2)".to_string()],
            }
        );
        assert!(
            err.to_string().contains("c3 (got x2)"),
            "the diagnostic shows the multiplicity: {err}"
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_some(),
            "a duplicate is not converged"
        );
    }

    /// LibreQoS#1189, equal count but different names: the totals agree, so the
    /// term must compare names, not just their number.
    #[test]
    fn placement_identity_names_a_swapped_applied_leaf() {
        let mut state = test_state(None);
        let key = "tx-1189-swap";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.applied.adopt(
            map_report("g-swap", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]),
            fence_tx(&["c1", "c2", "c4"]),
            Some(&desired),
        );
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("an equal-count, different-name multiset must fail");
        assert_eq!(
            err,
            super::IdentityMismatch::LeafMultiset {
                desired: 3,
                applied: 3,
                applied_fewer: 1,
                applied_more: 1,
                applied_fewer_examples: vec!["c3 (want x1)".to_string()],
                applied_more_examples: vec!["c4 (got x1)".to_string()],
            }
        );
    }

    /// REV-T1 (LibreQoS#1189): the counted term keeps the Upsert-only convention
    /// of the name-set term. A report transaction may also carry `Remove`/`Move`
    /// ops for circuits that already left the world; those apply nothing, so the
    /// identity is unchanged and must still converge.
    #[test]
    fn placement_identity_ignores_non_upsert_leaf_ops() {
        let mut state = test_state(None);
        let key = "tx-1189-non-upsert";
        let desired = fence_tx(&["c1", "c2"]);
        let mut report_tx = fence_tx(&["c1", "c2"]);
        report_tx.leaf_ops.push(DataplaneLeafOp::Remove {
            circuit_id: "c9".to_string(),
        });
        report_tx.leaf_ops.push(DataplaneLeafOp::Move {
            circuit_id: "c8".to_string(),
            new_parent_node_id: "site-1".to_string(),
        });
        state.applied.adopt(
            map_report("g-non-upsert", key, &["c1", "c2"], &[0, 1], &[1, 2]),
            report_tx,
            Some(&desired),
        );
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Ok(()),
            "a Remove/Move applies no leaf, so the multiset still matches"
        );
    }

    /// REV-T2: the mismatched-name examples are CAPPED while the count stays
    /// exact — four extra applied names still report `applied_more == 4` and
    /// carry no more than [`super::IDENTITY_EXAMPLE_NAMES`] examples.
    #[test]
    fn placement_identity_counts_every_extra_name_but_caps_the_examples() {
        let mut state = test_state(None);
        let key = "tx-1189-cap";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.applied.adopt(
            map_report("g-cap", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]),
            fence_tx(&["c1", "c2", "c3", "c4", "c5", "c6", "c7"]),
            Some(&desired),
        );
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("four extra applied leaves must fail the identity");
        let super::IdentityMismatch::LeafMultiset {
            applied,
            applied_more,
            applied_more_examples,
            ..
        } = err
        else {
            panic!("expected the leaf-multiset term");
        };
        assert_eq!(
            (applied, applied_more),
            (7, 4),
            "every extra applied name is counted, not just the examples"
        );
        assert_eq!(
            applied_more_examples.len(),
            super::IDENTITY_EXAMPLE_NAMES,
            "the examples are capped"
        );
        assert_eq!(
            applied_more_examples,
            vec![
                "c4 (got x1)".to_string(),
                "c5 (got x1)".to_string(),
                "c6 (got x1)".to_string(),
            ],
            "the examples are the first capped names in name order"
        );
    }

    /// REV-T1 (pass 2): the `fewer` side is capped as well. Four desired names
    /// the report's transaction applies zero times still count 4 while the
    /// examples stop at [`super::IDENTITY_EXAMPLE_NAMES`], in name order. The
    /// names stay in `slot_order`, so the name-set term passes and this term is
    /// the one that fires.
    #[test]
    fn placement_identity_counts_every_short_name_but_caps_the_examples() {
        let mut state = test_state(None);
        let key = "tx-1189-fewer-cap";
        let desired = fence_tx(&["d1", "d2", "d3", "d4"]);
        state.applied.adopt(
            map_report(
                "g-fewer-cap",
                key,
                &["d1", "d2", "d3", "d4"],
                &[0, 0, 0, 0],
                &[1, 2, 3, 4],
            ),
            fence_tx(&[]),
            Some(&desired),
        );
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("four names applied zero times must fail the identity");
        let super::IdentityMismatch::LeafMultiset {
            applied,
            applied_fewer,
            applied_fewer_examples,
            ..
        } = err
        else {
            panic!("expected the leaf-multiset term");
        };
        assert_eq!(applied, 0, "the report applies no leaf upsert at all");
        assert_eq!(
            applied_fewer, 4,
            "every name the report applies fewer times is counted, not just the examples"
        );
        assert_eq!(
            applied_fewer_examples.len(),
            super::IDENTITY_EXAMPLE_NAMES,
            "the examples are capped"
        );
        assert_eq!(
            applied_fewer_examples,
            vec![
                "d1 (want x1)".to_string(),
                "d2 (want x1)".to_string(),
                "d3 (want x1)".to_string(),
            ],
            "the examples are the first capped names in name order"
        );
    }

    /// REV-T2 (pass 2): provenance and the owner table precede the counted leaf
    /// multiset. Both states below would also fail the multiset term, so each
    /// assertion pins which term the broker reports.
    #[test]
    fn the_leaf_multiset_term_does_not_precede_provenance_or_owners() {
        // `test_state(None)` is ACK-fold, and its folded world has no leaf.
        let state = test_state(None);
        let desired = fence_tx(&["c1"]);
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Err(super::IdentityMismatch::NotReportProvenance),
            "an ack-folded base is not report-proven, whatever the multiset says"
        );

        // A report with no owner table whose transaction applies an extra leaf.
        let mut state = test_state(None);
        let key = "tx-1189-owners-precedence";
        let desired = fence_tx(&["c1"]);
        state.applied.adopt(
            applied::AppliedGeneration {
                generation: "g-owners-precedence".to_string(),
                content_key: key.to_string(),
                desired_world_content_key: Some(key.to_string()),
                slot_order: Some(vec!["c1".to_string()]),
                owners: None,
                slot_numbers: Some(vec![1]),
            },
            fence_tx(&["c1", "c2"]),
            Some(&desired),
        );
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Err(super::IdentityMismatch::OwnersNotReported),
            "the missing owner table is reported before the leaf multiset"
        );
    }

    /// REV-T4: term precedence. A report whose `slot_numbers`/`owners` lengths
    /// disagree AND whose applied leaf multiset differs fails as `LeafMultiset`,
    /// because that term is evaluated first.
    #[test]
    fn the_leaf_multiset_term_precedes_parallel_lengths() {
        let mut state = test_state(None);
        let key = "tx-1189-precedence";
        let desired = fence_tx(&["c1", "c2"]);
        let report = applied::AppliedGeneration {
            generation: "g-precedence".to_string(),
            content_key: key.to_string(),
            desired_world_content_key: Some(key.to_string()),
            slot_order: Some(vec!["c1".to_string(), "c2".to_string()]),
            owners: Some(vec![0]),
            slot_numbers: Some(vec![1, 2]),
        };
        state
            .applied
            .adopt(report, fence_tx(&["c1", "c2", "c3"]), Some(&desired));
        assert_ne!(
            state.applied.slot_numbers().len(),
            state.applied.owners().len(),
            "the report's parallel lists disagree"
        );
        assert!(
            matches!(
                super::placement_identity_check(&state.applied, &desired),
                Err(super::IdentityMismatch::LeafMultiset { .. })
            ),
            "the leaf multiset is reported before the parallel lengths"
        );
    }

    /// The anti-permanent-false-stale case: an identical leaf multiset passes,
    /// and the same world stays converged across periodic re-reads.
    #[test]
    fn placement_identity_accepts_the_same_leaf_multiset() {
        let mut state = test_state(None);
        let key = "tx-same-leaves";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.last_desired_world_key = Some(key.to_string());
        let report = map_report("g-same", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]);
        state
            .applied
            .adopt(report.clone(), desired.clone(), Some(&desired));
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Ok(())
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_none(),
            "an identical multiset converges"
        );
        state.applied.adopt(report, desired.clone(), Some(&desired));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_none(),
            "the re-read stays converged"
        );
        assert_eq!(
            state.placement_stale_episodes, 0,
            "no PLACEMENT_STALE episode"
        );
    }

    /// The adopt path (`applied::AppliedState::install_report`) uses the same
    /// core, so a report with an extra folded leaf is never the converged
    /// slot-map snapshot. The corrected report under the SAME key/generation is
    /// then the FIRST snapshot: its different assignment is not a
    /// same-generation divergence, and the stale timer clears.
    #[test]
    fn a_report_with_an_extra_applied_leaf_never_settles_and_a_correction_does() {
        let mut state = test_state(None);
        let key = "tx-1189-recover";
        let desired = fence_tx(&["c1", "c2", "c3"]);
        state.last_desired_world_key = Some(key.to_string());
        // The defective report: rows/owners match the desired world, the folded
        // leaves carry an extra c4.
        state.applied.adopt(
            map_report("g-fix", key, &["c1", "c2", "c3"], &[0, 1, 2], &[1, 2, 3]),
            fence_tx(&["c1", "c2", "c3", "c4"]),
            Some(&desired),
        );
        assert!(matches!(
            super::placement_identity_check(&state.applied, &desired),
            Err(super::IdentityMismatch::LeafMultiset { .. })
        ));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_some(),
            "the extra leaf starts the timer"
        );
        // The corrected report, same key/generation, a DIFFERENT assignment: a
        // snapshot taken from the defective report would read as a divergence.
        state.applied.adopt(
            map_report("g-fix", key, &["c1", "c2", "c3"], &[1, 0, 2], &[1, 2, 3]),
            desired.clone(),
            Some(&desired),
        );
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Ok(())
        );
        assert!(
            !state.applied.slot_map_diverged(),
            "the report that failed identity was never snapshotted"
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_none(),
            "the corrected report settles"
        );
        assert_eq!(
            state.placement_stale_episodes, 0,
            "no PLACEMENT_STALE episode"
        );
    }

    /// W3 (pin 2): a hole in a LIVE slot is not a valid placement.
    #[test]
    fn placement_identity_rejects_a_hole_in_a_live_slot() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c2"]);
        let key = "live-hole-key";
        state.last_desired_world_key = Some(key.to_string());
        state.applied.adopt(
            map_report("g-live-hole", key, &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        state.applied.set_slot_owner_for_test(2, u16::MAX);
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_some(),
            "a hole in a live slot (2) must not converge"
        );
    }

    /// W3 (pin 2): the SAME live names under the SAME desired key+generation
    /// with a different assignment or different hole positions are NOT
    /// converged; a layout that then holds steady clears.
    ///
    /// Changed for the PLACEMENT_STALE latch fix
    /// (`docs/placement_stale_latch_fix_card.md` part 2): a same-generation map
    /// change now re-snapshots, so each change is a divergence for the report
    /// that carries it, and the NEXT identical report clears without a new
    /// generation. The old test asserted that returning to the FIRST layout
    /// cleared, i.e. that the first snapshot was kept forever, which is the
    /// latch itself.
    #[test]
    fn placement_identity_rejects_same_names_different_layout() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c2"]);
        let key = "stable-key";
        state.last_desired_world_key = Some(key.to_string());
        state.applied.adopt(
            map_report("g-stable", key, &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_none(), "baseline converges");
        // Different assignment, same names/numbers/generation/key.
        state.applied.adopt(
            map_report("g-stable", key, &["c1", "c2"], &[1, 1], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_some(),
            "same names + different assignment is a divergence"
        );
        // Different hole positions, same names/owners/generation/key.
        state.applied.adopt(
            map_report("g-stable", key, &["c1", "c2"], &[0, 0], &[1, 3]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_some(),
            "same names + different hole positions is a divergence"
        );
        // Back to the first layout: still a change against the latest
        // snapshot, so still a divergence for this report...
        state.applied.adopt(
            map_report("g-stable", key, &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_some(),
            "a layout change is a divergence for the report that carries it"
        );
        // ...and the next identical report clears, with no generation change.
        state.applied.adopt(
            map_report("g-stable", key, &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_none(),
            "a layout that holds steady clears the timer"
        );
    }

    /// PLACEMENT_STALE latch fix (`docs/placement_stale_latch_fix_card.md`),
    /// the jackrabbit race: publish 2 completes, and a BASE_ADOPT lands ~45 ms
    /// later MID site-attach, with the new site's circuits not yet in the slot
    /// table. A second BASE_ADOPT of the SAME generation 10 s later carries the
    /// finished map. OLD: the mid-attach map became the converged snapshot, the
    /// finished map read as a same-generation divergence, and the alert latched
    /// until a new generation or the 24 h TTL. NEW: the mid-attach report fails
    /// identity (desired-only names), so it is never snapshotted; the finished
    /// report converges without a generation change.
    #[test]
    fn placement_stale_adopt_during_site_attach_does_not_latch() {
        let mut state = test_state(None);
        let key = "tx-9ea2";
        // Publish 2: the desired world gains site B's circuits c3/c4.
        let desired = fence_tx(&["c1", "c2", "c3", "c4"]);
        state.last_desired_world_key = Some(key.to_string());
        // BASE_ADOPT #1 (03:38:47.015), mid site-attach: the bridge has applied
        // generation 9ea2 but its slot table only carries the first site.
        let mid_attach = map_report("g-9ea2", key, &["c1", "c2"], &[0, 1], &[1, 2]);
        state.applied.adopt(mid_attach, desired.clone(), Some(&desired));
        assert!(
            matches!(
                super::placement_identity_check(&state.applied, &desired),
                Err(super::IdentityMismatch::NameSet { desired_only: 2, .. })
            ),
            "the mid-attach report names the failing term: desired-only circuits"
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(state.placement_stale_since.is_some(), "mid-attach is not converged");
        // BASE_ADOPT #2, 10 s later, SAME generation, the finished map.
        let finished = map_report("g-9ea2", key, &["c1", "c2", "c3", "c4"], &[0, 1, 0, 1], &[1, 2, 3, 4]);
        state.applied.adopt(finished.clone(), desired.clone(), Some(&desired));
        assert!(
            !state.applied.slot_map_diverged(),
            "a map first seen after a failed-identity report is the first snapshot, not a divergence"
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(
            state.placement_stale_since.is_none(),
            "the finished map converges without a generation change"
        );
        // The periodic re-read of the same map stays converged.
        state.applied.adopt(finished, desired.clone(), Some(&desired));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(state.placement_stale_since.is_none(), "a steady map stays converged");
        assert_eq!(state.placement_stale_episodes, 0, "no PLACEMENT_STALE episode");
    }

    /// Latch fix part 2: even after a CONVERGED snapshot, a genuine
    /// same-generation map change alerts at the bound but does not latch: the
    /// next identical report clears it with no generation change (the 24 h
    /// issue TTL is never the mechanism).
    #[test]
    fn placement_stale_same_generation_divergence_clears_on_the_next_identical_report() {
        let mut state = test_state(None);
        let key = "tx-steady";
        let desired = fence_tx(&["c1", "c2"]);
        state.last_desired_world_key = Some(key.to_string());
        let first = map_report("g-steady", key, &["c1", "c2"], &[0, 1], &[1, 2]);
        state.applied.adopt(first, desired.clone(), Some(&desired));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(state.placement_stale_since.is_none(), "the first passing map converges");
        // The bridge rebalances: same generation, owners swapped.
        let moved = map_report("g-steady", key, &["c1", "c2"], &[1, 0], &[1, 2]);
        state.applied.adopt(moved.clone(), desired.clone(), Some(&desired));
        assert_eq!(
            super::placement_identity_check(&state.applied, &desired),
            Err(super::IdentityMismatch::SlotMapDiverged)
        );
        super::refresh_placement_stale(&mut state, Some(&desired));
        state.placement_stale_since = Some(Instant::now() - Duration::from_secs(31));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(state.placement_stale_reported, "a real divergence still alerts at the bound");
        // The forced re-read returns the same (moved) map: cleared.
        state.applied.adopt(moved, desired.clone(), Some(&desired));
        super::refresh_placement_stale(&mut state, Some(&desired));
        assert!(state.placement_stale_since.is_none(), "cleared without a generation change");
        assert!(!state.placement_stale_reported);
        assert_eq!(state.placement_stale_episodes, 1, "one episode, then clear");
    }

    /// Latch fix part 1 at the AppliedState level: with no desired world (before
    /// the first artifact read) nothing is snapshotted, so no divergence can be
    /// judged against an unproven map.
    #[test]
    fn adopt_without_a_desired_world_never_snapshots() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c2"]);
        state.applied.adopt(map_report("g-x", "k", &["c1", "c2"], &[0, 1], &[1, 2]), tx.clone(), None);
        state.applied.adopt(map_report("g-x", "k", &["c1", "c2"], &[1, 0], &[1, 2]), tx.clone(), None);
        assert!(!state.applied.slot_map_diverged(), "no snapshot, so no divergence");
        state.applied.adopt(map_report("g-x", "k", &["c1", "c2"], &[1, 0], &[1, 2]), tx.clone(), Some(&tx));
        assert!(!state.applied.slot_map_diverged(), "the first passing report is the snapshot");
    }

    /// PLACEMENT_STALE_DIAGNOSIS.md: the IDENTICAL-KEYS race. After an APPLIED
    /// ack the base is the interim ACK fold with the frame's desired key, equal
    /// to the current desired key. OLD: the confirming report arrived only at the
    /// 60 s periodic re-read, past the 30 s bound, so a warning fired on every
    /// bridge start. NEW: the first unconverged tick requests the report now
    /// (and the AckFold base re-reads on the short retry); the report confirms
    /// inside the bound and NO warning is raised. A report that never confirms
    /// still alerts at the bound, and a real key change still alerts.
    #[test]
    fn placement_stale_ack_fold_race_requests_the_report_and_raises_no_warning() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c2"]);
        let report = |key: &str| applied::AppliedGeneration {
            generation: "g-confirm".to_string(),
            content_key: key.to_string(),
            desired_world_content_key: Some(key.to_string()),
            slot_order: Some(vec!["c1".to_string(), "c2".to_string()]),
            owners: Some(vec![0, 0]),
            slot_numbers: Some(vec![1, 2]),
        };
        state.last_desired_world_key = Some("tx-b207".to_string());
        // (1) The race: the ACK fold carries the identical desired key.
        state
            .applied
            .fold_ack_with_desired(tx.clone(), Some("tx-b207".to_string()), Vec::new());
        state.report_reread_due = false;
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.report_reread_due, "identical keys + an AckFold base request the report now");
        assert!(!state.placement_stale_reported, "no warning before the bound");
        assert_eq!(super::next_report_reread_delay(&state), REPORT_REREAD_RETRY, "an AckFold base re-reads on the short retry");
        // (2) The requested report confirms inside the bound: converged, no warning.
        state.applied.adopt(report("tx-b207"), tx.clone(), Some(&tx));
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_none(), "the report converges");
        assert_eq!(state.placement_stale_episodes, 0, "NO warning for the race");
        assert_eq!(super::next_report_reread_delay(&state), REPORT_REREAD_PERIOD, "a Report-confirmed base keeps the periodic cadence");
        // (3) Semantics kept: a REAL desired change with no convergence alerts at 30 s.
        state.last_desired_world_key = Some("tx-next".to_string());
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_some(), "a key change starts the timer");
        state.placement_stale_since = Some(Instant::now() - Duration::from_secs(31));
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_reported, "an unconverged desired change alerts at the bound");
        assert_eq!(state.placement_stale_episodes, 1);
        assert_eq!(
            super::placement_unconverged_reason(&state, Some("tx-b207"), Some("tx-next"), None),
            "the dataplane is still running an older shaping configuration than requested"
        );
        // (4) Semantics kept: identical keys but a report that NEVER confirms still alerts.
        let mut stuck = test_state(None);
        stuck.last_desired_world_key = Some("tx-b207".to_string());
        stuck
            .applied
            .fold_ack_with_desired(tx.clone(), Some("tx-b207".to_string()), Vec::new());
        super::refresh_placement_stale(&mut stuck, Some(&tx));
        stuck.placement_stale_since = Some(Instant::now() - Duration::from_secs(31));
        super::refresh_placement_stale(&mut stuck, Some(&tx));
        assert!(stuck.placement_stale_reported, "an unconfirmed fold still alerts at the bound");
        assert!(
            super::placement_unconverged_reason(&stuck, Some("tx-b207"), Some("tx-b207"), None)
                .contains("confirm the latest update"),
            "the message names the failing term"
        );
    }

    /// Instrument (PLACEMENT_STALE "slot-map identity mismatch"): the check
    /// names the failing term with counts, and agrees with the boolean rule.
    #[test]
    fn placement_identity_check_names_the_failing_term() {
        let key = "tx-ident";
        let report_tx = fence_tx(&["c1", "c2"]);
        // Converged: Ok, and the boolean rule agrees.
        let mut state = test_state(None);
        state
            .applied
            .adopt(map_report("g-1", key, &["c1", "c2"], &[0, 1], &[1, 2]), report_tx.clone(), Some(&report_tx));
        assert_eq!(super::placement_identity_check(&state.applied, &report_tx), Ok(()));
        assert!(super::placement_identity_matches(&state, &report_tx));

        // A desired circuit the report does not carry: NameSet with counts.
        let desired = fence_tx(&["c1", "c2", "c3"]);
        let err = super::placement_identity_check(&state.applied, &desired)
            .expect_err("a desired-only name fails");
        assert_eq!(
            err,
            super::IdentityMismatch::NameSet {
                desired: 3,
                applied: 2,
                desired_only: 1,
                applied_only: 0,
                desired_only_examples: vec!["c3".to_string()],
                applied_only_examples: vec![],
            }
        );
        assert!(!super::placement_identity_matches(&state, &desired));
        state.last_desired_world_key = Some(key.to_string());
        let reason = super::placement_unconverged_reason(&state, Some(key), Some(key), Some(&desired));
        assert!(
            reason.contains("1 missing from dataplane (c3)"),
            "the alert names the missing circuit: {reason}"
        );

        // Numerics out of row order (a middle remove+add on the bridge): the
        // owner table is rejected today (the owner map empties), and the check
        // says so by name.
        let mut out_of_order = test_state(None);
        out_of_order
            .applied
            .adopt(map_report("g-2", key, &["c1", "c2"], &[0, 1], &[2, 1]), report_tx.clone(), Some(&report_tx));
        assert!(matches!(
            super::placement_identity_check(&out_of_order.applied, &report_tx),
            Err(super::IdentityMismatch::ParallelLengths { slot_order: 2, slot_numbers: 2, owners: 0 })
        ));
    }

    #[test]
    fn placement_stale_suppressed_during_healthy_maintenance_hold_and_alerts_when_forced_or_expired()
    {
        let _guard = ghost_lock();
        let seg_name = format!("lqosd-test-maint-stale-{}", std::process::id());
        create_full_test_segment(&seg_name, [41u8; 16]);
        let seg = SeamSegment::attach(&seg_name).expect("attach test segment");
        let mut state = test_state(Some(seg));
        let tx = fence_tx(&["c1", "c2"]);
        state.applied.adopt(
            map_report("g-1", "tx-old", &["c1", "c2"], &[0, 1], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        state.last_desired_world_key = Some("tx-new".to_string());
        state.maintenance.force_apply_hours = 24;

        // Healthy intentional hold: suppresses & clears stale timer.
        state.placement_stale_since = Some(Instant::now() - Duration::from_secs(5));
        state.deferred_maintenance = Some(maintenance::DeferredMaintenance {
            class: maintenance::PauseClass::Reparent,
            first_deferred_unix: now_unix(),
            held_ops: 3,
            forced: false,
        });
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_none());
        assert!(!state.placement_stale_reported);

        // Forced hold (after failed apply-now): must NOT suppress.
        state.deferred_maintenance.as_mut().unwrap().forced = true;
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_some());

        // Expired past force_apply_hours: must NOT suppress.
        state.placement_stale_since = None;
        state.deferred_maintenance = Some(maintenance::DeferredMaintenance {
            class: maintenance::PauseClass::Reparent,
            first_deferred_unix: now_unix().saturating_sub(25 * 3600),
            held_ops: 3,
            forced: false,
        });
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_some());

        // Detached segment: must NOT suppress even with fresh hold.
        state.placement_stale_since = None;
        state.segment = None;
        state.deferred_maintenance = Some(maintenance::DeferredMaintenance {
            class: maintenance::PauseClass::Reparent,
            first_deferred_unix: now_unix(),
            held_ops: 3,
            forced: false,
        });
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_some());

        unlink_test_segment(&seg_name);
    }

    #[test]
    fn maintenance_force_origin_preserved_across_failed_forced_emit() {
        use lqos_dataplane_types::{ApplyMode, DataplaneLeafAqm, DataplaneRatePair};

        let mut state = test_state(None);
        let now_min = maintenance::now_local_minutes(None);
        let start = (now_min + 5) % 1440;
        let end = (now_min + 10) % 1440;
        state.maintenance.start_local = format!("{:02}:{:02}", start / 60, start % 60);
        state.maintenance.end_local = format!("{:02}:{:02}", end / 60, end % 60);
        state.maintenance.max_pause_ms = 25;
        state.maintenance.force_apply_hours = 24;

        let mut delta = DataplaneTransaction {
            generation: String::new(),
            inner_ops: Vec::new(),
            leaf_ops: Vec::new(),
            mapping_ops: Vec::new(),
            lpm_delta: Vec::new(),
            steering_vlans: Vec::new(),
            schema_version: None,
            apply_mode: ApplyMode::Incremental,
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        };
        for i in 0..500 {
            delta.leaf_ops.push(DataplaneLeafOp::Upsert {
                circuit_id: format!("c-{i}"),
                parent_node_id: "root".to_string(),
                download: DataplaneRatePair {
                    commit_kbps: 1,
                    ceil_kbps: 100,
                },
                upload: DataplaneRatePair {
                    commit_kbps: 1,
                    ceil_kbps: 100,
                },
                aqm: DataplaneLeafAqm::Cake {
                    diffserv4: true,
                    rtt_ms: None,
                },
                admin_up: true,
            });
        }

        // Initial hold: forced == false.
        assert!(maintenance_should_hold(&mut state, &delta, 500, "k"));
        let origin = state.deferred_maintenance.as_ref().unwrap().first_deferred_unix;
        assert!(!state.deferred_maintenance.as_ref().unwrap().forced);

        // Apply-now emits and records force origin.
        state.apply_now = true;
        assert!(!maintenance_should_hold(&mut state, &delta, 500, "k"));
        assert!(state.deferred_maintenance.is_none());
        assert_eq!(state.maintenance_force_origin_unix, Some(origin));

        // Simulated failed emit re-entering hold: forced == true and origin preserved.
        assert!(maintenance_should_hold(&mut state, &delta, 500, "k"));
        let held = state.deferred_maintenance.as_ref().unwrap();
        assert!(held.forced);
        assert_eq!(held.first_deferred_unix, origin);

        // Once force_apply_hours elapses, repeated failed emits keep emitting (never re-hold).
        let expired = now_unix().saturating_sub(25 * 3600);
        state.deferred_maintenance.as_mut().unwrap().first_deferred_unix = expired;
        state.maintenance_force_origin_unix = Some(expired);
        assert!(!maintenance_should_hold(&mut state, &delta, 500, "k"));
        assert!(state.deferred_maintenance.is_none());
        assert!(!maintenance_should_hold(&mut state, &delta, 500, "k"));
    }

    #[test]
    fn applied_ack_marks_report_reread_due_even_when_stale_timer_already_armed() {
        let _guard = ghost_lock();
        let seg_name = format!("lqosd-test-ack-reread-{}", std::process::id());
        create_full_test_segment(&seg_name, [42u8; 16]);
        let seg = SeamSegment::attach(&seg_name).expect("attach test segment");
        let mut state = test_state(Some(seg));
        let tx = fence_tx(&["c1", "c2"]);
        let frames = seam::encode_transaction(&tx, Some("tx-new")).expect("encode");
        let pushed = frames.len();
        state.placement_stale_since = Some(Instant::now() - Duration::from_secs(2));
        state.report_reread_due = false;
        state.deferred_maintenance = Some(maintenance::DeferredMaintenance {
            class: maintenance::PauseClass::Reparent,
            first_deferred_unix: now_unix(),
            held_ops: 1,
            forced: true,
        });
        state.maintenance_force_origin_unix = Some(now_unix());

        // Write an Applied ACK directly into the test segment's ack ring.
        let ack = AckFrame::new(AckOutcome::Applied, &tx.generation, 1);
        state
            .segment
            .as_mut()
            .unwrap()
            .push_test_ack(&ack);
        let pending = Pending {
            frames,
            pushed,
            awaiting_ack: true,
            generation: tx.generation.clone(),
            structural_key: translate::structural_identity(&tx),
            current_tx: tx.clone(),
            seq_pos: 1,
            seq_len: 1,
            applied_after_current: tx.clone(),
            desired_key: Some("tx-new".to_string()),
            attempt_retries: 0,
            ack_timeouts: 0,
        };
        assert!(matches!(resolve_pending(&mut state, pending, None), Resolve::Cleared));
        assert!(
            state.report_reread_due,
            "Applied ACK must immediately request an authoritative report re-read"
        );
        assert!(state.deferred_maintenance.is_none());
        assert!(state.maintenance_force_origin_unix.is_none());
        unlink_test_segment(&seg_name);
    }

    /// PHASE B closure (#1189, 2026-12-10): COMPOSED UNIT COVERAGE — the
    /// pending transaction is the producer's REAL `semantic_diff` emission for
    /// `[c1,c2,c3] -> [c1,c3]`, then a REAL `REBUILD_REQUIRED` ack (code 11) is
    /// resolved on a test segment. It is neither a `step()` run nor a live-bridge
    /// test: it pins the broker's disposition of the ack the bridge raises for
    /// this delta (no quarantine, no hold, no fence — the cold rebuild IS the
    /// repair), and that the corrected post-rebuild report — the removed row
    /// left as a numeric hole — passes the identity check and CONVERGES, so the
    /// remove is not re-emitted forever.
    #[test]
    fn rebuild_required_holds_and_fences_nothing_and_the_rebuilt_report_converges() {
        let _guard = ghost_lock();
        let seg_name = format!("lqosd-test-r3-converge-{}", std::process::id());
        create_full_test_segment(&seg_name, [44u8; 16]);
        let seg = SeamSegment::attach(&seg_name).expect("attach test segment");
        let mut state = test_state(Some(seg));
        // The applied world carries c1,c2,c3; the desired world drops the MIDDLE
        // circuit. The pending transaction is the producer's own emission.
        let base_world = fence_tx(&["c1", "c2", "c3"]);
        let desired_world = fence_tx(&["c1", "c3"]);
        let order: Vec<String> = ["c1", "c2", "c3"]
            .iter()
            .map(|c| (*c).to_string())
            .collect();
        let outcome =
            translate::semantic_diff(&desired_world, Some(&base_world), Some(&order), &[], false);
        let delta = outcome
            .delta
            .clone()
            .expect("the interior remove must emit");
        assert_eq!(
            delta.leaf_ops,
            vec![DataplaneLeafOp::Remove {
                circuit_id: "c2".to_string()
            }],
            "the composed diff emits exactly the interior Remove(c2)"
        );
        assert_eq!(
            translate::content_key(
                outcome
                    .baseline
                    .as_ref()
                    .expect("a delta carries a baseline")
            ),
            translate::content_key(&desired_world),
            "the emitted delta folds to the desired world"
        );
        let world_key = translate::content_key(&desired_world);
        let frames = seam::encode_transaction(&delta, Some(&world_key)).expect("encode");
        let pushed = frames.len();
        state.last_desired_world_key = Some(world_key.clone());
        state.held_ops.clear();
        state.terminal_fence = None;
        state.report_reread_due = false;
        state
            .segment
            .as_mut()
            .expect("the test segment is attached")
            .push_test_ack(&AckFrame::new(
                AckOutcome::RebuildRequired,
                &delta.generation,
                1,
            ));
        let pending = Pending {
            frames,
            pushed,
            awaiting_ack: true,
            generation: delta.generation.clone(),
            structural_key: translate::structural_identity(&delta),
            current_tx: delta.clone(),
            seq_pos: 1,
            seq_len: 1,
            applied_after_current: delta.clone(),
            desired_key: Some(world_key.clone()),
            attempt_retries: 0,
            ack_timeouts: 0,
        };
        assert!(matches!(
            resolve_pending(&mut state, pending, None),
            Resolve::Cleared
        ));
        assert!(
            state.held_ops.is_empty(),
            "REBUILD_REQUIRED must not quarantine the emitted remove"
        );
        assert!(
            state.terminal_fence.is_none(),
            "REBUILD_REQUIRED must not fence (the rebuild is the repair)"
        );
        assert!(
            state.report_reread_due,
            "the rebuilt world key must be observed on the next report"
        );

        // The post-rebuild report: the removes applied, the numeric row a hole
        // (c1@1, c3@3) — the W3 hole shape plus PR-1's leaf multiset (3 -> 2).
        state.applied.adopt(
            map_report("g-rebuilt", &world_key, &["c1", "c3"], &[0, 0], &[1, 3]),
            desired_world.clone(),
            Some(&desired_world),
        );
        super::refresh_placement_stale(&mut state, Some(&desired_world));
        assert!(
            state.placement_stale_since.is_none(),
            "the rebuilt world CONVERGES (the removed row is a legal hole)"
        );
        assert!(
            super::placement_identity_check(&state.applied, &desired_world).is_ok(),
            "the post-rebuild identity passes (PR-1's leaf-multiset term included)"
        );
        unlink_test_segment(&seg_name);
    }

    /// W3: the exact 2026-11-12 incident shape. Applied desired key
    /// `tx-3c0cc72e`, current desired `tx-9023f427`: the tick must start the
    /// stale timer, alert once at the bound (episode 1), keep the report
    /// re-read due, and clear on adoption of the matching world. A second
    /// mismatched tick must NOT raise a second episode.
    #[test]
    fn placement_stale_incident_keys_alert_once_and_clear_on_adopt() {
        let mut state = test_state(None);
        let tx = fence_tx(&["c1", "c2"]);
        let report = |generation: &str,
                      key: &str,
                      names: &[&str],
                      owners: &[u16],
                      numbers: &[u64]| {
            applied::AppliedGeneration {
                generation: generation.to_string(),
                content_key: key.to_string(),
                desired_world_content_key: Some(key.to_string()),
                slot_order: Some(names.iter().map(|n| (*n).to_string()).collect()),
                owners: Some(owners.to_vec()),
                slot_numbers: Some(numbers.to_vec()),
            }
        };
        state.last_desired_world_key = Some("tx-9023f427".to_string());
        // (1) The incident keys: applied tx-3c0cc72e vs desired tx-9023f427.
        state.applied.adopt(
            report("incident-applied", "tx-3c0cc72e", &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_some(), "key mismatch starts the timer");
        // (2) SAME content key but a DIFFERENT slot map (c2 missing) must NOT
        // read converged — the card §3.2 placement identity.
        state.applied.adopt(
            report("same-key-stale-map", "tx-9023f427", &["c1"], &[0], &[1]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(
            state.placement_stale_since.is_some(),
            "same key + stale slot map must not converge"
        );
        assert!(!state.placement_stale_reported);
        // Force the 30 s bound deterministically (no wall-clock sleep).
        state.placement_stale_since = Some(Instant::now() - Duration::from_secs(31));
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_reported, "the bound raises STALE");
        assert_eq!(state.placement_stale_episodes, 1, "one per episode");
        assert!(state.report_reread_due, "the bound forces a report re-read");
        // A second mismatched tick is still the SAME episode.
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert_eq!(state.placement_stale_episodes, 1, "no duplicate episode");
        // (3) A new desired world (new key) with the matching slot map clears.
        state.last_desired_world_key = Some("tx-9023f427-next".to_string());
        state.applied.adopt(
            report("matching", "tx-9023f427-next", &["c1", "c2"], &[0, 0], &[1, 2]),
            tx.clone(),
            Some(&tx),
        );
        super::refresh_placement_stale(&mut state, Some(&tx));
        assert!(state.placement_stale_since.is_none(), "cleared on adopt");
        assert!(!state.placement_stale_reported);
        assert_eq!(state.placement_stale_episodes, 1, "history is kept");
    }
}

#[cfg(test)]
mod terminal_fence_tests {
    use super::*;

    fn world(circuits: &[&str], rate: u32) -> DataplaneTransaction {
        use lqos_dataplane_types::{DataplaneLeafAqm, DataplaneRatePair};
        DataplaneTransaction {
            generation: format!("gen-{rate}"),
            inner_ops: vec![],
            leaf_ops: circuits
                .iter()
                .map(|id| DataplaneLeafOp::Upsert {
                    circuit_id: (*id).to_string(),
                    parent_node_id: "root".to_string(),
                    download: DataplaneRatePair {
                        commit_kbps: rate,
                        ceil_kbps: rate.saturating_mul(2),
                    },
                    upload: DataplaneRatePair {
                        commit_kbps: rate,
                        ceil_kbps: rate.saturating_mul(2),
                    },
                    aqm: DataplaneLeafAqm::None,
                    admin_up: true,
                })
                .collect(),
            mapping_ops: vec![],
            lpm_delta: vec![],
            steering_vlans: vec![],
            schema_version: None,
            apply_mode: Default::default(),
            circuit_capacity: None,
            blocked_prefixes: Vec::new(),
        }
    }

    /// WP2 STORM TEST: the TERMINAL fence keys on the
    /// STRUCTURAL identity — the same world is HELD, a legitimate STRUCTURAL
    /// change is retried EXACTLY ONCE, and a RATE-ONLY churn is NOT retried
    /// (no storm). A regression to the shaping generation or the rate-inclusive
    /// content key FAILS here.
    #[test]
    fn the_terminal_fence_is_structural_and_does_not_storm() {
        let base = world(&["c1"], 10_000);
        let fence = translate::structural_identity(&base);

        // (i) the SAME world (even a new shape-generation) => HELD (no re-emit).
        assert!(
            terminal_fenced(Some(&fence), &translate::structural_identity(&base)),
            "the same world must stay fenced"
        );

        // (ii) a legitimate STRUCTURAL change (a new circuit) => NOT fenced
        //      (retried exactly once).
        let structural = world(&["c1", "c2"], 10_000);
        assert_ne!(
            translate::structural_identity(&structural),
            fence,
            "a new circuit changes the structural identity"
        );
        assert!(
            !terminal_fenced(Some(&fence), &translate::structural_identity(&structural)),
            "a structural change must not be fenced"
        );

        // (iii) a RATE-ONLY churn => STILL fenced (no storm).
        let rate_only = world(&["c1"], 99_999);
        assert_eq!(
            translate::structural_identity(&rate_only),
            fence,
            "the structural identity ignores rates"
        );
        assert!(
            terminal_fenced(Some(&fence), &translate::structural_identity(&rate_only)),
            "a rate-only churn must stay fenced (no storm)"
        );
    }
}

#[cfg(test)]
mod wp5_seam_state_tests {
    /// WP5: the reconciliation snapshot SERIALIZES the WP5 fields,
    /// so the persisted `seam_state.json` + `lqosd --print-seam-state` are real
    /// (level-independent; the `debug!` emit is compiled out of release and
    /// below the dev default).
    #[test]
    fn seam_state_snapshot_serializes_the_wp5_fields() {
        let snap = super::BridgeConvergenceSnapshot::default();
        let json = serde_json::to_string(&snap).expect("the snapshot serializes");
        for f in [
            "desired_generation",
            "pending",
            "last_reject",
            "applied_generation",
            "applied_provenance",
            "state",
            "written_at_unix",
            "desired_world_content_key",
            "last_removal",
            "placement_stale_age_ms",
            "placement_stale_episodes",
        ] {
            assert!(json.contains(f), "the snapshot JSON must carry `{f}` in: {json}");
        }
    }

    /// `lqos-74t.54` (b): the structural-remove capture round-trips through the
    /// snapshot so a later readout answers suffix-ness from `seam_state.json`.
    #[test]
    fn seam_state_carries_the_structural_remove_capture() {
        let snap = super::BridgeConvergenceSnapshot {
            last_removal: Some(super::RemovalCapture {
                removed: vec!["c2".to_string()],
                slot_table_len: 3,
                slot_order_available: true,
                suffix: false,
                non_suffix: vec!["c2".to_string()],
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&snap).expect("serializes");
        let parsed: super::BridgeConvergenceSnapshot =
            serde_json::from_str(&json).expect("parses");
        let capture = parsed.last_removal.expect("the capture survives");
        assert_eq!(capture.removed, vec!["c2".to_string()]);
        assert_eq!(capture.slot_table_len, 3);
        assert!(capture.slot_order_available);
        assert!(!capture.suffix);
        assert_eq!(capture.non_suffix, vec!["c2".to_string()]);
    }

    /// Issue #1189 (REV-T1): the tick's structural-remove log decision — the
    /// log-ONCE gate AND the info/warn arm choice — driven through the pure
    /// decision, so a regression that logs on every tick, swaps the arms, or
    /// logs an empty capture fails here instead of passing the suite.
    ///
    /// The tick still PUBLISHES the capture every tick (that is the
    /// `state.last_removal = Some(capture)` line, unchanged and unconditional
    /// for a non-empty capture); this test pins only the decision, which is
    /// what used to be untested.
    #[test]
    fn structural_remove_log_decision_logs_once_per_capture() {
        use super::{RemovalLogDecision, removal_log_decision};
        let capture = |removed: &[&str], available: bool, suffix: bool| super::RemovalCapture {
            removed: removed.iter().map(|c| (*c).to_string()).collect(),
            slot_table_len: 3,
            slot_order_available: available,
            suffix,
            non_suffix: Vec::new(),
        };
        // (a) First sighting of an INTERIOR (non-suffix) capture: one WARN.
        let interior = capture(&["c2"], true, false);
        assert_eq!(
            removal_log_decision(&interior, None),
            RemovalLogDecision::RebuildShaped
        );
        // (b) The IDENTICAL capture on the next tick logs nothing.
        assert_eq!(
            removal_log_decision(&interior, Some(&interior)),
            RemovalLogDecision::NoLog
        );
        // (c) A CHANGED capture logs again.
        let changed = capture(&["c1", "c2"], true, false);
        assert_eq!(
            removal_log_decision(&changed, Some(&interior)),
            RemovalLogDecision::RebuildShaped
        );
        // (d) A single known tail remove is the INFO arm — first sighting or
        // after a different capture.
        let single = capture(&["c3"], true, true);
        assert_eq!(
            removal_log_decision(&single, None),
            RemovalLogDecision::SingleTailRemove
        );
        assert_eq!(
            removal_log_decision(&single, Some(&interior)),
            RemovalLogDecision::SingleTailRemove
        );
        // A two-remove tail run is still WARN: a run is not a single remove.
        assert_eq!(
            removal_log_decision(&capture(&["c2", "c3"], true, true), Some(&interior)),
            RemovalLogDecision::RebuildShaped
        );
        // (e) An EMPTY capture logs nothing — and clearing it does not re-log a
        // capture that was already logged.
        assert_eq!(
            removal_log_decision(&super::RemovalCapture::default(), None),
            RemovalLogDecision::NoLog
        );
        assert_eq!(
            removal_log_decision(&capture(&[], true, true), Some(&single)),
            RemovalLogDecision::NoLog
        );
        // (f) REV-C2: with NO slot table the route is unknown, so the decision
        // never claims the forced rebuild.
        let unknown = capture(&["c2"], false, true);
        assert_eq!(
            removal_log_decision(&unknown, None),
            RemovalLogDecision::UnknownWithoutSlotTable
        );
    }

    /// Card (`docs/seam_state_truthfulness_card.md`): `written_at_unix` is
    /// ADDITIVE — a snapshot persisted before the field existed still parses
    /// (defaults to 0).
    #[test]
    fn written_at_unix_is_additive() {
        let mut value =
            serde_json::to_value(super::BridgeConvergenceSnapshot::default()).expect("serializes");
        value
            .as_object_mut()
            .expect("object")
            .remove("written_at_unix");
        let parsed: super::BridgeConvergenceSnapshot =
            serde_json::from_value(value).expect("an older snapshot must parse");
        assert_eq!(parsed.written_at_unix, 0);
    }

    /// Card: the write is ATOMIC (temp + rename) — a concurrent reader NEVER
    /// observes a torn/partial snapshot.
    #[test]
    fn the_atomic_snapshot_write_never_exposes_partial_json() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("seam-state-atomic-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seam_state.json");
        let seed = super::BridgeConvergenceSnapshot::default();
        super::write_snapshot_atomic(&path, &serde_json::to_string(&seed).expect("serializes"));

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let path = path.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let snap = super::BridgeConvergenceSnapshot {
                        written_at_unix: 1,
                        ..Default::default()
                    };
                    let json = serde_json::to_string(&snap).expect("serializes");
                    super::write_snapshot_atomic(&path, &json);
                    std::thread::yield_now();
                }
            })
        };
        for _ in 0..20_000 {
            let raw = std::fs::read_to_string(&path).expect("the snapshot is always readable");
            serde_json::from_str::<super::BridgeConvergenceSnapshot>(&raw)
                .expect("a reader must never see a torn/partial snapshot");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer joins");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card: `written_at_unix >= last_applied_unix` (the file is only as fresh as
    /// the last tick; it can never predate the applied world it describes).
    #[test]
    fn written_at_unix_is_at_least_last_applied_unix() {
        let now = super::now_unix();
        let snap = super::BridgeConvergenceSnapshot {
            last_applied_unix: Some(now.saturating_sub(5)),
            written_at_unix: now,
            ..Default::default()
        };
        assert!(
            snap.written_at_unix >= snap.last_applied_unix.expect("set"),
            "the write stamp must not predate the applied world"
        );
    }

}

#[cfg(test)]
mod r3s3b_routing_tests {
    use super::*;

    /// F3-B §3b (required 4): `REBUILD_REQUIRED` must NOT quarantine
    /// (`held_ops_from_tx` + `HELD_RETRY`) or set `terminal_fence` — the bridge
    /// cold-rebuilds and the broker waits for the post-rebuild report. A
    /// mechanics `REJECTED_STRUCTURAL_OP` still quarantines; every other typed
    /// reject fences. Also pins the wire code → `PublishOutcome` mapping.
    #[test]
    fn rebuild_required_does_not_quarantine_or_fence() {
        let rebuild = super::outcome_disposition(ack_map::PublishOutcome::RebuildRequired);
        assert!(!rebuild.quarantine, "REBUILD_REQUIRED must not quarantine");
        assert!(!rebuild.fence, "REBUILD_REQUIRED must not fence");
        assert!(!rebuild.reject, "REBUILD_REQUIRED is not a reject");

        let structural =
            super::outcome_disposition(ack_map::PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP"));
        assert!(structural.quarantine, "a structural reject quarantines");
        assert!(!structural.fence, "a structural reject does not fence");
        assert!(structural.reject);

        let mechanics =
            super::outcome_disposition(ack_map::PublishOutcome::Rejected("REJECTED_LPM_PREPARE"));
        assert!(!mechanics.quarantine);
        assert!(mechanics.fence, "a mechanics reject fences");
        assert!(mechanics.reject);

        // The wire code (11) maps to the distinct broker outcome (never
        // UNKNOWN_OUTCOME).
        assert_eq!(
            ack_map::classify(lqos_dataplane_types::wire::AckOutcome::RebuildRequired.code()),
            ack_map::PublishOutcome::RebuildRequired
        );
    }
}

#[cfg(test)]
mod wire_name_table_tests {
    use super::*;

    /// S1 (`shared-wire-name-table`): broker routing and rendered names pinned to
    /// literal wire-contract expectations, so a renamed table entry or a re-routed
    /// outcome goes RED here, not only in the producer.
    #[test]
    fn the_broker_renders_every_contract_name() {
        for (code, name) in [
            (1u8, "APPLIED"),
            (2, "REJECTED_INVALID_FRAME"),
            (3, "REJECTED_MALFORMED_JSON"),
            (4, "REJECTED_RESERVED_ROOT"),
            (5, "REJECTED_STRUCTURAL_OP"),
            (6, "REJECTED_LPM_PREPARE"),
            (7, "ATTEMPT_EXHAUSTED"),
            (8, "REJECTED_VERSION_MISMATCH"),
            (9, "REJECTED_BATCH_ENVELOPE"),
            (10, "REJECTED_OBSERVE_MODE"),
            (11, "REBUILD_REQUIRED"),
        ] {
            let routed = match code {
                1 => ack_map::PublishOutcome::Applied,
                7 => ack_map::PublishOutcome::AttemptExhausted,
                10 => ack_map::PublishOutcome::ObserveMode,
                11 => ack_map::PublishOutcome::RebuildRequired,
                _ => ack_map::PublishOutcome::Rejected(name),
            };
            let outcome = ack_map::classify(code);
            assert_eq!(outcome, routed, "code {code} routes to its own class");
            assert_eq!(
                super::reject_reason(&outcome),
                name,
                "code {code} renders the contract name"
            );
        }
        // A code this build cannot decode is broker-local and never borrows a
        // contract name.
        let unknown = ack_map::classify(99);
        assert_eq!(
            unknown,
            ack_map::PublishOutcome::Rejected("UNKNOWN_OUTCOME")
        );
        assert_eq!(super::reject_reason(&unknown), "UNKNOWN_OUTCOME");
    }
}

#[cfg(test)]
mod move_status_tests {
    use super::parse_move_status;

    /// Four-fix item 4: only the named fields cross the boundary, and the last
    /// move's circuit LIST is reported as a count for the page.
    #[test]
    fn parses_the_bridge_status_document() {
        let doc = serde_json::json!({
            "schema": 1,
            "source": "bridge_move_counters",
            "since_unix": 1_700_000_000u64,
            "enabled": true,
            "last": {
                "at_unix": 1_700_000_100u64,
                "reason": "emergency",
                "circuits": ["c1", "c2"],
            },
            "attempted": 3,
            "completed": 2,
            "aborted": {"publish_incomplete": 1},
            "gated": {"no_trigger": 42, "emergency_no_circuit": 2},
        });
        let parsed = parse_move_status(&doc.to_string());
        assert_eq!(parsed["available"], serde_json::json!(true));
        assert_eq!(parsed["source"], "bridge_move_counters");
        assert_eq!(parsed["enabled"], serde_json::json!(true));
        assert_eq!(parsed["since_unix"], serde_json::json!(1_700_000_000u64));
        assert_eq!(parsed["last"]["reason"], "emergency");
        assert_eq!(parsed["last"]["circuits"], serde_json::json!(2));
        assert_eq!(parsed["counters"]["attempted"], serde_json::json!(3));
        assert_eq!(
            parsed["counters"]["aborted"]["publish_incomplete"],
            serde_json::json!(1)
        );
        assert_eq!(
            parsed["counters"]["gated"]["emergency_no_circuit"],
            serde_json::json!(2)
        );
    }

    /// A missing file/schema is explicit `available:false` — never zeros.
    #[test]
    fn an_unknown_schema_or_malformed_document_is_unavailable() {
        for raw in [
            "{not json",
            r#"{"schema": 2, "attempted": 9}"#,
            r#"{"attempted": 9}"#,
        ] {
            let parsed = parse_move_status(raw);
            assert_eq!(parsed["available"], serde_json::json!(false), "{raw}");
            assert!(parsed["counters"].is_null(), "{raw}");
        }
    }

    /// No last move is a supported "since bridge start" state (counters may
    /// still be non-zero from gated passes).
    #[test]
    fn a_fresh_bridge_reports_no_last_move() {
        let parsed = parse_move_status(
            &serde_json::json!({
                "schema": 1,
                "source": "bridge_move_counters",
                "since_unix": 1_700_000_000u64,
                "enabled": true,
                "last": null,
                "attempted": 0,
                "completed": 0,
                "aborted": {},
                "gated": {"no_trigger": 5},
            })
            .to_string(),
        );
        assert_eq!(parsed["available"], serde_json::json!(true));
        assert!(parsed["last"].is_null());
        assert_eq!(parsed["counters"]["gated"]["no_trigger"], serde_json::json!(5));
    }
}

#[cfg(test)]
mod peer_overlay_tests {
    use super::*;
    use super::r3_tests::{report_tx_bytes, slot_order_bytes, state_socket, state_socket_seq};
    use super::seam::{AckFrame, create_full_test_segment, unlink_test_segment};
    use crate::peer_coordination::allocation::PeerActivity;
    use crate::peer_coordination::protocol::{PROTOCOL_VERSION, Snapshot, SnapshotRow};
    use crate::peer_coordination::{
        PeerReservationsTestGuard, peer_reservations_snapshot_for_test, peer_reserved_kbps,
    };
    use lqos_dataplane_types::{DataplaneLeafAqm, DataplaneMappingOp, DataplaneRatePair};
    use lqos_utils::units::DownUpOrder;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pair(commit_kbps: u32, ceil_kbps: u32) -> DataplaneRatePair {
        DataplaneRatePair {
            commit_kbps,
            ceil_kbps,
        }
    }

    fn leaf(
        circuit_id: &str,
        parent: &str,
        download: DataplaneRatePair,
        upload: DataplaneRatePair,
    ) -> DataplaneLeafOp {
        DataplaneLeafOp::Upsert {
            circuit_id: circuit_id.to_string(),
            parent_node_id: parent.to_string(),
            download,
            upload,
            aqm: DataplaneLeafAqm::None,
            admin_up: true,
        }
    }

    fn world_with(leaves: Vec<DataplaneLeafOp>) -> DataplaneTransaction {
        DataplaneTransaction {
            generation: "gen-peer-overlay".to_string(),
            inner_ops: vec![DataplaneInnerOp::Upsert {
                node_id: "site-1".to_string(),
                parent_node_id: "root".to_string(),
                download: pair(50_000, 100_000),
                upload: pair(50_000, 100_000),
            }],
            leaf_ops: leaves,
            mapping_ops: vec![DataplaneMappingOp::Map {
                prefix_len: 32,
                ip: "192.0.2.1".parse().expect("mapping ip"),
                circuit_id: "c1".to_string(),
                device_id: "d1".to_string(),
            }],
            lpm_delta: Vec::new(),
            steering_vlans: vec![10],
            schema_version: Some(2),
            apply_mode: Default::default(),
            circuit_capacity: Some(4096),
            blocked_prefixes: Vec::new(),
        }
    }

    fn local_world() -> DataplaneTransaction {
        world_with(vec![leaf(
            "c1",
            "site-1",
            pair(4_000, 10_000),
            pair(2_000, 10_000),
        )])
    }

    fn cached_base(tx: &DataplaneTransaction) -> Arc<CachedArtifact> {
        Arc::new(CachedArtifact {
            content_key: translate::content_key(tx),
            tx: tx.clone(),
        })
    }

    fn row(circuit_id: &str, down_kbps: u64, up_kbps: u64) -> SnapshotRow {
        SnapshotRow {
            circuit_id: circuit_id.to_string(),
            down_kbps,
            up_kbps,
        }
    }

    fn peer(ip: &str) -> IpAddr {
        ip.parse().expect("test peer ip")
    }

    fn activate_rows(
        activity: &PeerActivity,
        peer_ip: IpAddr,
        session_id: u64,
        rows: Vec<SnapshotRow>,
        now: Instant,
    ) {
        let snapshot = Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip: peer_ip,
            boot_id: session_id,
            seq: 1,
            timestamp_ms: 0,
            rows,
        };
        activity
            .apply_report(peer_ip, session_id, &snapshot, now)
            .expect("apply test report");
    }

    fn leaf_pairs(tx: &DataplaneTransaction, circuit_id: &str) -> (DataplaneRatePair, DataplaneRatePair) {
        tx.leaf_ops
            .iter()
            .find_map(|op| match op {
                DataplaneLeafOp::Upsert {
                    circuit_id: id,
                    download,
                    upload,
                    ..
                } if id == circuit_id => Some((*download, *upload)),
                _ => None,
            })
            .expect("leaf present")
    }

    fn report(
        world: &DataplaneTransaction,
        key: &str,
        names: &[&str],
    ) -> applied::AppliedGeneration {
        applied::AppliedGeneration {
            generation: world.generation.clone(),
            content_key: key.to_string(),
            desired_world_content_key: Some(key.to_string()),
            owners: Some(vec![0; names.len()]),
            slot_numbers: Some((1..=names.len() as u64).collect()),
            slot_order: Some(names.iter().map(|name| (*name).to_string()).collect()),
        }
    }

    struct TempArtifact {
        path: PathBuf,
    }

    impl TempArtifact {
        fn write(tx: &DataplaneTransaction) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "lqosd-peer-overlay-{}-{}.json",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, serde_json::to_string(tx).expect("serialize artifact"))
                .expect("write artifact");
            Self { path }
        }
    }

    impl Drop for TempArtifact {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Owned temp directory for a state-report socket; Drop removes it even
    /// when an assertion panics. The name carries pid, nanos, and a counter so
    /// concurrent runs and sibling tests cannot collide.
    struct TempSocketDir {
        path: PathBuf,
    }

    impl TempSocketDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock should be monotonic enough for tests")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "lqosd-peer-{label}-{}-{unique}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create test socket dir");
            Self { path }
        }

        fn path(&self) -> &std::path::Path {
            &self.path
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Owns the real control-segment lock and unlinks `SEGMENT_NAME` before
    /// releasing it, including on a panic (the unlink runs in `Drop::drop`
    /// before the field's mutex guard is dropped).
    struct TestSegmentLock {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl TestSegmentLock {
        fn create(boot_id: [u8; 16]) -> Self {
            let guard = Self {
                _lock: super::test_fixtures::seam_segment_lock(),
            };
            create_full_test_segment(SEGMENT_NAME, boot_id);
            guard
        }
    }

    impl Drop for TestSegmentLock {
        fn drop(&mut self) {
            unlink_test_segment(SEGMENT_NAME);
        }
    }

    /// Bounds `wait_ack` inside ACK-silence tests to milliseconds and restores
    /// the thread-local override on every exit, including panics.
    struct AckTimeoutOverride;

    impl AckTimeoutOverride {
        fn milliseconds(ms: u64) -> Self {
            TEST_ACK_TIMEOUT_MS.with(|cell| cell.set(Some(ms)));
            Self
        }
    }

    impl Drop for AckTimeoutOverride {
        fn drop(&mut self) {
            TEST_ACK_TIMEOUT_MS.with(|cell| cell.set(None));
        }
    }

    #[test]
    fn disabled_and_no_active_peer_paths_borrow_the_base_artifact() {
        let world = local_world();
        let base = cached_base(&world);
        let now = Instant::now();
        let mut cache = EffectiveCache::default();

        let disabled = cache.resolve(Arc::clone(&base), None, now);
        assert!(disabled.capped.is_none());
        assert!(std::ptr::eq(disabled.tx(), &base.tx));
        assert_eq!(disabled.content_key(), base.content_key);
        assert!(Arc::ptr_eq(&disabled.base, &base));

        let activity = PeerActivity::new();
        let no_peers = cache.resolve(Arc::clone(&base), Some(&activity), now);
        assert!(no_peers.capped.is_none());
        assert!(std::ptr::eq(no_peers.tx(), &base.tx));
        assert!(matches!(
            crate::peer_coordination::allocation::apply_peer_caps(&world, |_, _| 0).0,
            Cow::Borrowed(_)
        ));

        // A capped effective artifact is reused while base identity and
        // activity revision are unchanged (no per-poll content-key recompute).
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            now,
        );
        let first = cache.resolve(Arc::clone(&base), Some(&activity), now);
        assert!(first.capped.is_some());
        assert_ne!(first.content_key(), base.content_key);
        let second = cache.resolve(Arc::clone(&base), Some(&activity), now);
        assert!(Arc::ptr_eq(&first, &second));

        // An identical-membership heartbeat refreshes timestamps and session
        // state without changing the revision, so the cached Arc is reused.
        let revision = activity.revision();
        let heartbeat = Snapshot {
            version: PROTOCOL_VERSION,
            sender_ip: peer("192.0.2.10"),
            boot_id: 1,
            seq: 2,
            timestamp_ms: 0,
            rows: Vec::new(),
        };
        activity
            .apply_report(peer("192.0.2.10"), 1, &heartbeat, now)
            .expect("empty heartbeat");
        assert_eq!(activity.revision(), revision);
        let third = cache.resolve(Arc::clone(&base), Some(&activity), now);
        assert!(
            Arc::ptr_eq(&first, &third),
            "a timestamp-only heartbeat reuses the cached effective world"
        );
    }

    #[test]
    fn cap_only_change_emits_a_leaf_upsert_and_preserves_every_other_field() {
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let now = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            now,
        );
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(Arc::clone(&base), Some(&activity), now);
        let effective_tx = effective.tx();
        assert_ne!(effective.content_key(), base.content_key);
        assert_eq!(effective_tx.generation, world.generation);
        assert_eq!(effective_tx.inner_ops, world.inner_ops);
        assert_eq!(effective_tx.mapping_ops, world.mapping_ops);
        assert_eq!(effective_tx.apply_mode, world.apply_mode);
        assert_eq!(effective_tx.circuit_capacity, world.circuit_capacity);
        assert_eq!(effective_tx.steering_vlans, world.steering_vlans);
        assert_eq!(
            leaf_pairs(effective_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000)),
            "P=1 caps both ceilings to 10000/2; operator commits below the cap stay"
        );

        let outcome = translate::semantic_diff(
            effective_tx,
            Some(&world),
            None,
            &[],
            false,
        );
        let delta = outcome.delta.expect("the cap-only change emits a delta");
        assert!(delta.inner_ops.is_empty());
        assert!(delta.mapping_ops.is_empty());
        assert_eq!(delta.leaf_ops.len(), 1);
        match &delta.leaf_ops[0] {
            DataplaneLeafOp::Upsert {
                circuit_id,
                download,
                upload,
                aqm,
                admin_up,
                ..
            } => {
                assert_eq!(circuit_id, "c1");
                assert_eq!(*download, pair(4_000, 5_000));
                assert_eq!(*upload, pair(2_000, 5_000));
                assert_eq!(*aqm, DataplaneLeafAqm::None);
                assert!(*admin_up);
            }
            other => panic!("expected a leaf upsert, got {other:?}"),
        }
    }

    #[test]
    fn peer_expiry_restores_pristine_rates_and_invalidates_the_effective_cache() {
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        let capped = cache.resolve(Arc::clone(&base), Some(&activity), t0);
        assert!(capped.capped.is_some());
        let capped_tx = capped.tx().clone();
        let revision = activity.revision();

        let expired_at = t0 + crate::peer_coordination::allocation::ACTIVITY_HOLD;
        let restored = cache.resolve(Arc::clone(&base), Some(&activity), expired_at);
        assert!(activity.revision() > revision, "maintain pruned the held entry");
        assert!(restored.capped.is_none());
        assert!(std::ptr::eq(restored.tx(), &base.tx));
        assert_eq!(restored.content_key(), base.content_key);

        let outcome = translate::semantic_diff(
            restored.tx(),
            Some(&capped_tx),
            None,
            &[],
            false,
        );
        let delta = outcome.delta.expect("restoring the pristine rates emits a delta");
        assert!(delta.inner_ops.is_empty());
        assert!(delta.mapping_ops.is_empty());
        assert_eq!(delta.leaf_ops.len(), 1);
        match &delta.leaf_ops[0] {
            DataplaneLeafOp::Upsert {
                circuit_id,
                download,
                upload,
                ..
            } => {
                assert_eq!(circuit_id, "c1");
                assert_eq!(*download, pair(4_000, 10_000));
                assert_eq!(*upload, pair(2_000, 10_000));
            }
            other => panic!("expected a leaf upsert, got {other:?}"),
        }
    }

    #[test]
    fn operator_lower_ceiling_and_suspended_pairs_are_unchanged() {
        let world = world_with(vec![
            leaf("cap", "site-1", pair(500, 10_000), pair(500, 10_000)),
            leaf(
                "floor",
                "site-1",
                pair(lqos_dataplane_types::SUSPEND_RATE_KBPS, lqos_dataplane_types::SUSPEND_RATE_KBPS),
                pair(lqos_dataplane_types::SUSPEND_RATE_KBPS, lqos_dataplane_types::SUSPEND_RATE_KBPS),
            ),
            leaf("zero", "site-1", pair(0, 0), pair(0, 0)),
        ]);
        let activity = PeerActivity::new();
        let now = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("cap", 10_000, 10_000), row("floor", 10_000, 10_000), row("zero", 10_000, 10_000)],
            now,
        );
        let mut cache = EffectiveCache::default();
        let base = cached_base(&world);
        let effective = cache.resolve(base, Some(&activity), now);

        assert_eq!(
            leaf_pairs(effective.tx(), "cap"),
            (pair(500, 5_000), pair(500, 5_000)),
            "the operator's lower commit is preserved while the ceiling caps"
        );
        assert_eq!(
            leaf_pairs(effective.tx(), "floor"),
            (
                pair(lqos_dataplane_types::SUSPEND_RATE_KBPS, lqos_dataplane_types::SUSPEND_RATE_KBPS),
                pair(lqos_dataplane_types::SUSPEND_RATE_KBPS, lqos_dataplane_types::SUSPEND_RATE_KBPS),
            )
        );
        assert_eq!(leaf_pairs(effective.tx(), "zero"), (pair(0, 0), pair(0, 0)));

        // Against the floored applied world only the cap leaf differs; the
        // suspended (1024/1024) and zero/zero pairs are exempt from both caps
        // and the suspend floor emits nothing for them.
        let applied = translate::apply_suspend_floor(&world).into_owned();
        let outcome = translate::semantic_diff(effective.tx(), Some(&applied), None, &[], false);
        let delta = outcome.delta.expect("the cap leaf differs");
        assert_eq!(delta.leaf_ops.len(), 1);
        assert!(matches!(
            &delta.leaf_ops[0],
            DataplaneLeafOp::Upsert { circuit_id, .. } if circuit_id == "cap"
        ));
    }

    #[test]
    fn held_projection_uses_the_peer_capped_world_and_stays_a_fixed_point() {
        let mut world = world_with(vec![
            leaf("c1", "site-1", pair(4_000, 10_000), pair(2_000, 10_000)),
            leaf("c3", "newT", pair(1_000, 2_000), pair(1_000, 2_000)),
        ]);
        world.inner_ops.push(DataplaneInnerOp::Upsert {
            node_id: "newT".to_string(),
            parent_node_id: "root".to_string(),
            download: pair(10_000, 20_000),
            upload: pair(10_000, 20_000),
        });
        let mut applied_base = world.clone();
        applied_base
            .inner_ops
            .retain(|op| !matches!(op, DataplaneInnerOp::Upsert { node_id, .. } if node_id == "newT"));
        applied_base
            .leaf_ops
            .retain(|op| !matches!(op, DataplaneLeafOp::Upsert { circuit_id, .. } if circuit_id == "c3"));

        let activity = PeerActivity::new();
        let now = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000), row("c3", 10_000, 10_000)],
            now,
        );
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(cached_base(&world), Some(&activity), now);

        let mut held = BTreeSet::new();
        held.insert(translate::HeldOp::Inner {
            node_id: "newT".to_string(),
        });
        let projected = translate::project_desired(effective.tx(), Some(&applied_base), &held);
        assert!(
            !projected
                .inner_ops
                .iter()
                .any(|op| matches!(op, DataplaneInnerOp::Upsert { node_id, .. } if node_id == "newT")),
            "the held new site is dropped from the projection"
        );
        assert!(
            !projected
                .leaf_ops
                .iter()
                .any(|op| matches!(op, DataplaneLeafOp::Upsert { circuit_id, .. } if circuit_id == "c3")),
            "its dependent new leaf is dropped too"
        );
        assert_eq!(
            leaf_pairs(&projected, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000)),
            "the cap overlay survives the held projection"
        );
        let fixed_point =
            translate::semantic_diff(&projected, Some(&projected), None, &[], false);
        assert!(
            fixed_point.delta.is_none(),
            "diffing the held projection against itself emits nothing"
        );
    }

    #[test]
    fn cap_change_while_pending_does_not_relabel_the_in_flight_ack() {
        let _reservations_guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let mut state = super::test_fixtures::broker_state(None, world.clone());
        let artifact = TempArtifact::write(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        let pending = state
            .pending
            .take()
            .expect("the cap-only world change must emit a pending publish");
        let in_flight_key = pending
            .desired_key
            .clone()
            .expect("the pending carries its frame desired key");
        assert_eq!(
            state.last_desired_world_key.as_deref(),
            Some(in_flight_key.as_str()),
            "the pending captured the effective capped desired key at encode"
        );
        match &pending.current_tx.leaf_ops[0] {
            DataplaneLeafOp::Upsert { download, upload, .. } => {
                assert_eq!(*download, pair(4_000, 5_000));
                assert_eq!(*upload, pair(2_000, 5_000));
            }
            other => panic!("expected capped leaf upsert, got {other:?}"),
        }

        // A second peer joins while the publish is still in flight: the cap moves
        // to 10000/3 = 3333, and the newer desired key is now current.
        activate_rows(
            &activity,
            peer("192.0.2.11"),
            2,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let base_arc = state
            .artifact_cache
            .as_ref()
            .map(|(_, _, cached)| Arc::clone(cached))
            .expect("artifact cache populated");
        let newer = cache.resolve(base_arc, Some(&activity), t0);
        let newer_key = newer.content_key().to_string();
        assert_ne!(newer_key, in_flight_key);
        assert_eq!(
            leaf_pairs(newer.tx(), "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333)),
            "the second peer lowers the effective ceiling to 3333"
        );
        state.last_desired_world_key = Some(newer_key.clone());

        // The ACK folds the pending's captured baseline/key, never the newer cap.
        state.applied.fold_ack_with_desired(
            pending.applied_after_current.clone(),
            pending.desired_key.clone(),
            pending.current_tx.blocked_prefixes.clone(),
        );
        assert_eq!(state.applied.desired_key(), Some(in_flight_key.as_str()));
        assert_ne!(state.applied.desired_key(), Some(newer_key.as_str()));
        let applied_tx = state.applied.tx().expect("folded base tx present");
        assert_eq!(
            leaf_pairs(applied_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000)),
            "the applied belief stays at the in-flight cap, not the newer cap"
        );
    }

    #[test]
    fn adoption_and_restart_restore_the_same_generation_capped_world() {
        let _reservations_guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut original_cache = EffectiveCache::default();
        let original = original_cache.resolve(cached_base(&world), Some(&activity), t0);
        let key = original.content_key().to_string();
        let capped_tx = original.tx().clone();
        assert!(original.capped.is_some());

        // The bridge reports the capped world it applied (same generation/key).
        let mut state = super::test_fixtures::broker_state(None, world.clone());
        state
            .applied
            .fold_ack_with_desired(world.clone(), None, Vec::new());
        state.applied.adopt(
            report(&capped_tx, &key, &["c1"]),
            capped_tx.clone(),
            Some(&capped_tx),
        );
        assert_eq!(state.applied.key(), Some(key.as_str()));

        // A broker restart rebuilds the effective artifact from scratch: the
        // same artifact identity, activity state and time derive the same key.
        let artifact = TempArtifact::write(&world);
        let mut restarted_cache = EffectiveCache::default();
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut restarted_cache);
        assert_eq!(state.last_desired_world_key.as_deref(), Some(key.as_str()));
        assert!(
            state.pending.is_none(),
            "the restart report proves the same-generation capped desired world"
        );
        assert!(
            state.placement_stale_since.is_none(),
            "the capped effective world converges against the restarted report"
        );
        assert_eq!(state.applied.key(), Some(key.as_str()));
    }

    fn cbor_bytes<T: serde::Serialize>(value: &T) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).expect("cbor encode");
        bytes
    }

    fn state_report(
        tx: &DataplaneTransaction,
        content_key: &str,
        desired_world_content_key: &str,
        circuits: &[&str],
    ) -> analytics_ipc::StateReport {
        let owners = vec![0u16; circuits.len()];
        let slot_numbers: Vec<u64> = (1..=circuits.len() as u64).collect();
        analytics_ipc::StateReport {
            generation: tx.generation.clone(),
            report_schema: 1,
            transaction: report_tx_bytes(tx),
            slot_order: slot_order_bytes(circuits),
            content_key: content_key.to_string(),
            desired_world_content_key: desired_world_content_key.to_string(),
            applied_circuit_capacity: None,
            owners: cbor_bytes(&owners),
            slot_numbers: cbor_bytes(&slot_numbers),
            workers: None,
        }
    }

    #[test]
    fn reconcile_from_report_with_uses_the_capped_effective_world() {
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(Arc::clone(&base), Some(&activity), t0);
        assert!(effective.capped.is_some());
        let effective_key = effective.content_key().to_string();
        let capped_tx = effective.tx().clone();
        assert_eq!(
            leaf_pairs(&capped_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000))
        );
        let dir = TempSocketDir::new("reconcile-capped");
        let report = state_report(&capped_tx, &effective_key, "stale-desired-key", &["c1"]);
        let (socket, feeder) = state_socket(dir.path(), analytics_ipc::StateReply::Report(report));
        let mut state = super::test_fixtures::broker_state(None, world);
        state.applied.reset();
        state.socket_path = Some(socket);
        state.last_desired_generation = Some(capped_tx.generation.clone());
        state.last_desired_world_key = Some(effective_key.clone());

        assert!(reconcile_from_report_with(
            &mut state,
            false,
            Some(&effective),
            None,
        ));
        assert_eq!(state.applied.key(), Some(effective_key.as_str()));
        assert_eq!(
            state.applied.desired_key(),
            Some(effective_key.as_str()),
            "converge_to_desired adopts the capped effective world key"
        );
        assert!(!state.applied.diverged());
        let applied_tx = state.applied.tx().expect("applied tx");
        assert_eq!(
            leaf_pairs(applied_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000))
        );
        assert!(placement_identity_check(&state.applied, effective.tx()).is_ok());
        feeder.join().expect("feeder joined");
    }

    #[test]
    fn reconcile_from_report_with_adopts_a_divergent_report_against_effective() {
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(Arc::clone(&base), Some(&activity), t0);
        let effective_key = effective.content_key().to_string();
        let uncapped_key = base.content_key.clone();
        assert_ne!(effective_key, uncapped_key);

        let dir = TempSocketDir::new("reconcile-divergent");
        let report = state_report(&world, &uncapped_key, &uncapped_key, &["c1"]);
        let (socket, feeder) = state_socket(dir.path(), analytics_ipc::StateReply::Report(report));
        let mut state = super::test_fixtures::broker_state(None, world);
        state.applied.fold_ack_with_desired(
            effective.tx().clone(),
            Some(effective_key.clone()),
            Vec::new(),
        );
        state.socket_path = Some(socket);
        state.last_desired_generation = Some(effective.tx().generation.clone());
        state.last_desired_world_key = Some(effective_key.clone());

        assert!(reconcile_from_report_with(
            &mut state,
            false,
            Some(&effective),
            None,
        ));
        assert!(
            state.applied.diverged(),
            "the uncapped report overrides a diverging capped fold"
        );
        assert_eq!(state.applied.key(), Some(uncapped_key.as_str()));
        assert_eq!(
            state.applied.desired_key(),
            Some(uncapped_key.as_str()),
            "a divergent applied op set does not converge to the capped desired key"
        );
        let applied_tx = state.applied.tx().expect("applied tx");
        assert_eq!(
            leaf_pairs(applied_tx, "c1"),
            (pair(4_000, 10_000), pair(2_000, 10_000))
        );
        feeder.join().expect("feeder joined");
    }

    #[test]
    fn adopt_late_from_report_matches_only_the_capped_effective_identity() {
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(Arc::clone(&base), Some(&activity), t0);
        let effective_key = effective.content_key().to_string();
        let capped_tx = effective.tx().clone();
        let uncapped_key = base.content_key.clone();
        assert_ne!(effective_key, uncapped_key);

        let reject_dir = TempSocketDir::new("late-reject");
        let reject_report = state_report(&world, &uncapped_key, &uncapped_key, &["c1"]);
        let (reject_socket, reject_feeder) = state_socket(
            reject_dir.path(),
            analytics_ipc::StateReply::Report(reject_report),
        );
        let mut state = super::test_fixtures::broker_state(None, world);
        state.applied.reset();
        state.socket_path = Some(reject_socket);
        state.last_desired_generation = Some(capped_tx.generation.clone());
        state.last_desired_world_key = Some(effective_key.clone());
        assert!(
            !adopt_late_from_report(
                &mut state,
                Some(&effective),
                &capped_tx.generation,
                Some(&effective_key),
            ),
            "an uncapped/old report does not match the capped desired identity"
        );
        assert!(!state.applied.has_base());
        reject_feeder.join().expect("reject feeder joined");

        let match_dir = TempSocketDir::new("late-match");
        let match_report = state_report(&capped_tx, &effective_key, &effective_key, &["c1"]);
        let (match_socket, match_feeder) = state_socket(
            match_dir.path(),
            analytics_ipc::StateReply::Report(match_report),
        );
        state.socket_path = Some(match_socket);
        assert!(
            adopt_late_from_report(
                &mut state,
                Some(&effective),
                &capped_tx.generation,
                Some(&effective_key),
            ),
            "the matching capped report is a late apply"
        );
        assert_eq!(state.applied.key(), Some(effective_key.as_str()));
        assert_eq!(state.applied.desired_key(), Some(effective_key.as_str()));
        assert!(!state.applied.diverged());
        assert!(state.terminal_fence.is_none());
        let applied_tx = state.applied.tx().expect("applied tx");
        assert_eq!(
            leaf_pairs(applied_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000))
        );
        match_feeder.join().expect("match feeder joined");
    }

    fn assert_correction_converges(
        artifact: &PathBuf,
        state: &mut BrokerState,
        activity: &PeerActivity,
        cache: &mut EffectiveCache,
    ) {
        let pending = state.pending.as_ref().expect("pending correction for the 3,333 cap");
        let correction_generation = pending.generation.clone();
        let newer_key = pending.desired_key.clone().expect("correction carries a desired key");
        state
            .segment
            .as_mut()
            .expect("segment attached")
            .push_test_ack(&AckFrame::new(
                AckOutcome::Applied,
                &correction_generation,
                1,
            ));
        step_with_activity(artifact, state, Some(activity), cache);
        assert!(state.pending.is_none(), "the correction applied cleanly");
        assert_eq!(state.applied.key(), Some(newer_key.as_str()));
        assert_eq!(state.applied.desired_key(), Some(newer_key.as_str()));
        let converged = state.applied.tx().expect("converged applied base");
        assert_eq!(
            leaf_pairs(converged, "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333))
        );
        let pushed_after_convergence = state
            .segment
            .as_ref()
            .expect("segment attached")
            .pushed_frames();
        step_with_activity(artifact, state, Some(activity), cache);
        assert!(
            state.pending.is_none(),
            "no redundant publish after convergence"
        );
        assert_eq!(
            state
                .segment
                .as_ref()
                .expect("segment attached")
                .pushed_frames(),
            pushed_after_convergence,
            "convergence pushes no further frames"
        );
    }

    #[test]
    fn pending_ack_after_second_peer_joins_corrects_and_converges_without_redundant_publish() {
        let _reservations_guard = PeerReservationsTestGuard::new();
        let _segment_lock = TestSegmentLock::create([55u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach test segment");
        let world = local_world();
        let mut state = super::test_fixtures::broker_state(Some(segment), world.clone());
        let artifact = TempArtifact::write(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();

        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        let pending_first = state
            .pending
            .as_ref()
            .expect("the first peer's cap change emits a pending publish");
        let first_generation = pending_first.generation.clone();
        let first_key = pending_first
            .desired_key
            .clone()
            .expect("pending carries the capped frame key");
        assert_eq!(
            leaf_pairs(&pending_first.applied_after_current, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000))
        );

        activate_rows(
            &activity,
            peer("192.0.2.11"),
            2,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let base_arc = state
            .artifact_cache
            .as_ref()
            .map(|(_, _, cached)| Arc::clone(cached))
            .expect("artifact cache populated");
        let newer = cache.resolve(base_arc, Some(&activity), Instant::now());
        let newer_key = newer.content_key().to_string();
        assert_ne!(newer_key, first_key);
        assert_eq!(
            leaf_pairs(newer.tx(), "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333))
        );

        state
            .segment
            .as_mut()
            .expect("segment attached")
            .push_test_ack(&AckFrame::new(AckOutcome::Applied, &first_generation, 1));
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);

        let applied_after_first = state.applied.tx().expect("applied base after ack");
        assert_eq!(
            leaf_pairs(applied_after_first, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000)),
            "the captured 5,000 world is the applied belief"
        );
        assert_eq!(state.applied.desired_key(), Some(first_key.as_str()));
        assert_eq!(state.last_desired_world_key.as_deref(), Some(newer_key.as_str()));
        let correction = state
            .pending
            .as_ref()
            .expect("the 3,333 desired world emits a correction");
        assert_eq!(correction.desired_key.as_deref(), Some(newer_key.as_str()));
        assert_eq!(
            leaf_pairs(&correction.applied_after_current, "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333))
        );
        assert_correction_converges(&artifact.path, &mut state, &activity, &mut cache);
    }

    #[test]
    fn ack_silence_late_adopt_uses_the_pending_identity_across_peer_cap_churn() {
        let _reservations_guard = PeerReservationsTestGuard::new();
        let _ack_timeout = AckTimeoutOverride::milliseconds(1);
        let _segment_lock = TestSegmentLock::create([56u8; 16]);
        let segment = SeamSegment::attach(SEGMENT_NAME).expect("attach test segment");
        let world = local_world();
        let initial_key = translate::content_key(&world);
        let mut state = super::test_fixtures::broker_state(Some(segment), world.clone());
        let artifact = TempArtifact::write(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();

        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        let pending_first = state
            .pending
            .as_ref()
            .expect("the first peer's cap change emits a pending publish");
        let first_generation = pending_first.generation.clone();
        let first_key = pending_first
            .desired_key
            .clone()
            .expect("pending carries the capped frame key");
        let pending_world = pending_first.applied_after_current.clone();
        assert_eq!(
            leaf_pairs(&pending_world, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000))
        );
        assert_eq!(
            translate::content_key(&pending_world),
            first_key,
            "the pending attempt's captured key identifies its capped world"
        );
        assert_eq!(pending_world.generation, first_generation);

        // A second peer joins while the first publish is pending: the live
        // desired world (and its key) moves to the 3,333 cap.
        activate_rows(
            &activity,
            peer("192.0.2.11"),
            2,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let base_arc = state
            .artifact_cache
            .as_ref()
            .map(|(_, _, cached)| Arc::clone(cached))
            .expect("artifact cache populated");
        let newer = cache.resolve(base_arc, Some(&activity), Instant::now());
        let newer_key = newer.content_key().to_string();
        let newer_world = newer.tx().clone();
        assert_ne!(newer_key, first_key);
        assert_eq!(
            leaf_pairs(&newer_world, "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333))
        );

        // First late-adopt probe: a report matching only the NEWER live world
        // must be rejected; the pending attempt stays fail-closed.
        let dir = TempSocketDir::new("ack-silence-peer-churn");
        let newer_report = state_report(&newer_world, &newer_key, &newer_key, &["c1"]);
        let pending_report = state_report(&pending_world, &first_key, &first_key, &["c1"]);
        let (socket, feeder) = state_socket_seq(
            dir.path(),
            vec![
                analytics_ipc::StateReply::Report(newer_report),
                analytics_ipc::StateReply::Report(pending_report),
            ],
        );
        state.socket_path = Some(socket);
        state.report_reread_at = Some(Instant::now() + REPORT_REREAD_PERIOD);
        state
            .pending
            .as_mut()
            .expect("first publish pending")
            .ack_timeouts = ACK_SILENCE_MAX_TIMEOUTS - 1;

        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert!(
            state.pending.is_some(),
            "a report matching only the newer world must not resolve the pending attempt"
        );
        assert_eq!(
            state.applied.key(),
            Some(initial_key.as_str()),
            "the rejected late report did not adopt the newer world"
        );
        assert!(state.terminal_fence.is_none());
        assert_eq!(
            state.last_desired_world_key.as_deref(),
            Some(newer_key.as_str())
        );

        // Second late-adopt probe: the report proving the PENDING attempt's
        // captured identity resolves it despite live desired churn.
        state
            .pending
            .as_mut()
            .expect("pending retained after rejected report")
            .ack_timeouts = ACK_SILENCE_MAX_TIMEOUTS - 1;
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert_eq!(
            state.applied.key(),
            Some(first_key.as_str()),
            "the pending attempt's reported world was adopted late"
        );
        assert_eq!(state.applied.desired_key(), Some(first_key.as_str()));
        assert!(!state.applied.diverged());
        assert!(state.terminal_fence.is_none());
        assert_eq!(
            state.last_desired_world_key.as_deref(),
            Some(newer_key.as_str())
        );
        let applied_tx = state.applied.tx().expect("applied base after late adopt");
        assert_eq!(
            leaf_pairs(applied_tx, "c1"),
            (pair(4_000, 5_000), pair(2_000, 5_000)),
            "late adopt installed the pending attempt's world"
        );
        feeder.join().expect("late-adopt feeder joined");

        // The same step emits the correction for the newer peer cap; ACKing it
        // converges without a redundant follow-up publish.
        let correction = state
            .pending
            .as_ref()
            .expect("the 3,333 desired world emits a correction after late adopt");
        assert_eq!(correction.desired_key.as_deref(), Some(newer_key.as_str()));
        assert_eq!(
            leaf_pairs(&correction.applied_after_current, "c1"),
            (pair(3_333, 3_333), pair(2_000, 3_333))
        );
        state.socket_path = None;
        assert_correction_converges(&artifact.path, &mut state, &activity, &mut cache);
    }

    #[test]
    fn effective_world_carries_expected_reserved_map_and_cache_hit_reuses_it() {
        let _guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let base = cached_base(&world);
        let activity = PeerActivity::new();
        let now = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            now,
        );
        let mut cache = EffectiveCache::default();
        let before = peer_reservations_snapshot_for_test();
        let effective = cache.resolve(Arc::clone(&base), Some(&activity), now);
        let reservations = effective
            .reservations()
            .expect("peer-active effective world carries reservations");
        assert_eq!(reservations.lookup("c1"), DownUpOrder::new(5_000, 5_000));
        assert_eq!(reservations.lookup("missing"), DownUpOrder::zeroed());
        let after = peer_reservations_snapshot_for_test();
        assert!(
            Arc::ptr_eq(&before, &after),
            "resolution (including the preliminary attach path) must not publish the snapshot"
        );
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::zeroed());

        let hit = cache.resolve(Arc::clone(&base), Some(&activity), now);
        assert!(Arc::ptr_eq(&effective, &hit));
        assert!(Arc::ptr_eq(
            reservations,
            hit.reservations()
                .expect("cached effective world keeps its reservations")
        ));
    }

    #[test]
    fn step_publishes_peer_reservations_and_cache_hit_skips_redundant_store() {
        let _guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let mut state = super::test_fixtures::broker_state(None, world.clone());
        let artifact = TempArtifact::write(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();

        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::new(5_000, 5_000));
        assert_eq!(peer_reserved_kbps("missing"), DownUpOrder::zeroed());

        let before = peer_reservations_snapshot_for_test();
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        let after = peer_reservations_snapshot_for_test();
        assert!(
            Arc::ptr_eq(&before, &after),
            "a cache hit must not store the reservation snapshot again"
        );
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::new(5_000, 5_000));

        assert!(activity.maintain(t0 + crate::peer_coordination::allocation::ACTIVITY_HOLD));
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert_eq!(
            peer_reserved_kbps("c1"),
            DownUpOrder::zeroed(),
            "expired peer activity publishes an empty reservation map"
        );
    }

    #[test]
    fn unavailable_desired_clears_after_stale_attach_resolution() {
        let _guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let mut state = super::test_fixtures::broker_state(None, world.clone());
        let artifact = TempArtifact::write(&world);
        let activity = PeerActivity::new();
        let t0 = Instant::now();
        activate_rows(
            &activity,
            peer("192.0.2.10"),
            1,
            vec![row("c1", 10_000, 10_000)],
            t0,
        );
        let mut cache = EffectiveCache::default();
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::new(5_000, 5_000));
        assert!(state.artifact_cache.is_some());

        std::fs::remove_file(&artifact.path).expect("remove artifact for unavailable step");
        step_with_activity(&artifact.path, &mut state, Some(&activity), &mut cache);
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::zeroed());
        let snapshot = peer_reservations_snapshot_for_test();
        assert!(
            (*snapshot).is_none(),
            "an unavailable desired effective world clears the published snapshot"
        );
    }

    #[test]
    fn disabled_peer_coordination_publishes_and_allocates_no_reservations() {
        let _guard = PeerReservationsTestGuard::new();
        let world = local_world();
        let base = cached_base(&world);
        let now = Instant::now();
        let mut cache = EffectiveCache::default();
        let effective = cache.resolve(Arc::clone(&base), None, now);
        assert!(effective.capped.is_none());
        assert!(
            effective.reservations().is_none(),
            "disabled effective worlds allocate no reservation map"
        );

        let mut state = super::test_fixtures::broker_state(None, world.clone());
        let artifact = TempArtifact::write(&world);
        let before = peer_reservations_snapshot_for_test();
        step_with_activity(&artifact.path, &mut state, None, &mut cache);
        let after = peer_reservations_snapshot_for_test();
        assert!(
            Arc::ptr_eq(&before, &after),
            "a disabled step must not store the reservation snapshot"
        );
        assert_eq!(peer_reserved_kbps("c1"), DownUpOrder::zeroed());
    }
}
