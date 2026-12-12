//! Shared SRI + Integrity-Policy gate for document-owned subresources.
//!
//! `Integrity-Policy` is a request-time gate while classic Subresource
//! Integrity verifies the response bytes. Keeping both decisions in one helper
//! prevents element loaders from accidentally enforcing only half of the SRI
//! contract.

use crate::fetch_integrity::{parse_integrity_metadata, IntegrityMatch};
use crate::integrity_policy::{
    IntegrityPolicyDecision, IntegrityPolicyDestination, IntegrityPolicyRequestMode,
};
use crate::integrity_policy_headers::IntegrityPolicyContainer;

/// Why a document-owned script/style subresource was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubresourceIntegrityError {
    /// The enforced `Integrity-Policy` rejected the request before its body
    /// could be accepted.
    PolicyBlocked,
    /// Supported integrity metadata was present but the response bytes did not
    /// satisfy the strongest supported hash algorithm in the metadata.
    IntegrityMismatch,
}

/// Successful SRI-policy evaluation metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubresourceIntegrityResult {
    /// A report-only policy would have rejected this request. Callers can use
    /// this to feed a Reporting API implementation without blocking loading.
    pub report_only_violation: bool,
}

/// Return whether a subresource carrying non-absent SRI metadata is ineligible
/// for integrity validation because it is a non-local `no-cors` cross-origin or
/// redirect-tainted request/response.
pub(crate) fn is_ineligible_no_cors_sri(
    has_integrity_metadata: bool,
    is_no_cors: bool,
    is_local: bool,
    cross_origin_or_tainted: bool,
) -> bool {
    has_integrity_metadata && is_no_cors && !is_local && cross_origin_or_tainted
}

/// Evaluate an element subresource against the committed document
/// `Integrity-Policy` and, when applicable, verify its response bytes using SRI.
///
/// The request policy gate runs first. A syntactically valid supported integrity
/// hash only satisfies Integrity-Policy for CORS or same-origin request modes;
/// malformed or unsupported-only metadata therefore cannot bypass policy. Once
/// the request is allowed, SRI verification applies to supported metadata and
/// fails closed on any supplied malformed or unsupported-only metadata with
/// `SubresourceIntegrityError::IntegrityMismatch`. Only absent (empty or
/// `WSP`-only) metadata remains non-verifying; `fetch_integrity::bytes_match_integrity`
/// retains classic Fetch hash agility for syntactically valid unsupported-only metadata.
pub fn enforce_subresource_integrity(
    container: &IntegrityPolicyContainer,
    destination: IntegrityPolicyDestination,
    integrity_metadata: &str,
    mode: IntegrityPolicyRequestMode,
    is_local: bool,
    response_body: &[u8],
) -> Result<SubresourceIntegrityResult, SubresourceIntegrityError> {
    let parsed = parse_integrity_metadata(integrity_metadata);
    let has_supported_metadata = parsed.has_supported_expression();
    let decision = container.evaluate(destination, has_supported_metadata, mode, is_local);

    if decision.blocked {
        return Err(SubresourceIntegrityError::PolicyBlocked);
    }

    match parsed.verify_bytes(response_body) {
        IntegrityMatch::Absent | IntegrityMatch::Matched => Ok(SubresourceIntegrityResult {
            report_only_violation: decision.report_only_violation,
        }),
        IntegrityMatch::Mismatch | IntegrityMatch::Malformed | IntegrityMatch::UnsupportedOnly => {
            Err(SubresourceIntegrityError::IntegrityMismatch)
        }
    }
}

/// Return whether metadata contains at least one syntactically valid integrity
/// expression using an algorithm implemented by this engine.
///
/// Delegates directly to the canonical tokenizer and parser in
/// [`crate::fetch_integrity`] so request-time `Integrity-Policy` gating and
/// response-time SRI verification share identical parsing semantics.
pub fn integrity_metadata_has_supported_expression(metadata: &str) -> bool {
    parse_integrity_metadata(metadata).has_supported_expression()
}

/// Expose the policy-only decision for loaders that need to reject before they
/// dispatch network I/O while still using the same supported-metadata test as
/// the combined gate.
pub fn evaluate_subresource_integrity_policy(
    container: &IntegrityPolicyContainer,
    destination: IntegrityPolicyDestination,
    integrity_metadata: &str,
    mode: IntegrityPolicyRequestMode,
    is_local: bool,
) -> IntegrityPolicyDecision {
    container.evaluate(
        destination,
        integrity_metadata_has_supported_expression(integrity_metadata),
        mode,
        is_local,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity_policy::IntegrityPolicy;

    fn blocking_container() -> IntegrityPolicyContainer {
        IntegrityPolicyContainer {
            enforced: IntegrityPolicy::parse("blocked-destinations=(script style)"),
            report_only: IntegrityPolicy::default(),
        }
    }

    #[test]
    fn supported_metadata_detection_requires_valid_digest_shape() {
        assert!(!integrity_metadata_has_supported_expression(""));
        assert!(!integrity_metadata_has_supported_expression(
            "sha999-deadbeef"
        ));
        assert!(!integrity_metadata_has_supported_expression(
            "sha256-deadbeef"
        ));
        assert!(!integrity_metadata_has_supported_expression("sha256-%%%%"));
        assert!(!integrity_metadata_has_supported_expression(
            "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=="
        ));
        assert!(integrity_metadata_has_supported_expression(
            "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8="
        ));
        assert!(integrity_metadata_has_supported_expression(
            "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8?foo"
        ));
        assert!(integrity_metadata_has_supported_expression(
            "sha999-x sha512-n7u7Wg8yn5eC4jVvpB2Jz5s2lDJ8GpNNavKp3y1/k2zoNxf7UTGWpM5VSEcXCM1xNMKumbPDV7yrsur8e5t1cA=="
        ));
    }

    #[test]
    fn url_safe_unpadded_digest_shape_is_accepted() {
        assert!(crate::fetch_integrity::decode_sri_base64_digest(
            "Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8",
            32
        )
        .is_some());
        assert!(crate::fetch_integrity::decode_sri_base64_digest(
            "___________________________________________",
            32
        )
        .is_some());
    }

    #[test]
    fn enforced_policy_blocks_missing_metadata() {
        assert_eq!(
            enforce_subresource_integrity(
                &blocking_container(),
                IntegrityPolicyDestination::Script,
                "",
                IntegrityPolicyRequestMode::Cors,
                false,
                b"ok",
            ),
            Err(SubresourceIntegrityError::PolicyBlocked)
        );
    }

    #[test]
    fn malformed_supported_algorithm_metadata_is_still_policy_blocked() {
        assert_eq!(
            enforce_subresource_integrity(
                &blocking_container(),
                IntegrityPolicyDestination::Script,
                "sha256-deadbeef",
                IntegrityPolicyRequestMode::Cors,
                false,
                b"ok",
            ),
            Err(SubresourceIntegrityError::PolicyBlocked)
        );
    }

    #[test]
    fn matching_supported_metadata_satisfies_policy_and_sri() {
        let metadata = "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=";
        assert_eq!(
            enforce_subresource_integrity(
                &blocking_container(),
                IntegrityPolicyDestination::Script,
                metadata,
                IntegrityPolicyRequestMode::Cors,
                false,
                b"ok",
            ),
            Ok(SubresourceIntegrityResult::default())
        );
    }

    #[test]
    fn matching_policy_metadata_still_rejects_wrong_response_bytes() {
        let metadata = "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=";
        assert_eq!(
            enforce_subresource_integrity(
                &blocking_container(),
                IntegrityPolicyDestination::Style,
                metadata,
                IntegrityPolicyRequestMode::SameOrigin,
                false,
                b"tampered",
            ),
            Err(SubresourceIntegrityError::IntegrityMismatch)
        );
    }

    #[test]
    fn unsupported_only_metadata_cannot_bypass_integrity_policy() {
        assert_eq!(
            enforce_subresource_integrity(
                &blocking_container(),
                IntegrityPolicyDestination::Script,
                "sha999-future",
                IntegrityPolicyRequestMode::Cors,
                false,
                b"anything",
            ),
            Err(SubresourceIntegrityError::PolicyBlocked)
        );
    }

    #[test]
    fn local_resources_are_exempt_from_policy_and_do_not_require_metadata() {
        assert!(enforce_subresource_integrity(
            &blocking_container(),
            IntegrityPolicyDestination::Style,
            "",
            IntegrityPolicyRequestMode::SameOrigin,
            true,
            b"body",
        )
        .is_ok());
    }
}
