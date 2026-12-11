//! Shared capacity-licence grant policy (`LICENSE_SYSTEM_PLAN.md` §3.1).
//!
//! Both verifiers (`lqosd` and `bridge_rs`) authenticate the ed25519 envelope
//! with their own key handling, then pass the decoded grant through [`decide`].
//! Keeping the entitlement rules here means an offline bridge floors exactly
//! what the control plane floors.
//!
//! Signature and key checks are deliberately not here: the bridge embeds an
//! issuer verify key, while lqosd verifies against a runtime key and also binds
//! the grant to its local keypair. Those differences belong at each verifier's
//! protocol boundary; the rules below are shared.

/// The raw [`license_state`](GrantPolicyInput::license_state) value for a free
/// trial (`LtsStatus::FreeTrial` in lqosd).
pub const LICENSE_STATE_FREE_TRIAL: i32 = 2;

/// The normalised grant view both verifiers evaluate.
///
/// Every field is copied or borrowed from the decoded grant except
/// `local_hardware_id` and `now`, which are properties of the verifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrantPolicyInput<'a> {
    /// Absolute expiry of the entitlement; at or past it the grant floors.
    pub grant_expires: i64,
    /// Freshness deadline; absent means no freshness requirement.
    pub refresh_by: Option<i64>,
    /// Hardware IDs the licence is bound to. Empty or absent is legacy.
    pub hardware_ids: Option<&'a [String]>,
    /// The `node_id` the grant was minted with (legacy binding only).
    pub node_id: Option<&'a str>,
    /// The node this verifier is bound to, when it requests a legacy node
    /// binding. `None` keeps today's unbound behaviour.
    pub expected_node_id: Option<&'a str>,
    /// Raw licence state; trial state is [`LICENSE_STATE_FREE_TRIAL`].
    pub license_state: i32,
    /// Trial end for a trial grant.
    pub trial_expiration: i64,
    /// This host's fingerprint id, or `None` when it cannot be derived.
    pub local_hardware_id: Option<&'a str>,
    /// The instant the check is made; injected so deadlines are testable.
    pub now: i64,
}

/// Why a grant that is authentic still reduces the box to the floor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloorReason {
    /// Legacy grant with no hardware binding: `node_id` did not match.
    NodeMismatch,
    /// A trial whose `trial_expiration` has passed.
    TrialExpired,
}

/// The §3.1 verdict for one grant at one instant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrantDecision {
    /// Every check passed; the grant's entitlement applies.
    Licensed,
    /// `grant_expires` has passed, at the instant it did.
    Expired {
        /// The grant's `grant_expires`.
        expires: i64,
    },
    /// `refresh_by` has passed; the grant is unverified, not expired.
    Stale {
        /// The grant's `refresh_by`.
        refresh_by: i64,
    },
    /// A non-empty `hardware_ids` does not contain this host, or this host has
    /// no derivable ID.
    HardwareMismatch,
    /// An authentic grant outranked by a specific floor rule.
    Floor(FloorReason),
}

impl GrantDecision {
    /// Whether the grant's entitlement applies at `now`.
    pub fn is_licensed(self) -> bool {
        matches!(self, Self::Licensed)
    }
}

impl std::fmt::Display for GrantDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Licensed => write!(f, "licensed"),
            Self::Expired { expires } => write!(f, "expired at {expires}"),
            Self::Stale { refresh_by } => write!(f, "refresh deadline {refresh_by} passed"),
            Self::HardwareMismatch => write!(f, "in use on other hardware"),
            Self::Floor(FloorReason::NodeMismatch) => {
                write!(f, "bound to a different node")
            }
            Self::Floor(FloorReason::TrialExpired) => write!(f, "trial expired"),
        }
    }
}

/// Whether a grant with these bindings must consult the host fingerprint.
///
/// An absent or empty `hardware_ids` is a legacy grant: it binds by
/// `lqosd_public_key`/`node_id`, so the fingerprint read (sysfs plus
/// `/etc/machine-id`) is not needed and must not be paid for.
pub fn requires_hardware_binding(hardware_ids: Option<&[String]>) -> bool {
    hardware_ids.is_some_and(|ids| !ids.is_empty())
}

/// Applies the §3.1 entitlement rules, in their documented order.
///
/// `now` is evaluated on every call, so a cached grant's deadlines fire while
/// the process runs. A grant with a non-empty hardware binding is matched
/// against the local fingerprint; an empty or absent binding falls back to the
/// legacy `node_id` check, which only applies when the verifier supplies an
/// `expected_node_id` (otherwise today's unbound behaviour is preserved).
pub fn decide(input: &GrantPolicyInput<'_>) -> GrantDecision {
    if input.grant_expires <= input.now {
        return GrantDecision::Expired {
            expires: input.grant_expires,
        };
    }
    if let Some(refresh_by) = input.refresh_by
        && refresh_by <= input.now
    {
        return GrantDecision::Stale { refresh_by };
    }

    match input.hardware_ids {
        Some(bound) if !bound.is_empty() => {
            let Some(local) = input.local_hardware_id else {
                return GrantDecision::HardwareMismatch;
            };
            if !bound.iter().any(|candidate| candidate == local) {
                return GrantDecision::HardwareMismatch;
            }
        }
        _ => {
            if let Some(expected) = input.expected_node_id
                && input.node_id != Some(expected)
            {
                return GrantDecision::Floor(FloorReason::NodeMismatch);
            }
        }
    }

    if input.license_state == LICENSE_STATE_FREE_TRIAL && input.now > input.trial_expiration {
        return GrantDecision::Floor(FloorReason::TrialExpired);
    }

    GrantDecision::Licensed
}

#[cfg(test)]
mod tests {
    use super::{
        FloorReason, GrantDecision, GrantPolicyInput, LICENSE_STATE_FREE_TRIAL, decide,
        requires_hardware_binding,
    };

    const NOW: i64 = 1_800_000_000;
    const LOCAL_ID: &str = "11111111aaaa";

    fn input<'a>(hardware_ids: Option<&'a [String]>) -> GrantPolicyInput<'a> {
        GrantPolicyInput {
            grant_expires: NOW + 3_600,
            refresh_by: None,
            hardware_ids,
            node_id: Some("node-1"),
            expected_node_id: None,
            license_state: 3,
            trial_expiration: 0,
            local_hardware_id: Some(LOCAL_ID),
            now: NOW,
        }
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn a_grant_past_every_check_is_licensed() {
        assert_eq!(decide(&input(None)), GrantDecision::Licensed);
    }

    #[test]
    fn grant_expires_floors_at_and_after_the_deadline() {
        let mut grant = input(None);
        grant.grant_expires = NOW;
        assert_eq!(
            decide(&grant),
            GrantDecision::Expired { expires: NOW },
            "the verdict carries the deadline it decided on"
        );

        grant.grant_expires = NOW + 1;
        assert_eq!(decide(&grant), GrantDecision::Licensed);

        // The same grant, evaluated later, is expired: deadlines are live.
        grant.now = NOW + 1;
        assert_eq!(decide(&grant), GrantDecision::Expired { expires: NOW + 1 });
    }

    #[test]
    fn absent_refresh_by_has_no_freshness_requirement() {
        let grant = input(None);
        assert_eq!(grant.refresh_by, None);
        assert_eq!(decide(&grant), GrantDecision::Licensed);
    }

    #[test]
    fn refresh_by_is_stale_at_and_after_the_deadline() {
        let mut grant = input(None);
        grant.refresh_by = Some(NOW + 10);
        assert_eq!(decide(&grant), GrantDecision::Licensed);

        grant.now = NOW + 10;
        assert_eq!(
            decide(&grant),
            GrantDecision::Stale {
                refresh_by: NOW + 10
            }
        );

        grant.now = NOW + 11;
        assert_eq!(
            decide(&grant),
            GrantDecision::Stale {
                refresh_by: NOW + 10
            },
            "the verdict carries the deadline, not the instant of the check"
        );
    }

    #[test]
    fn expiry_outranks_staleness() {
        let mut grant = input(None);
        grant.refresh_by = Some(NOW - 1);
        grant.grant_expires = NOW;
        assert_eq!(decide(&grant), GrantDecision::Expired { expires: NOW });
    }

    #[test]
    fn hardware_binding_accepts_the_local_id() {
        let bound = ids(&["22222222bbbb", LOCAL_ID]);
        assert_eq!(decide(&input(Some(&bound))), GrantDecision::Licensed);
    }

    #[test]
    fn hardware_binding_rejects_another_host() {
        let bound = ids(&["22222222bbbb", "33333333cccc"]);
        assert_eq!(
            decide(&input(Some(&bound))),
            GrantDecision::HardwareMismatch
        );
    }

    #[test]
    fn an_unknown_local_id_never_satisfies_a_binding() {
        let bound = ids(&[LOCAL_ID]);
        let mut grant = input(Some(&bound));
        grant.local_hardware_id = None;
        assert_eq!(decide(&grant), GrantDecision::HardwareMismatch);
    }

    #[test]
    fn a_nonmatching_binding_ignores_the_legacy_node_id() {
        // A capacity grant is bound by hardware, not by the legacy node id: a
        // matching node must not rescue a hardware mismatch.
        let bound = ids(&["22222222bbbb"]);
        let mut grant = input(Some(&bound));
        grant.expected_node_id = Some("node-1");
        assert_eq!(decide(&grant), GrantDecision::HardwareMismatch);
    }

    #[test]
    fn absent_or_empty_hardware_ids_use_the_legacy_node_binding() {
        let empty: Vec<String> = Vec::new();
        assert_eq!(decide(&input(Some(&empty))), GrantDecision::Licensed);

        // A verifier that requests a node binding gets the legacy check.
        let mut grant = input(None);
        grant.expected_node_id = Some("node-1");
        assert_eq!(decide(&grant), GrantDecision::Licensed);

        grant.expected_node_id = Some("other-node");
        assert_eq!(
            decide(&grant),
            GrantDecision::Floor(FloorReason::NodeMismatch)
        );
    }

    #[test]
    fn old_grants_without_a_requested_node_binding_stay_licensed() {
        // lqosd has never checked node_id; existing grants must not start
        // flooring because they carry a node_id from an earlier name.
        let mut grant = input(None);
        grant.node_id = Some("renamed-node");
        assert_eq!(decide(&grant), GrantDecision::Licensed);
    }

    #[test]
    fn a_trial_floors_after_its_expiration() {
        let mut grant = input(None);
        grant.license_state = LICENSE_STATE_FREE_TRIAL;
        grant.trial_expiration = NOW;
        assert_eq!(decide(&grant), GrantDecision::Licensed, "not yet past");

        grant.now = NOW + 1;
        assert_eq!(
            decide(&grant),
            GrantDecision::Floor(FloorReason::TrialExpired)
        );
    }

    #[test]
    fn trial_expiration_is_ignored_for_non_trial_states() {
        let mut grant = input(None);
        grant.trial_expiration = NOW - 100;
        assert_eq!(decide(&grant), GrantDecision::Licensed);
    }

    #[test]
    fn free_trial_state_matches_the_wire_value() {
        // LtsStatus::FreeTrial = 2 in lqosd's shared types.
        assert_eq!(LICENSE_STATE_FREE_TRIAL, 2);
    }

    #[test]
    fn decisions_have_stable_reasons() {
        assert_eq!(
            GrantDecision::Expired {
                expires: 1_900_000_000
            }
            .to_string(),
            "expired at 1900000000"
        );
        assert_eq!(
            GrantDecision::Stale {
                refresh_by: 1_800_000_100
            }
            .to_string(),
            "refresh deadline 1800000100 passed"
        );
        assert_eq!(
            GrantDecision::HardwareMismatch.to_string(),
            "in use on other hardware"
        );
        assert_eq!(
            GrantDecision::Floor(FloorReason::NodeMismatch).to_string(),
            "bound to a different node"
        );
        assert_eq!(
            GrantDecision::Floor(FloorReason::TrialExpired).to_string(),
            "trial expired"
        );
        assert!(GrantDecision::Licensed.is_licensed());
        assert!(!GrantDecision::Stale { refresh_by: 1 }.is_licensed());
    }

    #[test]
    fn only_a_non_empty_binding_needs_the_host_fingerprint() {
        assert!(
            !requires_hardware_binding(None),
            "a legacy grant must not probe the host"
        );
        let empty: Vec<String> = Vec::new();
        assert!(
            !requires_hardware_binding(Some(&empty)),
            "an empty binding is legacy too"
        );
        let bound = ids(&[LOCAL_ID]);
        assert!(requires_hardware_binding(Some(&bound)));
    }
}
