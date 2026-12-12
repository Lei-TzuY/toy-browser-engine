//! HTML element subresource loading with SRI and `Integrity-Policy` enforcement.
//!
//! The lower-level integrity module deliberately knows nothing about network
//! dispatch. This layer turns it into the two-phase algorithm element loaders
//! need: reject policy violations before I/O, then verify the returned bytes
//! before script or stylesheet content is consumed.

use crate::cookie_same_site::SameSiteRequestContext;
use crate::document_referrer::DocumentReferrerContext;
use crate::integrity_policy::{IntegrityPolicyDestination, IntegrityPolicyRequestMode};
use crate::integrity_policy_headers::IntegrityPolicyContainer;
use crate::integrity_report_queue::IntegrityReportQueue;
use crate::navigation_network::NavigationNetwork;
use crate::net::{FetchError, FetchRequest, FetchResponse, Method, Origin, Url};
use crate::subresource_integrity_policy::{
    enforce_subresource_integrity, evaluate_subresource_integrity_policy,
    is_ineligible_no_cors_sri, SubresourceIntegrityError,
};

/// Successful HTML subresource fetch metadata.
#[derive(Debug, Clone)]
pub struct HtmlSubresourceIntegrityResult {
    pub response: FetchResponse,
    /// The report-only policy would have rejected this request. Callers that do
    /// not use the reporting-aware helper can still observe the violation bit.
    pub report_only_violation: bool,
}

/// Failure produced by the HTML element integrity-aware loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HtmlSubresourceIntegrityError {
    /// The enforced `Integrity-Policy` rejected the request before transport.
    PolicyBlocked,
    /// Cross-origin SRI metadata requires a CORS-enabled element request.
    CorsRequired,
    /// The network/CORS/referrer/redirect stack rejected the request.
    Network(String),
    /// The final response did not have a successful HTTP status.
    HttpStatus(u16),
    /// The returned bytes did not match the strongest supported SRI digest.
    IntegrityMismatch,
}

impl std::fmt::Display for HtmlSubresourceIntegrityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PolicyBlocked => f.write_str("Integrity-Policy blocked subresource request"),
            Self::CorsRequired => f.write_str("cross-origin SRI requires a CORS-enabled request"),
            Self::Network(message) => write!(f, "subresource fetch failed: {message}"),
            Self::HttpStatus(status) => write!(f, "subresource returned HTTP {status}"),
            Self::IntegrityMismatch => f.write_str("subresource integrity mismatch"),
        }
    }
}

impl std::error::Error for HtmlSubresourceIntegrityError {}

/// Fetch one external `script` or stylesheet `link` using the committed
/// document's policy container and element attributes.
///
/// The policy-only check happens before network dispatch. This is important for
/// `Integrity-Policy`: a blocked request must not become an information leak by
/// issuing the request and discarding the response afterwards. When supported
/// SRI metadata is present on a cross-origin element, the element must opt into
/// CORS before transport; same-origin resources can use the ordinary path.
/// Finally, response bytes are checked before the caller can execute or parse
/// them.
fn ensure_demo_scheme_authority(
    effective_target: &Url,
    referrer: &DocumentReferrerContext,
) -> Result<(), HtmlSubresourceIntegrityError> {
    if effective_target.scheme() == "demo"
        && referrer
            .source()
            .is_none_or(|source| source.scheme() != "demo")
    {
        return Err(HtmlSubresourceIntegrityError::Network(
            "non-demo document cannot load browser-internal demo:// resources".into(),
        ));
    }
    Ok(())
}

pub fn fetch_html_subresource_with_integrity(
    navigation: &NavigationNetwork,
    referrer: &DocumentReferrerContext,
    container: &IntegrityPolicyContainer,
    destination: IntegrityPolicyDestination,
    url: &Url,
    crossorigin: Option<&str>,
    referrerpolicy: Option<&str>,
    integrity_metadata: &str,
) -> Result<HtmlSubresourceIntegrityResult, HtmlSubresourceIntegrityError> {
    let effective_target = navigation.effective_url(url);
    ensure_demo_scheme_authority(&effective_target, referrer)?;
    let same_origin = referrer
        .source()
        .is_some_and(|source| Origin::of(source) == Origin::of(&effective_target));
    let mode = if same_origin {
        IntegrityPolicyRequestMode::SameOrigin
    } else if crossorigin.is_some() {
        IntegrityPolicyRequestMode::Cors
    } else {
        IntegrityPolicyRequestMode::NoCors
    };
    let is_local = !matches!(effective_target.scheme(), "http" | "https");

    let policy = evaluate_subresource_integrity_policy(
        container,
        destination,
        integrity_metadata,
        mode,
        is_local,
    );
    if policy.blocked {
        return Err(HtmlSubresourceIntegrityError::PolicyBlocked);
    }

    let parsed_integrity = crate::fetch_integrity::parse_integrity_metadata(integrity_metadata);

    // SRI on a foreign classic script/stylesheet is only trustworthy after the
    // CORS protocol authorizes the response. Reject before I/O rather than
    // fetching an opaque response and hashing bytes that script could not read.
    if is_ineligible_no_cors_sri(
        !parsed_integrity.is_absent,
        mode == IntegrityPolicyRequestMode::NoCors,
        is_local,
        !same_origin,
    ) {
        return Err(HtmlSubresourceIntegrityError::CorsRequired);
    }

    let same_site = referrer.source().is_some_and(|source| {
        source.scheme() == effective_target.scheme()
            && source.host().eq_ignore_ascii_case(effective_target.host())
    });
    let context = SameSiteRequestContext::new(same_site, false, Method::Get);
    let request = FetchRequest::get(url.clone());
    let response = if crossorigin.is_none() && !parsed_integrity.is_absent && !is_local {
        let Some(source) = referrer.source() else {
            return Err(HtmlSubresourceIntegrityError::CorsRequired);
        };
        let required_origin = Origin::of(source);
        navigation
            .fetch_with_referrer_same_origin_only(
                &request,
                context,
                Some(referrer.subresource_redirect_state(referrerpolicy)),
                &required_origin,
            )
            .map_err(|error| match error {
                FetchError::Blocked(ref reason) if reason.contains("no-cors SRI") => {
                    HtmlSubresourceIntegrityError::CorsRequired
                }
                other => HtmlSubresourceIntegrityError::Network(other.to_string()),
            })?
    } else {
        referrer
            .fetch_subresource_with_cors_credentials(
                navigation,
                &request,
                context,
                referrerpolicy,
                crossorigin,
            )
            .map_err(|error| HtmlSubresourceIntegrityError::Network(error.to_string()))?
    };

    // Defense-in-depth post-response eligibility guard before status checks or SRI hashing.
    let response_local = !matches!(response.url.scheme(), "http" | "https");
    let response_cross_origin = referrer
        .source()
        .is_none_or(|source| Origin::of(source) != Origin::of(&response.url));
    if is_ineligible_no_cors_sri(
        !parsed_integrity.is_absent,
        crossorigin.is_none(),
        response_local,
        response_cross_origin,
    ) {
        return Err(HtmlSubresourceIntegrityError::CorsRequired);
    }

    if !response.ok() {
        return Err(HtmlSubresourceIntegrityError::HttpStatus(response.status));
    }

    let integrity = enforce_subresource_integrity(
        container,
        destination,
        integrity_metadata,
        mode,
        is_local,
        &response.body,
    )
    .map_err(|error| match error {
        SubresourceIntegrityError::PolicyBlocked => HtmlSubresourceIntegrityError::PolicyBlocked,
        SubresourceIntegrityError::IntegrityMismatch => {
            HtmlSubresourceIntegrityError::IntegrityMismatch
        }
    })?;

    Ok(HtmlSubresourceIntegrityResult {
        response,
        report_only_violation: integrity.report_only_violation || policy.report_only_violation,
    })
}

/// Fetch an HTML subresource while materializing any Integrity-Policy
/// violations into the document/session report queue.
///
/// Reporting happens from the same pre-dispatch policy decision used by the
/// loader. Consequently an enforced violation is queued even though transport
/// is never entered, while a report-only violation is queued and loading
/// continues normally. The actual Reporting API delivery mechanism remains
/// decoupled from element loading; this helper only creates pending work.
pub fn fetch_html_subresource_with_integrity_reporting(
    navigation: &NavigationNetwork,
    referrer: &DocumentReferrerContext,
    container: &IntegrityPolicyContainer,
    report_queue: &mut IntegrityReportQueue,
    destination: IntegrityPolicyDestination,
    url: &Url,
    crossorigin: Option<&str>,
    referrerpolicy: Option<&str>,
    integrity_metadata: &str,
) -> Result<HtmlSubresourceIntegrityResult, HtmlSubresourceIntegrityError> {
    let effective_target = navigation.effective_url(url);
    ensure_demo_scheme_authority(&effective_target, referrer)?;
    let same_origin = referrer
        .source()
        .is_some_and(|source| Origin::of(source) == Origin::of(&effective_target));
    let mode = if same_origin {
        IntegrityPolicyRequestMode::SameOrigin
    } else if crossorigin.is_some() {
        IntegrityPolicyRequestMode::Cors
    } else {
        IntegrityPolicyRequestMode::NoCors
    };
    let is_local = !matches!(effective_target.scheme(), "http" | "https");
    let decision = evaluate_subresource_integrity_policy(
        container,
        destination,
        integrity_metadata,
        mode,
        is_local,
    );

    if let Some(document_url) = referrer.source() {
        report_queue.enqueue_decision(
            document_url,
            url,
            destination,
            decision,
            &container.enforced,
            &container.report_only,
        );
    }

    fetch_html_subresource_with_integrity(
        navigation,
        referrer,
        container,
        destination,
        url,
        crossorigin,
        referrerpolicy,
        integrity_metadata,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity_policy::IntegrityPolicy;

    #[test]
    fn request_mode_prefers_same_origin_over_crossorigin_attribute() {
        let container = IntegrityPolicyContainer {
            enforced: IntegrityPolicy::parse("blocked-destinations=(script)"),
            report_only: IntegrityPolicy::default(),
        };
        // This unit merely locks the policy assumption used by the transport
        // helper: valid SRI metadata on a same-origin request satisfies policy.
        let decision = evaluate_subresource_integrity_policy(
            &container,
            IntegrityPolicyDestination::Script,
            "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=",
            IntegrityPolicyRequestMode::SameOrigin,
            false,
        );
        assert!(!decision.blocked);
    }
}
