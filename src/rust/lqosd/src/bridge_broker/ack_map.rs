//! Typed-ack → operator-visible error mapping (E1).
//!
//! Every reject class becomes an urgent issue (dedupe key = the
//! generation, so repeated observation of the same rejected config
//! collapses to one operator-visible item). The ONLY outcome eligible
//! for bounded auto-retry is `ATTEMPT_EXHAUSTED` (its documented
//! semantics are "not applied; retry" — fresh-#12 G5); everything
//! else is terminal for that generation, and the broker refuses to
//! re-emit a terminally-failed generation until the config changes
//! (the retry-storm fence).

use crate::urgent;
use lqos_bus::{UrgentSeverity, UrgentSource};
use lqos_dataplane_types::wire::AckOutcome;
use std::sync::atomic::{AtomicU64, Ordering};

/// C2 churn tripwire counters (cold-path): cumulative APPLIED acks and
/// non-applied (reject/retry) outcomes since process start. The outage
/// monitor diffs them over a window.
static APPLIED_EVENTS: AtomicU64 = AtomicU64::new(0);
static REJECT_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Records one APPLIED ack (a generation reached the bridge).
pub(crate) fn record_applied() {
    APPLIED_EVENTS.fetch_add(1, Ordering::Relaxed);
}

/// `(applied, rejected)` cumulative counters for the churn tripwire.
pub(crate) fn churn_counters() -> (u64, u64) {
    (
        APPLIED_EVENTS.load(Ordering::Relaxed),
        REJECT_EVENTS.load(Ordering::Relaxed),
    )
}

/// The broker-level classification of one ack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishOutcome {
    /// Applied; the acked generation becomes the new baseline.
    Applied,
    /// "Not applied; dataplane unchanged; retry" — the only outcome
    /// eligible for bounded auto-retry.
    AttemptExhausted,
    /// The bridge runs `queue_mode=observe` — surface honestly, never
    /// retry (config change or bridge restart is the operator path).
    ObserveMode,
    /// F3-B §3b: the delta is not delta-expressible (a `StructurallyInvalid`
    /// class) OR an owner-set/span mechanics violation — the bridge takes its
    /// cold, content-keyed REBUILD. The broker must NOT quarantine
    /// (`held_ops_from_tx`), arm `HELD_RETRY`, or set `terminal_fence`; it waits
    /// for the post-rebuild report and re-diffs.
    RebuildRequired,
    /// Every other typed reject: terminal for this generation.
    Rejected(&'static str),
}

/// The ONE name the broker BRANCHES on (quarantine + the stable dedupe
/// identity), taken from the contract crate's table so a rename cannot silently
/// reroute broker behaviour. A `&'static str` const is pattern-usable, which is
/// why this form is used instead of calling `wire_name()` at each site.
pub(crate) const STRUCTURAL_REJECT: &str = AckOutcome::RejectedStructuralOp.wire_name();

/// U1/W1: the broker classifies the SHARED `AckOutcome` vocabulary (one
/// definition with both ends) — never a hand-copied numeric match.
///
/// S1: the operator-visible NAMES are [`AckOutcome::wire_name`] (the contract
/// crate's table, shared with the channel producer), so a producer-side rename
/// cannot leave the broker surfacing a stale label. Every variant is NAMED here
/// — the table supplies the string, but the ROUTING decision stays per-variant,
/// so a new `AckOutcome` variant is a compile error in the broker and cannot
/// default into the fence-and-reject route (a `RebuildRequired`-style
/// must-not-fence outcome would be silently quarantined by a wildcard).
/// `UNKNOWN_OUTCOME` stays broker-local: it names a code this build cannot
/// decode, not a contract outcome.
pub(crate) fn classify(outcome: u8) -> PublishOutcome {
    let Some(outcome) = AckOutcome::from_code(outcome) else {
        return PublishOutcome::Rejected("UNKNOWN_OUTCOME");
    };
    match outcome {
        AckOutcome::Applied => PublishOutcome::Applied,
        AckOutcome::AttemptExhausted => PublishOutcome::AttemptExhausted,
        AckOutcome::RejectedObserveMode => PublishOutcome::ObserveMode,
        AckOutcome::RebuildRequired => PublishOutcome::RebuildRequired,
        AckOutcome::RejectedInvalidFrame
        | AckOutcome::RejectedMalformedJson
        | AckOutcome::RejectedReservedRoot
        | AckOutcome::RejectedStructuralOp
        | AckOutcome::RejectedLpmPrepare
        | AckOutcome::RejectedVersionMismatch
        | AckOutcome::RejectedBatchEnvelope => PublishOutcome::Rejected(outcome.wire_name()),
    }
}

/// The stable dedupe identity for an operator-visible reject.
///
/// A STRUCTURAL reject is a property of the WORLD's structure, not the
/// (rate-churning) shaping generation, so it keys on ONE stable identity:
/// repeated refusals collapse to a single operator item and the apply path can
/// clear it on heal. A REBUILD_REQUIRED is likewise a property of the world
/// (what the bridge must cold-rebuild), so it too keys on ONE stable identity —
/// otherwise the per-generation key accumulates one item per rebuild and the
/// apply path cannot clear them. Every other reject keys on its generation.
pub(crate) fn reject_dedupe_key(outcome: PublishOutcome, generation: &str) -> String {
    match outcome {
        PublishOutcome::Rejected(STRUCTURAL_REJECT) => "bridge-broker:structural".to_string(),
        PublishOutcome::RebuildRequired => "bridge-broker:rebuild".to_string(),
        _ => format!("bridge-broker:{generation}"),
    }
}

/// Surfaces one non-applied outcome as an urgent issue (deduped by
/// generation). APPLIED is not routed here — the actor records it.
///
/// U1/W4: the bridge's TYPED reject detail (reason + identity) is now carried
/// through to the operator copy — the code-only ack was the missing input that
/// cost a whole session.
/// `lqos-zxc.6`: render the ack's declared drops for the operator copy.
/// `ACK_DROPS_UNKNOWN` ⇒ "predicted (unmeasured)" (never a silent 0); a real
/// count ⇒ "N (predicted|observed)".
pub(crate) fn drops_text(
    drops: Option<(lqos_dataplane_types::wire::AckDropsKind, u32)>,
) -> String {
    use lqos_dataplane_types::wire::{ACK_DROPS_UNKNOWN, AckDropsKind};
    drops
        .map(|(kind, packets)| {
            let label = match kind {
                AckDropsKind::Predicted => "predicted",
                AckDropsKind::Observed => "observed",
                AckDropsKind::None => "none",
            };
            if packets == ACK_DROPS_UNKNOWN {
                format!(" drops: {label} (unmeasured)")
            } else {
                format!(" drops: {packets} ({label})")
            }
        })
        .unwrap_or_default()
}

fn describe_reject_reason(
    reason: Option<lqos_dataplane_types::wire::RejectReason>,
) -> &'static str {
    use lqos_dataplane_types::wire::RejectReason;
    match reason {
        Some(RejectReason::MultiAdd) => "multiple circuits added at once",
        Some(RejectReason::MultiMove) => "multiple sites or circuits moved at once",
        Some(RejectReason::MultiRemove) => "multiple circuits removed at once",
        Some(RejectReason::MultiRetire) => "multiple sites retired at once",
        Some(RejectReason::MixedOps) => "mixed adds, moves, and removals in one update",
        Some(RejectReason::RetireWithCircuits) => "site still has active circuits under it",
        Some(RejectReason::SpanChanging) => "move crosses shaper worker cores",
        Some(RejectReason::NewSiteNoAdd) => "new site has no circuits assigned yet",
        Some(RejectReason::NotInPlacementMode) => "shaper placement map is not loaded yet",
        Some(RejectReason::BaselineDeclined) => "full topology reload declined outside rebuild path",
        Some(RejectReason::ShellCreateNonUpsert) => "unexpected site creation payload",
        Some(RejectReason::LpmPrepare) => "IP routing table update could not be prepared",
        Some(RejectReason::MalformedJson) => "topology update could not be parsed",
        Some(RejectReason::InvalidFrame) => "corrupted control message frame",
        Some(RejectReason::ReservedRoot) => "reserved name \"root\" used as a site or circuit ID",
        Some(RejectReason::VersionMismatch) => "topology schema version mismatch",
        Some(RejectReason::BatchEnvelope) => "incomplete multi-part topology update",
        Some(RejectReason::ObserveMode) => "shaper is running in Observe Mode",
        Some(RejectReason::None) | Some(RejectReason::Other) | None => "unspecified reason",
    }
}

pub(crate) fn surface(
    outcome: PublishOutcome,
    generation: &str,
    fence_epoch: u64,
    reason: Option<lqos_dataplane_types::wire::RejectReason>,
    identity: &str,
    drops: Option<(lqos_dataplane_types::wire::AckDropsKind, u32)>,
) {
    let reason_txt = describe_reject_reason(reason);
    let id_txt = if identity.is_empty() {
        String::new()
    } else {
        format!(" ({identity})")
    };
    let drops_txt = drops_text(drops);
    let (code, severity, message) = match outcome {
        PublishOutcome::Applied => return,
        PublishOutcome::AttemptExhausted => (
            "BRIDGE_PUBLISH_ATTEMPT_EXHAUSTED",
            UrgentSeverity::Warning,
            "The shaper was too busy to apply the latest topology update after several tries, so \
             previous shaping rules remain active. LibreQoS will retry automatically; if this \
             continues, check CPU load and the libreqos-bridge log."
                .to_string(),
        ),
        PublishOutcome::ObserveMode => (
            "BRIDGE_PUBLISH_REJECTED_OBSERVE_MODE",
            UrgentSeverity::Warning,
            "The shaper is running in Observe Mode, so shaping updates are not applied. Switch \
             to Shape Mode and restart libreqos-bridge when you are ready to enforce shaping."
                .to_string(),
        ),
        PublishOutcome::Rejected(name) => (
            "BRIDGE_PUBLISH_REJECTED",
            UrgentSeverity::Error,
            if name == STRUCTURAL_REJECT {
                format!(
                    "One topology change could not be applied live yet ({reason_txt}{id_txt}). \
                     That single change is being held while rate updates and all other \
                     subscriber changes continue applying normally — no restart is needed. It \
                     will apply automatically once ready; see the Bridge status page for details."
                )
            } else {
                format!(
                    "The shaper could not apply the latest topology update ({reason_txt}{id_txt}), \
                     so previous shaping rules remain active. Fix the reported issue and the next \
                     topology refresh will apply automatically."
                )
            },
        ),
        PublishOutcome::RebuildRequired => (
            "BRIDGE_REBUILD_REQUIRED",
            UrgentSeverity::Warning,
            format!(
                "A topology change ({reason_txt}{id_txt}) requires rebuilding the shaping tree \
                 across worker cores. The shaper is applying the rebuild automatically; shaping \
                 resumes as soon as the rebuild completes.{}",
                drops_txt
            ),
        ),
    };
    let _ = fence_epoch;
    // A STRUCTURAL reject keys on ONE stable identity (see
    // `reject_dedupe_key`), so repeated refusals collapse to one operator item
    // and the apply path can clear it on heal (`clear_by_identity`).
    REJECT_EVENTS.fetch_add(1, Ordering::Relaxed);
    let dedupe = reject_dedupe_key(outcome, generation);
    urgent::submit(
        UrgentSource::System,
        severity,
        code.to_string(),
        message,
        Some(format!("generation={generation}")),
        Some(dedupe),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_codes_map_to_classes() {
        assert_eq!(classify(1), PublishOutcome::Applied);
        assert_eq!(classify(7), PublishOutcome::AttemptExhausted);
        assert_eq!(classify(10), PublishOutcome::ObserveMode);
        assert!(matches!(
            classify(5),
            PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP")
        ));
        assert!(matches!(
            classify(99),
            PublishOutcome::Rejected("UNKNOWN_OUTCOME")
        ));
    }

    #[test]
    fn only_attempt_exhausted_is_retry_eligible() {
        for code in [2u8, 3, 4, 5, 6, 8, 9, 10, 99] {
            assert_ne!(classify(code), PublishOutcome::AttemptExhausted);
        }
    }

    #[test]
    fn structural_rejects_share_one_stable_dedupe_key() {
        let a = reject_dedupe_key(PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP"), "gen-A");
        let b = reject_dedupe_key(PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP"), "gen-B");
        assert_eq!(a, b, "structural rejects collapse to one identity");
        let c = reject_dedupe_key(PublishOutcome::Rejected("REJECTED_LPM_PREPARE"), "gen-A");
        assert_ne!(a, c, "a non-structural reject keys on its generation");
        assert!(c.contains("gen-A"));
    }

    /// The urgent layer (fresh-#12 required): two structural refusals on
    /// different generations are ONE operator item, and the heal clears it by
    /// `lqos-zxc.6`: the drops render — UNKNOWN ⇒ "predicted (unmeasured)"
    /// (never a silent 0); a real count ⇒ "N (predicted)"; absent ⇒ "".
    #[test]
    fn drops_text_renders_the_declared_source_and_count() {
        use lqos_dataplane_types::wire::{ACK_DROPS_UNKNOWN, AckDropsKind};
        assert_eq!(
            drops_text(Some((AckDropsKind::Predicted, ACK_DROPS_UNKNOWN))),
            " drops: predicted (unmeasured)"
        );
        assert_eq!(
            drops_text(Some((AckDropsKind::Predicted, 42))),
            " drops: 42 (predicted)"
        );
        assert_eq!(
            drops_text(Some((AckDropsKind::Observed, 7))),
            " drops: 7 (observed)"
        );
        assert_eq!(drops_text(None), "");
    }

    /// identity.
    #[test]
    fn structural_urgent_dedupes_and_heals_by_identity() {
        let _guard = crate::urgent::test_lock();
        urgent::clear_by_identity("BRIDGE_PUBLISH_REJECTED", "bridge-broker:structural");
        surface(
            PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP"),
            "gen-A",
            1,
            Some(lqos_dataplane_types::wire::RejectReason::MultiAdd),
            "circuit:c9",
            None,
        );
        surface(
            PublishOutcome::Rejected("REJECTED_STRUCTURAL_OP"),
            "gen-B",
            2,
            Some(lqos_dataplane_types::wire::RejectReason::SpanChanging),
            "site:site-9",
            None,
        );
        let count = || {
            urgent::list()
                .into_iter()
                .filter(|i| i.code == "BRIDGE_PUBLISH_REJECTED")
                .count()
        };
        assert_eq!(count(), 1, "two structural refusals collapse to ONE item");
        let cleared =
            urgent::clear_by_identity("BRIDGE_PUBLISH_REJECTED", "bridge-broker:structural");
        assert_eq!(cleared, 1, "the heal-clear removes it by identity");
        assert_eq!(count(), 0);
    }

    /// The card `docs/bridge_rebuild_alert_clear_card.md`: a REBUILD_REQUIRED
    /// raises ONE stable-identity item (not one per churning generation) and
    /// the apply/heal path clears it by the same identity — the exact mirror of
    /// the structural reject. The oracle: a repeat rebuild makes no 2nd item,
    /// and the heal-clear removes it.
    #[test]
    fn rebuild_required_urgent_dedupes_and_heals_by_identity() {
        let _guard = crate::urgent::test_lock();
        urgent::clear_by_identity("BRIDGE_REBUILD_REQUIRED", "bridge-broker:rebuild");
        surface(PublishOutcome::RebuildRequired, "gen-A", 1, None, "", None);
        surface(PublishOutcome::RebuildRequired, "gen-B", 2, None, "", None);
        let count = || {
            urgent::list()
                .into_iter()
                .filter(|i| i.code == "BRIDGE_REBUILD_REQUIRED")
                .count()
        };
        assert_eq!(
            count(),
            1,
            "two rebuild-required outcomes collapse to ONE stable-identity item"
        );
        let cleared =
            urgent::clear_by_identity("BRIDGE_REBUILD_REQUIRED", "bridge-broker:rebuild");
        assert_eq!(cleared, 1, "the apply/heal-clear removes it by identity");
        assert_eq!(count(), 0);
    }
}
