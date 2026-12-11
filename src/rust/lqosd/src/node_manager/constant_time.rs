//! The listener's one constant-time secret comparison.
//!
//! Two surfaces on the node manager listen for a secret a caller supplied and
//! compare it against one this daemon holds: the local API key digest
//! (`x-bearer`, [`crate::node_manager::local_api::api_key_auth`]) and the OAuth
//! consent form's CSRF value ([`crate::node_manager::mcp_oauth`]). Both import
//! this module, so the primitive belongs to neither consumer: the API mount is
//! not, and must not become, a dependency of the OAuth surface.

/// Compares two byte strings without early exit.
///
/// Length is not hidden (API-key digests are a fixed 64 hex characters, and the
/// consent form's CSRF value is a fixed-length hex string); content is. Every
/// byte of an equal-length pair is read, so the comparison time does not depend
/// on where the first difference falls.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    /// Length and content are both part of the decision: a short value never
    /// matches a longer one, and two empty values match.
    #[test]
    fn constant_time_eq_matches_normal_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"ab"));
        assert!(constant_time_eq(b"", b""));
        // A difference in the FIRST byte is found as surely as one in the last:
        // the loop reads every byte of an equal-length pair.
        assert!(!constant_time_eq(b"xbc", b"abc"));
    }
}
