//! Reporting API endpoint parsing and Integrity-Policy report resolution.
//!
//! `Integrity-Policy` names Reporting API endpoints, while the navigation
//! response's `Reporting-Endpoints` field maps those names to concrete secure
//! destinations. Keeping that mapping separate from policy evaluation avoids
//! turning an unknown or malformed endpoint name into an accidental network
//! destination.

use std::collections::HashSet;
use std::net::IpAddr;

use crate::http_structured_field::{parse_quoted_string, structured_bare_item_len};
use crate::integrity_policy_reporting::IntegrityViolationReport;
use crate::net::{FetchResponse, HeaderMap, Url};

pub const REPORTING_ENDPOINTS_HEADER: &str = "reporting-endpoints";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportingEndpoint {
    pub name: String,
    pub url: Url,
}

/// Response-committed Reporting API endpoint mapping.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReportingEndpoints {
    endpoints: Vec<ReportingEndpoint>,
}

impl ReportingEndpoints {
    /// Parse `Reporting-Endpoints` without a response URL.
    ///
    /// This compatibility entry point accepts only absolute endpoint URLs. Use
    /// [`ReportingEndpoints::from_response`] when processing a real response;
    /// the Reporting API defines endpoint strings as URI-references and resolves
    /// them against that response's URL.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let Some(value) = headers.get(REPORTING_ENDPOINTS_HEADER) else {
            return Self::default();
        };
        Self::parse(&value)
    }

    /// Process `Reporting-Endpoints` in the context of the response that
    /// declared it.
    ///
    /// Relative URI-references are resolved against `response.url`. An
    /// untrustworthy response cannot establish reporting endpoints at all.
    pub fn from_response(response: &FetchResponse) -> Self {
        if !is_potentially_trustworthy(&response.url) {
            return Self::default();
        }
        let Some(value) = response.headers.get(REPORTING_ENDPOINTS_HEADER) else {
            return Self::default();
        };
        Self::parse_with_base(&value, &response.url)
    }

    /// Parse an endpoint dictionary where endpoint values must be absolute.
    pub fn parse(value: &str) -> Self {
        Self::parse_impl(value, None)
    }

    /// Parse an endpoint dictionary and resolve every URI-reference against
    /// `base_url`, matching Reporting API response processing.
    pub fn parse_with_base(value: &str, base_url: &Url) -> Self {
        Self::parse_impl(value, Some(base_url))
    }

    fn parse_impl(value: &str, base_url: Option<&Url>) -> Self {
        let Some(members) = split_dictionary_members(value) else {
            return Self::default();
        };
        let mut names = HashSet::new();
        let mut endpoints = Vec::new();

        for member in members {
            let Some((raw_name, raw_value)) = member.split_once('=') else {
                return Self::default();
            };
            let name = raw_name.trim();
            if !valid_dictionary_key(name) || !names.insert(name.to_string()) {
                return Self::default();
            }

            // Reporting-Endpoints is a Structured Fields dictionary whose
            // member value must be a String. Parameters belong to the member
            // and do not change the endpoint URI-reference, so parse and
            // validate them while intentionally ignoring their values here.
            let Some(url_text) = parse_string_item_with_parameters(raw_value.trim()) else {
                return Self::default();
            };
            let resolved = resolve_uri_reference(&url_text, base_url);
            let Some(url) = resolved else {
                // The dictionary itself was valid, but this member was not a
                // usable URI-reference. Reporting ignores that member only.
                continue;
            };

            // Reporting destinations are network sinks and must be potentially
            // trustworthy. In this engine that means HTTPS, plus loopback HTTP
            // development origins.
            if !is_potentially_trustworthy(&url) {
                continue;
            }
            let url = canonicalize_reporting_url(&url);
            endpoints.push(ReportingEndpoint {
                name: name.to_string(),
                url,
            });
        }

        Self { endpoints }
    }

    pub fn get(&self, name: &str) -> Option<&Url> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.name == name)
            .map(|endpoint| &endpoint.url)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ReportingEndpoint> {
        self.endpoints.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    pub fn len(&self) -> usize {
        self.endpoints.len()
    }
}

/// Integrity violation paired with the concrete Reporting API destination that
/// may receive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedIntegrityViolationReport {
    pub endpoint_name: String,
    pub endpoint_url: Url,
    pub report: IntegrityViolationReport,
}

/// Resolve queued/generated Integrity-Policy reports against the response's
/// Reporting-Endpoints mapping. Reports naming missing, insecure, or malformed
/// endpoints are intentionally dropped from delivery.
pub fn resolve_integrity_violation_reports(
    reports: &[IntegrityViolationReport],
    endpoints: &ReportingEndpoints,
) -> Vec<ResolvedIntegrityViolationReport> {
    reports
        .iter()
        .filter_map(|report| {
            let endpoint_url = endpoints.get(&report.endpoint)?.clone();
            Some(ResolvedIntegrityViolationReport {
                endpoint_name: report.endpoint.clone(),
                endpoint_url,
                report: report.clone(),
            })
        })
        .collect()
}

pub(crate) fn canonicalize_reporting_url(url: &Url) -> Url {
    let mut canonical = url.clone();
    canonical.set_fragment(None);
    if (canonical.scheme() == "https" && canonical.port() == Some(443))
        || (canonical.scheme() == "http" && canonical.port() == Some(80))
    {
        canonical.set_port(None);
    }
    canonical
}

fn resolve_uri_reference(reference: &str, base_url: Option<&Url>) -> Option<Url> {
    if reference.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let resolved = match Url::parse(reference) {
        Ok(url) => Some(url),
        Err(_) if has_scheme_prefix(reference) => None,
        Err(_) => base_url?.join(reference).ok(),
    }?;
    if resolved.host().bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(
                b,
                b'#' | b'/' | b'<' | b'>' | b'?' | b'@' | b'\\' | b'^' | b'|'
            )
    }) || resolved
        .request_target()
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    Some(resolved)
}

fn has_scheme_prefix(reference: &str) -> bool {
    let Some(colon) = reference.find(':') else {
        return false;
    };
    if reference[..colon].contains(['/', '?', '#']) {
        return false;
    }
    let mut chars = reference[..colon].chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn is_potentially_trustworthy(url: &Url) -> bool {
    // A secure scheme without an authority is not a usable Reporting API
    // network endpoint (the custom Url parser also represents opaque forms).
    if url.host().is_empty() {
        return false;
    }
    if url.scheme() == "https" {
        return true;
    }
    if url.scheme() != "http" {
        return false;
    }

    let host = url.host().to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }

    // Only literal IP addresses in the loopback range are trustworthy.
    // A DNS name such as "127.attacker.example" is not an IPv4 loopback
    // address even though its first label begins with "127.".
    let ip_host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&host);
    matches!(ip_host.parse::<IpAddr>(), Ok(address) if address.is_loopback())
}

fn valid_dictionary_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first == '*') {
        return false;
    }
    chars.all(|ch| {
        ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-' | '.' | '*')
    })
}

fn split_dictionary_members(value: &str) -> Option<Vec<&str>> {
    if value.trim().is_empty() {
        return Some(Vec::new());
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quoted = false;
    let mut display_string = false;
    let mut escaped = false;

    for (index, ch) in value.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if !display_string => escaped = true,
                '"' => quoted = false,
                _ => {}
            }
            continue;
        }

        match ch {
            '"' => {
                quoted = true;
                display_string = value[..index].ends_with('%');
            }
            ',' => {
                let member = value[start..index].trim();
                if member.is_empty() {
                    return None;
                }
                out.push(member);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }

    if quoted || escaped {
        return None;
    }
    let tail = value[start..].trim();
    if tail.is_empty() {
        return None;
    }
    out.push(tail);
    Some(out)
}

fn parse_string_item_with_parameters(value: &str) -> Option<String> {
    if !value.starts_with('"') {
        return None;
    }
    let end = structured_bare_item_len(value)?;
    let item = parse_quoted_string(&value[..end])?;
    if !parse_parameters(&value[end..]) {
        return None;
    }
    Some(item)
}

fn parse_parameters(mut value: &str) -> bool {
    let mut names = HashSet::new();
    loop {
        value = value.trim_start_matches([' ', '\t']);
        if value.is_empty() {
            return true;
        }
        let Some(rest) = value.strip_prefix(';') else {
            return false;
        };
        value = rest.trim_start_matches([' ', '\t']);

        let key_end = value
            .find(|ch: char| ch == '=' || ch == ';' || ch == ' ' || ch == '\t')
            .unwrap_or(value.len());
        let key = &value[..key_end];
        if !valid_dictionary_key(key) || !names.insert(key.to_string()) {
            return false;
        }
        value = &value[key_end..];
        value = value.trim_start_matches([' ', '\t']);

        if let Some(rest) = value.strip_prefix('=') {
            value = rest;
            let Some(consumed) = structured_bare_item_len(value) else {
                return false;
            };
            value = &value[consumed..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_dictionary_and_strips_fragments() {
        let endpoints = ReportingEndpoints::parse(
            r#"primary="https://reports.test/a#secret", backup="https://reports.test/b""#,
        );
        assert_eq!(endpoints.len(), 2);
        assert_eq!(
            endpoints.get("primary").unwrap().to_string(),
            "https://reports.test/a"
        );
    }

    #[test]
    fn accepts_structured_field_member_parameters() {
        let endpoints = ReportingEndpoints::parse(
            r#"primary="https://reports.test/a";priority=high;persist=?1;sample=0.5;label="edge", backup="https://reports.test/b";flag"#,
        );
        assert_eq!(endpoints.len(), 2);
        assert_eq!(
            endpoints.get("primary").unwrap().to_string(),
            "https://reports.test/a"
        );

        let modern = ReportingEndpoints::parse(
            r#"primary="https://reports.test/a"; created=@123; label=%"ends\""#,
        );
        assert_eq!(
            modern.get("primary").map(|url| url.to_string()),
            Some("https://reports.test/a".to_owned()),
        );
    }

    #[test]
    fn structured_field_strings_reject_non_ascii_octets() {
        assert!(ReportingEndpoints::parse("default=\"https://reports.test/café\"").is_empty());
        assert!(
            ReportingEndpoints::parse("default=\"https://reports.test/a\";label=\"é\"").is_empty()
        );
    }

    #[test]
    fn structured_field_numeric_parameters_enforce_wire_limits() {
        assert_eq!(
            ReportingEndpoints::parse(
                r#"a="https://reports.test/1";integer=999999999999999;decimal=999999999999.999"#
            )
            .len(),
            1
        );
        assert!(ReportingEndpoints::parse(
            r#"a="https://reports.test/1";integer=9999999999999999"#
        )
        .is_empty());
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";decimal=9999999999999.1"#)
                .is_empty()
        );
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";decimal=1.2345"#).is_empty()
        );
    }

    #[test]
    fn structured_field_binary_parameters_validate_base64_shape() {
        assert_eq!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";digest=:YWJj:;short=:YWI:"#)
                .len(),
            1
        );
        assert_eq!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";digest=:YWI=:"#).len(),
            1
        );
        assert!(ReportingEndpoints::parse(r#"a="https://reports.test/1";digest=:A:"#).is_empty());
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";digest=:Y=WI:"#).is_empty()
        );
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";digest=:YWI==:"#).is_empty()
        );
    }

    #[test]
    fn malformed_structured_field_parameters_fail_closed() {
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";priority="unterminated"#)
                .is_empty()
        );
        assert!(ReportingEndpoints::parse(r#"a="https://reports.test/1";flag;flag=?0"#).is_empty());
        assert!(
            ReportingEndpoints::parse(r#"a="https://reports.test/1";priority=@bad"#).is_empty()
        );
    }

    #[test]
    fn resolves_relative_uri_references_against_response_url() {
        let base = Url::parse("https://example.test/app/page.html?old=1#fragment").unwrap();
        let endpoints = ReportingEndpoints::parse_with_base(
            r#"root="/reports", sibling="../collector?kind=csp#private", cdn="//reports.test/a""#,
            &base,
        );

        assert_eq!(endpoints.len(), 3);
        assert_eq!(
            endpoints.get("root").unwrap().to_string(),
            "https://example.test/reports"
        );
        assert_eq!(
            endpoints.get("sibling").unwrap().to_string(),
            "https://example.test/collector?kind=csp"
        );
        assert_eq!(
            endpoints.get("cdn").unwrap().to_string(),
            "https://reports.test/a"
        );
    }

    #[test]
    fn malformed_absolute_reference_is_not_reinterpreted_as_relative() {
        let base = Url::parse("https://example.test/app/page.html").unwrap();
        let endpoints = ReportingEndpoints::parse_with_base(
            r#"broken="https://reports.test:bad/report", good="/report""#,
            &base,
        );
        assert!(endpoints.get("broken").is_none());
        assert_eq!(
            endpoints.get("good").unwrap().to_string(),
            "https://example.test/report"
        );
    }

    #[test]
    fn ignores_insecure_endpoint_members() {
        let endpoints = ReportingEndpoints::parse(
            r#"secure="https://reports.test/a", insecure="http://reports.test/b""#,
        );
        assert!(endpoints.get("secure").is_some());
        assert!(endpoints.get("insecure").is_none());
    }

    #[test]
    fn allows_potentially_trustworthy_loopback_http() {
        let endpoints = ReportingEndpoints::parse(
            r#"local="http://localhost:8080/report", loopback="http://127.0.0.1/report", insecure="http://example.test/report""#,
        );
        assert!(endpoints.get("local").is_some());
        assert!(endpoints.get("loopback").is_some());
        assert!(endpoints.get("insecure").is_none());
    }

    #[test]
    fn malformed_or_duplicate_dictionary_fails_closed() {
        assert!(ReportingEndpoints::parse(
            r#"a="https://reports.test/1", a="https://reports.test/2""#
        )
        .is_empty());
        assert!(ReportingEndpoints::parse("a=https://reports.test/1").is_empty());
        assert!(ReportingEndpoints::parse(r#"a="https://reports.test/1" trailing"#).is_empty());
    }

    #[test]
    fn quoted_commas_do_not_split_members() {
        let endpoints = ReportingEndpoints::parse(
            r#"a="https://reports.test/path?x=1,2", b="https://reports.test/b""#,
        );
        assert_eq!(endpoints.len(), 2);
        assert_eq!(
            endpoints.get("a").unwrap().to_string(),
            "https://reports.test/path?x=1,2"
        );
    }
}
