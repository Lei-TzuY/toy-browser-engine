//! Reporting payload construction for SRI `Integrity-Policy` violations.
//!
//! The SRI specification queues one `integrity-violation` report for every
//! endpoint named by the policy that actually violated. Enforced and
//! report-only policies are reported independently and differ through the
//! `reportOnly` bit in the report body.

use crate::integrity_policy::{
    IntegrityPolicy, IntegrityPolicyDecision, IntegrityPolicyDestination,
};
use crate::net::Url;

pub const INTEGRITY_VIOLATION_REPORT_TYPE: &str = "integrity-violation";
pub const COEP_VIOLATION_REPORT_TYPE: &str = "coep";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityViolationReportBody {
    pub document_url: String,
    pub blocked_url: String,
    pub destination: String,
    pub report_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityViolationReport {
    pub report_type: &'static str,
    pub endpoint: String,
    pub body: IntegrityViolationReportBody,
}

/// Build Reporting-API work items for one COEP response-policy decision.
///
/// Per the Fetch/HTML COEP reporting specification, `blocked_url` must be the
/// request's initial URL (never the post-redirect response URL) so cross-origin
/// redirect targets, paths, and query parameters cannot leak to the embedder's
/// reporting endpoint.
///
/// The shared queue record keeps the common envelope fields. For reports whose
/// type is `coep`, `body.report_only` encodes the COEP disposition:
/// `false` serializes as `enforce`, and `true` as `reporting`. The delivery
/// serializer emits the COEP-specific `type: "corp"` body shape.
pub fn build_coep_violation_reports(
    document_url: &Url,
    blocked_url: &Url,
    destination: &str,
    enforced_violation: bool,
    report_only_violation: bool,
    enforced_report_to: Option<&str>,
    report_only_report_to: Option<&str>,
) -> Vec<IntegrityViolationReport> {
    let document_url = strip_url_for_report(document_url);
    let blocked_url = strip_url_for_report(blocked_url);
    let mut reports = Vec::new();

    if enforced_violation {
        if let Some(endpoint) = enforced_report_to {
            reports.push(IntegrityViolationReport {
                report_type: COEP_VIOLATION_REPORT_TYPE,
                endpoint: endpoint.to_string(),
                body: IntegrityViolationReportBody {
                    document_url: document_url.clone(),
                    blocked_url: blocked_url.clone(),
                    destination: destination.to_string(),
                    report_only: false,
                },
            });
        }
    }

    if report_only_violation {
        if let Some(endpoint) = report_only_report_to {
            reports.push(IntegrityViolationReport {
                report_type: COEP_VIOLATION_REPORT_TYPE,
                endpoint: endpoint.to_string(),
                body: IntegrityViolationReportBody {
                    document_url,
                    blocked_url,
                    destination: destination.to_string(),
                    report_only: true,
                },
            });
        }
    }

    reports
}

/// Build Reporting-API work items for one Integrity-Policy decision.
///
/// The caller can enqueue these records into a concrete Reporting API later.
/// Keeping queueing separate makes the SRI policy layer deterministic and
/// independently testable while preserving endpoint fan-out and report-only
/// semantics from the specification.
pub fn build_integrity_violation_reports(
    document_url: &Url,
    blocked_url: &Url,
    destination: IntegrityPolicyDestination,
    decision: IntegrityPolicyDecision,
    enforced: &IntegrityPolicy,
    report_only: &IntegrityPolicy,
) -> Vec<IntegrityViolationReport> {
    let document_url = strip_url_for_report(document_url);
    let blocked_url = strip_url_for_report(blocked_url);
    let destination = destination_token(destination).to_string();
    let mut reports = Vec::new();

    if decision.enforced_violation {
        let mut seen = std::collections::HashSet::new();
        reports.extend(
            enforced
                .endpoints
                .iter()
                .filter(|endpoint| seen.insert((*endpoint).as_str()))
                .cloned()
                .map(|endpoint| IntegrityViolationReport {
                    report_type: INTEGRITY_VIOLATION_REPORT_TYPE,
                    endpoint,
                    body: IntegrityViolationReportBody {
                        document_url: document_url.clone(),
                        blocked_url: blocked_url.clone(),
                        destination: destination.clone(),
                        report_only: false,
                    },
                }),
        );
    }

    if decision.report_only_violation {
        let mut seen = std::collections::HashSet::new();
        reports.extend(
            report_only
                .endpoints
                .iter()
                .filter(|endpoint| seen.insert((*endpoint).as_str()))
                .cloned()
                .map(|endpoint| IntegrityViolationReport {
                    report_type: INTEGRITY_VIOLATION_REPORT_TYPE,
                    endpoint,
                    body: IntegrityViolationReportBody {
                        document_url: document_url.clone(),
                        blocked_url: blocked_url.clone(),
                        destination: destination.clone(),
                        report_only: true,
                    },
                }),
        );
    }

    reports
}

fn destination_token(destination: IntegrityPolicyDestination) -> &'static str {
    match destination {
        IntegrityPolicyDestination::Script => "script",
        IntegrityPolicyDestination::Style => "style",
        IntegrityPolicyDestination::Other => "",
    }
}

fn strip_url_for_report(url: &Url) -> String {
    // Reporting API URL serialization is intentionally privacy-preserving.
    // HTTP(S) URLs keep their normal components except the fragment. For any
    // other scheme the standard exposes only the scheme, so local paths or
    // opaque payloads such as file:/data: URLs cannot leak through a report.
    if !matches!(url.scheme(), "http" | "https") {
        return url.scheme().to_string();
    }

    // `Url::parse` already discards authority userinfo, so removing the
    // fragment closes the remaining HTTP(S) redaction boundary represented by
    // this engine's URL type.
    let mut stripped = url.clone();
    stripped.set_fragment(None);
    stripped.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity_policy::{evaluate_integrity_policy, IntegrityPolicyRequestMode};

    #[test]
    fn fans_out_enforced_and_report_only_endpoints_independently() {
        let enforced =
            IntegrityPolicy::parse("blocked-destinations=(script), endpoints=(primary backup)");
        let report_only =
            IntegrityPolicy::parse("blocked-destinations=(script), endpoints=(observe)");
        let decision = evaluate_integrity_policy(
            &enforced,
            &report_only,
            IntegrityPolicyDestination::Script,
            false,
            IntegrityPolicyRequestMode::NoCors,
            false,
        );
        let reports = build_integrity_violation_reports(
            &Url::parse("https://example.test/page#secret").unwrap(),
            &Url::parse("https://cdn.test/app.js#fragment").unwrap(),
            IntegrityPolicyDestination::Script,
            decision,
            &enforced,
            &report_only,
        );

        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].endpoint, "primary");
        assert!(!reports[0].body.report_only);
        assert_eq!(reports[1].endpoint, "backup");
        assert!(!reports[1].body.report_only);
        assert_eq!(reports[2].endpoint, "observe");
        assert!(reports[2].body.report_only);
        assert_eq!(reports[0].report_type, "integrity-violation");
        assert_eq!(reports[0].body.destination, "script");
        assert_eq!(reports[0].body.document_url, "https://example.test/page");
        assert_eq!(reports[0].body.blocked_url, "https://cdn.test/app.js");
    }

    #[test]
    fn builds_enforced_and_report_only_coep_reports_independently() {
        let reports = build_coep_violation_reports(
            &Url::parse("https://page.test/index.html#private").unwrap(),
            &Url::parse("https://cdn.test/app.js#fragment").unwrap(),
            "script",
            true,
            true,
            Some("enforce-endpoint"),
            Some("observe-endpoint"),
        );

        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].report_type, "coep");
        assert_eq!(reports[0].endpoint, "enforce-endpoint");
        assert!(!reports[0].body.report_only);
        assert_eq!(reports[1].endpoint, "observe-endpoint");
        assert!(reports[1].body.report_only);
        assert_eq!(reports[0].body.document_url, "https://page.test/index.html");
        assert_eq!(reports[0].body.blocked_url, "https://cdn.test/app.js");
    }

    #[test]
    fn coep_reports_require_an_endpoint_and_a_real_violation() {
        assert!(build_coep_violation_reports(
            &Url::parse("https://page.test/").unwrap(),
            &Url::parse("https://cdn.test/app.js").unwrap(),
            "script",
            true,
            false,
            None,
            None,
        )
        .is_empty());
        assert!(build_coep_violation_reports(
            &Url::parse("https://page.test/").unwrap(),
            &Url::parse("https://cdn.test/app.js").unwrap(),
            "script",
            false,
            false,
            Some("enforce"),
            Some("observe"),
        )
        .is_empty());
    }

    #[test]
    fn strips_non_http_urls_to_their_scheme() {
        let enforced = IntegrityPolicy::parse("blocked-destinations=(script), endpoints=(primary)");
        let decision = IntegrityPolicyDecision {
            blocked: true,
            enforced_violation: true,
            report_only_violation: false,
        };
        let reports = build_integrity_violation_reports(
            &Url::parse("file:///Users/alice/private/page.html#secret").unwrap(),
            &Url::parse("data:text/javascript,alert(1)#payload").unwrap(),
            IntegrityPolicyDestination::Script,
            decision,
            &enforced,
            &IntegrityPolicy::default(),
        );

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].body.document_url, "file");
        assert_eq!(reports[0].body.blocked_url, "data");
    }

    #[test]
    fn does_not_report_a_non_violation_or_policy_without_endpoints() {
        let empty = IntegrityPolicy::default();
        let reports = build_integrity_violation_reports(
            &Url::parse("https://example.test/").unwrap(),
            &Url::parse("https://example.test/app.js").unwrap(),
            IntegrityPolicyDestination::Script,
            IntegrityPolicyDecision::default(),
            &empty,
            &empty,
        );
        assert!(reports.is_empty());

        let enforced = IntegrityPolicy::parse("blocked-destinations=(script)");
        let decision = IntegrityPolicyDecision {
            blocked: true,
            enforced_violation: true,
            report_only_violation: false,
        };
        let reports = build_integrity_violation_reports(
            &Url::parse("https://example.test/").unwrap(),
            &Url::parse("https://cdn.test/app.js").unwrap(),
            IntegrityPolicyDestination::Script,
            decision,
            &enforced,
            &empty,
        );
        assert!(reports.is_empty());
    }
}
