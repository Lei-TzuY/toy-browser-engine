// ============================================================
//  hsts.rs — HTTP Strict Transport Security policy/cache
// ============================================================

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::rc::Rc;

use crate::eventloop::Clock;
use crate::net::Url;

/// Parsed `Strict-Transport-Security` policy from one valid response header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HstsPolicy {
    pub max_age_seconds: u64,
    pub include_subdomains: bool,
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii()
        && byte > 0x20
        && byte != 0x7f
        && !matches!(
            byte,
            b'(' | b')'
                | b'<'
                | b'>'
                | b'@'
                | b','
                | b';'
                | b':'
                | b'\\'
                | b'"'
                | b'/'
                | b'['
                | b']'
                | b'?'
                | b'='
                | b'{'
                | b'}'
        )
}

fn valid_token(input: &str) -> bool {
    !input.is_empty() && input.bytes().all(is_token_char)
}

fn split_directives(header: &str) -> Option<Vec<&str>> {
    let bytes = header.as_bytes();
    let mut directives = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (index, byte) in bytes.iter().copied().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'"' => in_quotes = false,
                b'\r' | b'\n' | 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f => return None,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_quotes = true,
                b';' => {
                    directives.push(&header[start..index]);
                    start = index + 1;
                }
                b'\r' | b'\n' => return None,
                _ => {}
            }
        }
    }

    if in_quotes || escaped {
        return None;
    }
    directives.push(&header[start..]);
    Some(directives)
}

fn unescape_quoted_string(input: &str) -> Option<String> {
    let inner = input.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let escaped = chars.next()?;
                if escaped == '\r' || escaped == '\n' || escaped.is_control() {
                    return None;
                }
                out.push(escaped);
            }
            '"' | '\r' | '\n' => return None,
            ch if ch.is_control() && ch != '\t' => return None,
            ch => out.push(ch),
        }
    }
    Some(out)
}

fn parse_directive_value(input: &str) -> Option<String> {
    if input.starts_with('"') {
        unescape_quoted_string(input)
    } else if valid_token(input) {
        Some(input.to_string())
    } else {
        None
    }
}

fn trim_http_lws(value: &str) -> &str {
    value.trim_matches(|ch| matches!(ch, ' ' | '\t'))
}

fn parse_delta_seconds_saturating(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut parsed = 0_u64;
    for digit in value.bytes().map(|byte| u64::from(byte - b'0')) {
        parsed = parsed.saturating_mul(10).saturating_add(digit);
    }
    Some(parsed)
}

impl HstsPolicy {
    /// Parse the RFC 6797 directives needed by a user agent.
    ///
    /// `max-age` is mandatory and may be quoted. Directive names are
    /// case-insensitive; syntactically valid unknown extension directives are
    /// ignored. Repeating any directive or including malformed directive
    /// syntax invalidates the whole field, as required by RFC 6797.
    pub fn parse(header: &str) -> Option<HstsPolicy> {
        let mut max_age = None;
        let mut include_subdomains = false;
        let mut saw_include_subdomains = false;
        let mut seen_directives = HashSet::new();

        for raw in split_directives(header)? {
            let directive = trim_http_lws(raw);
            if directive.is_empty() {
                continue;
            }
            let (name, value) = match directive.split_once('=') {
                Some((name, value)) => (trim_http_lws(name), Some(trim_http_lws(value))),
                None => (directive, None),
            };

            if !valid_token(name) {
                return None;
            }
            let parsed_value = match value {
                Some(value) => Some(parse_directive_value(value)?),
                None => None,
            };

            if !seen_directives.insert(name.to_ascii_lowercase()) {
                return None;
            }

            if name.eq_ignore_ascii_case("max-age") {
                if max_age.is_some() {
                    return None;
                }
                let digits = parsed_value.as_deref()?;
                max_age = Some(parse_delta_seconds_saturating(digits)?);
            } else if name.eq_ignore_ascii_case("includesubdomains") {
                if saw_include_subdomains || parsed_value.is_some() {
                    return None;
                }
                saw_include_subdomains = true;
                include_subdomains = true;
            }
        }

        Some(HstsPolicy {
            max_age_seconds: max_age?,
            include_subdomains,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HstsEntry {
    expires_at_ms: u64,
    include_subdomains: bool,
}

/// In-memory Known HSTS Host cache for one browser session/profile.
///
/// Persistence and preload lists are intentionally separate concerns. This
/// cache models policies learned from secure HTTP responses and applies them
/// before a later HTTP load is dispatched.
///
/// **Time-domain contract:** A browser session binds `HstsCache` to its
/// monotonic session [`Clock`] via [`HstsCache::with_clock`] or
/// [`HstsCache::bind_clock`], matching [`crate::cookie::CookieJar`]. Once bound,
/// all expiry checks and insertions evaluate against that single session clock
/// (ignoring per-caller fallback timestamps such as `SystemTime::now()`), so
/// Browser and Broker always agree on expiry and wall-clock jumps cannot
/// extend or premature-expire session policies. Future persistent storage
/// must convert persisted wall-clock deadlines into monotonic deadlines on load.
#[derive(Clone, Default)]
pub struct HstsCache {
    entries: HashMap<String, HstsEntry>,
    clock: Option<Rc<dyn Clock>>,
}

impl fmt::Debug for HstsCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HstsCache")
            .field("entries", &self.entries)
            .field("clock_bound", &self.clock.is_some())
            .finish()
    }
}

impl HstsCache {
    pub fn new() -> HstsCache {
        HstsCache::default()
    }

    /// Create an HSTS cache whose expiry time follows one shared session clock.
    pub fn with_clock(clock: Rc<dyn Clock>) -> HstsCache {
        HstsCache {
            entries: HashMap::new(),
            clock: Some(clock),
        }
    }

    /// Attach or replace the shared session clock without changing cached entries.
    pub fn bind_clock(&mut self, clock: Rc<dyn Clock>) {
        self.clock = Some(clock);
    }

    pub fn has_bound_clock(&self) -> bool {
        self.clock.is_some()
    }

    /// Resolve a caller-provided timestamp into the cache's session clock domain.
    pub fn effective_now_ms(&self, fallback_ms: u64) -> u64 {
        self.clock
            .as_ref()
            .map(|clock| clock.now_ms().max(0.0) as u64)
            .unwrap_or(fallback_ms)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Process one STS response field received for `response_url`.
    ///
    /// RFC 6797 requires insecure responses and IP-literal hosts to be ignored.
    /// A valid zero max-age removes only the congruent host's cached policy.
    pub fn observe_response(&mut self, response_url: &Url, header: &str, now_ms: u64) -> bool {
        let now_ms = self.effective_now_ms(now_ms);
        if response_url.scheme() != "https" {
            return false;
        }
        let Some(host) = canonical_dns_host(response_url.host()) else {
            return false;
        };
        let Some(policy) = HstsPolicy::parse(header) else {
            return false;
        };
        self.purge_expired(now_ms);

        if policy.max_age_seconds == 0 {
            self.entries.remove(&host);
            return true;
        }

        let lifetime_ms = policy.max_age_seconds.saturating_mul(1000);
        self.entries.insert(
            host,
            HstsEntry {
                expires_at_ms: now_ms.saturating_add(lifetime_ms),
                include_subdomains: policy.include_subdomains,
            },
        );
        true
    }

    /// Remove expired learned state.
    pub fn purge_expired(&mut self, now_ms: u64) {
        let now_ms = self.effective_now_ms(now_ms);
        self.entries.retain(|_, entry| entry.expires_at_ms > now_ms);
    }

    /// Whether `host` is a Known HSTS Host at `now_ms`.
    ///
    /// Exact matches apply regardless of `includeSubDomains`; superdomain
    /// matches apply only when that superdomain asserted the directive.
    pub fn is_known_host(&self, host: &str, now_ms: u64) -> bool {
        let now_ms = self.effective_now_ms(now_ms);
        let Some(host) = canonical_dns_host(host) else {
            return false;
        };

        if self
            .entries
            .get(&host)
            .is_some_and(|entry| entry.expires_at_ms > now_ms)
        {
            return true;
        }

        let mut remainder = host.as_str();
        while let Some(dot) = remainder.find('.') {
            remainder = &remainder[dot + 1..];
            if self
                .entries
                .get(remainder)
                .is_some_and(|entry| entry.expires_at_ms > now_ms && entry.include_subdomains)
            {
                return true;
            }
        }
        false
    }

    /// Purge expired entries against the effective clock and upgrade an HTTP URL.
    pub fn upgrade_url_purging(&mut self, url: &Url, now_ms: u64) -> Url {
        let now_ms = self.effective_now_ms(now_ms);
        self.purge_expired(now_ms);
        self.upgrade_url(url, now_ms)
    }

    /// Upgrade an HTTP URL according to learned HSTS state.
    ///
    /// Explicit port 80 is rewritten to 443. Any other explicit port is
    /// preserved, and an absent port remains absent.
    pub fn upgrade_url(&self, url: &Url, now_ms: u64) -> Url {
        let now_ms = self.effective_now_ms(now_ms);
        if url.scheme() != "http" || !self.is_known_host(url.host(), now_ms) {
            return url.clone();
        }

        let mut upgraded = url.clone();
        upgraded.set_scheme("https");
        if url.port() == Some(80) {
            upgraded.set_port(Some(443));
        }
        upgraded
    }
}

/// Whether `host` is any IPv4 literal spelling recognized by WHATWG URL parsing.
pub(crate) fn is_whatwg_ipv4_address(host: &str) -> bool {
    whatwg_ipv4_address(host).is_some()
}

/// Parse the legacy IPv4 textual forms accepted by the WHATWG URL host parser.
///
/// The engine's shared URL parser intentionally preserves RFC-3986 host
/// spelling, but web-platform hosts such as `127.1`, `2130706433`,
/// `0x7f000001`, and octal components denote IPv4 addresses rather than DNS
/// names. RFC 6797 forbids applying HSTS policy to IP address literals, so the
/// cache rejects those semantic IPv4 literals centrally across all callers.
fn whatwg_ipv4_address(host: &str) -> Option<Ipv4Addr> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if let Ok(address) = host.parse::<Ipv4Addr>() {
        return Some(address);
    }
    if host.is_empty() {
        return None;
    }

    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }

    fn parse_number(part: &str) -> Option<u64> {
        let (digits, radix) =
            if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                // After a radix prefix, WHATWG's IPv4 number parser treats an
                // empty remainder as zero. The shared empty-digits case below
                // handles both hexadecimal and octal spellings.
                (hex, 16)
            } else if part.len() >= 2 && part.starts_with('0') {
                (&part[1..], 8)
            } else {
                (part, 10)
            };
        if digits.is_empty() {
            return Some(0);
        }
        u64::from_str_radix(digits, radix).ok()
    }

    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        numbers.push(parse_number(part)?);
    }
    for number in &numbers[..numbers.len().saturating_sub(1)] {
        if *number > 255 {
            return None;
        }
    }

    let last_limit = 1u64 << (8 * (5 - numbers.len()));
    if *numbers.last()? >= last_limit {
        return None;
    }

    let mut value = *numbers.last()?;
    for (index, number) in numbers[..numbers.len() - 1].iter().enumerate() {
        value += number << (8 * (3 - index));
    }
    let value = u32::try_from(value).ok()?;
    Some(Ipv4Addr::from(value))
}

/// Canonicalize an ASCII DNS name for HSTS matching.
///
/// RFC 6797 defines Known HSTS Hosts in terms of domain names, not arbitrary
/// URI reg-name strings. The URL layer does not yet implement IDNA, so this
/// cache accepts ordinary ASCII DNS labels (including already-punycoded
/// `xn--...` labels) and deliberately rejects raw non-ASCII names rather than
/// creating a second, incompatible normalization scheme here.
///
/// One terminal root dot is ignored (`example.test.` == `example.test`), while
/// empty interior labels, illegal label characters, leading/trailing hyphens,
/// and DNS length violations are rejected. IP literals remain excluded by
/// HSTS itself.
fn canonical_dns_host(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }

    let ip_candidate = host.trim_start_matches('[').trim_end_matches(']');
    if ip_candidate.parse::<IpAddr>().is_ok() || is_whatwg_ipv4_address(host) {
        return None;
    }

    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 || !host.is_ascii() {
        return None;
    }

    let mut canonical = String::with_capacity(host.len());
    for (index, label) in host.split('.').enumerate() {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return None;
        }
        if index != 0 {
            canonical.push('.');
        }
        canonical.extend(label.chars().map(|ch| ch.to_ascii_lowercase()));
    }
    Some(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(input: &str) -> Url {
        Url::parse(input).unwrap()
    }

    #[test]
    fn parses_standard_directives_and_quoted_age() {
        assert_eq!(
            HstsPolicy::parse("max-age=31536000; includeSubDomains"),
            Some(HstsPolicy {
                max_age_seconds: 31_536_000,
                include_subdomains: true,
            })
        );
        assert_eq!(
            HstsPolicy::parse("MAX-AGE=\"60\"; preload"),
            Some(HstsPolicy {
                max_age_seconds: 60,
                include_subdomains: false,
            })
        );
    }

    #[test]
    fn rejects_malformed_or_duplicated_standard_directives() {
        assert_eq!(HstsPolicy::parse("includeSubDomains"), None);
        assert_eq!(HstsPolicy::parse("max-age=abc"), None);
        assert_eq!(HstsPolicy::parse("max-age=1; max-age=2"), None);
        assert_eq!(
            HstsPolicy::parse("max-age=1; includeSubDomains; includeSubDomains"),
            None
        );
        assert_eq!(HstsPolicy::parse("max-age=1; includeSubDomains=yes"), None);
    }

    #[test]
    fn rejects_duplicate_extension_directives_case_insensitively() {
        assert_eq!(HstsPolicy::parse("max-age=60; preload; preload"), None);
        assert_eq!(HstsPolicy::parse("max-age=60; Foo=1; fOO=2"), None);
        assert_eq!(
            HstsPolicy::parse("max-age=60; preload; other=1"),
            Some(HstsPolicy {
                max_age_seconds: 60,
                include_subdomains: false,
            })
        );
    }

    #[test]
    fn validates_extension_directive_grammar_and_quoted_semicolons() {
        assert_eq!(
            HstsPolicy::parse("max-age=60; future=\"a;b\\\"c\"; flag"),
            Some(HstsPolicy {
                max_age_seconds: 60,
                include_subdomains: false,
            })
        );
        assert_eq!(HstsPolicy::parse("max-age=60; bad name=value"), None);
        assert_eq!(HstsPolicy::parse("max-age=60; future="), None);
        assert_eq!(HstsPolicy::parse("max-age=60; future=two words"), None);
        assert_eq!(HstsPolicy::parse("max-age=60; future=\"unterminated"), None);
        assert_eq!(HstsPolicy::parse("max-age=60; future=\"bad\rvalue\""), None);
    }

    #[test]
    fn secure_response_adds_and_zero_age_removes_policy() {
        let mut cache = HstsCache::new();
        let source = url("https://example.test/");
        assert!(cache.observe_response(&source, "max-age=10", 1_000));
        assert!(cache.is_known_host("example.test", 5_000));
        assert!(cache.observe_response(&source, "max-age=0; includeSubDomains", 6_000));
        assert!(!cache.is_known_host("example.test", 6_000));
    }

    #[test]
    fn insecure_and_ip_literal_sources_are_ignored() {
        let mut cache = HstsCache::new();
        assert!(!cache.observe_response(&url("http://example.test/"), "max-age=10", 0));
        assert!(!cache.observe_response(&url("https://127.0.0.1/"), "max-age=10", 0));
        assert!(!cache.observe_response(&url("https://[::1]/"), "max-age=10", 0));
        assert!(cache.is_empty());
    }

    #[test]
    fn canonicalizes_dns_case_and_one_terminal_root_dot() {
        assert_eq!(
            canonical_dns_host("Example.TEST."),
            Some("example.test".into())
        );
        assert_eq!(
            canonical_dns_host("XN--BCHER-KVA.Example"),
            Some("xn--bcher-kva.example".into())
        );
        assert_eq!(canonical_dns_host("example.test.."), None);
    }

    #[test]
    fn rejects_hosts_that_are_not_valid_ascii_dns_names() {
        assert_eq!(canonical_dns_host("bad..example"), None);
        assert_eq!(canonical_dns_host("-bad.example"), None);
        assert_eq!(canonical_dns_host("bad-.example"), None);
        assert_eq!(canonical_dns_host("bad_name.example"), None);
        assert_eq!(canonical_dns_host("bücher.example"), None);
        assert_eq!(
            canonical_dns_host(&format!("{}.example", "a".repeat(64))),
            None
        );
        assert_eq!(
            canonical_dns_host(&format!("{}.test", "a".repeat(249))),
            None
        );
    }

    #[test]
    fn include_subdomains_matches_only_on_label_boundaries() {
        let mut cache = HstsCache::new();
        assert!(cache.observe_response(
            &url("https://example.test/"),
            "max-age=100; includeSubDomains",
            0,
        ));
        assert!(cache.is_known_host("api.example.test", 1));
        assert!(cache.is_known_host("deep.api.example.test", 1));
        assert!(cache.is_known_host("API.EXAMPLE.TEST.", 1));
        assert!(!cache.is_known_host("notexample.test", 1));
        assert!(!cache.is_known_host("example.test.evil", 1));
        assert!(!cache.is_known_host("bad..api.example.test", 1));
    }

    #[test]
    fn child_policy_does_not_disable_parent_include_subdomains() {
        let mut cache = HstsCache::new();
        cache.observe_response(
            &url("https://example.test/"),
            "max-age=100; includeSubDomains",
            0,
        );
        cache.observe_response(&url("https://api.example.test/"), "max-age=0", 1);
        assert!(cache.is_known_host("api.example.test", 2));
    }

    #[test]
    fn expiry_is_monotonic_and_purgeable() {
        let mut cache = HstsCache::new();
        cache.observe_response(&url("https://example.test/"), "max-age=2", 10_000);
        assert!(cache.is_known_host("example.test", 11_999));
        assert!(!cache.is_known_host("example.test", 12_000));
        cache.purge_expired(12_000);
        assert!(cache.is_empty());
    }

    #[test]
    fn upgrade_preserves_url_and_applies_rfc_port_rules() {
        let mut cache = HstsCache::new();
        cache.observe_response(&url("https://example.test/"), "max-age=100", 0);

        assert_eq!(
            cache
                .upgrade_url(&url("http://example.test/a?q=1#frag"), 1)
                .to_string(),
            "https://example.test/a?q=1#frag"
        );
        assert_eq!(
            cache
                .upgrade_url(&url("http://example.test:80/a"), 1)
                .to_string(),
            "https://example.test:443/a"
        );
        assert_eq!(
            cache
                .upgrade_url(&url("http://example.test:8080/a"), 1)
                .to_string(),
            "https://example.test:8080/a"
        );
        assert_eq!(
            cache
                .upgrade_url(&url("https://example.test/a"), 1)
                .to_string(),
            "https://example.test/a"
        );
    }
    #[test]
    fn directive_grammar_honors_implied_http_lws_only() {
        assert!(HstsPolicy::parse("\tmax-age=60\t;\tincludeSubDomains\t").is_some());
        assert!(HstsPolicy::parse("max-age = 60; ext = \"quoted value\"").is_some());
        assert_eq!(HstsPolicy::parse("max-age=60;\u{00a0}preload"), None);
        assert_eq!(HstsPolicy::parse("max-age=60;preload\u{2003}"), None);
        assert_eq!(HstsPolicy::parse("max-age\u{00a0}=60"), None);
        assert_eq!(HstsPolicy::parse("max-age=\u{00a0}60"), None);
    }

    #[test]
    fn oversized_max_age_keeps_policy_live_at_u64_clock_boundary() {
        let mut cache = HstsCache::new();
        let source = url("https://example.test/");
        assert!(cache.observe_response(
            &source,
            "max-age=18446744073709551616; includeSubDomains",
            1_000,
        ));
        assert!(cache.is_known_host("example.test", u64::MAX - 1));
        assert!(cache.is_known_host("api.example.test", u64::MAX - 1));
    }

    #[test]
    fn oversized_delta_seconds_remains_valid_and_saturates() {
        assert_eq!(
            parse_delta_seconds_saturating("18446744073709551615"),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_delta_seconds_saturating("18446744073709551616"),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_delta_seconds_saturating(&"9".repeat(256)),
            Some(u64::MAX)
        );
        assert_eq!(parse_delta_seconds_saturating(""), None);
        assert_eq!(parse_delta_seconds_saturating("123x"), None);
        assert_eq!(
            HstsPolicy::parse("max-age=18446744073709551616"),
            Some(HstsPolicy {
                max_age_seconds: u64::MAX,
                include_subdomains: false,
            })
        );
    }

    #[test]
    fn whatwg_ipv4_parser_recognizes_legacy_numeric_spellings() {
        for host in [
            "127.0.0.1",
            "127.1",
            "127.0.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "127.1.",
        ] {
            assert_eq!(
                whatwg_ipv4_address(host),
                Some(Ipv4Addr::new(127, 0, 0, 1)),
                "host {host:?}"
            );
        }
        assert_eq!(
            whatwg_ipv4_address("0x0a000001"),
            Some(Ipv4Addr::new(10, 0, 0, 1))
        );
        assert_eq!(whatwg_ipv4_address("0x"), Some(Ipv4Addr::new(0, 0, 0, 0)));
        assert_eq!(whatwg_ipv4_address("example.test"), None);
        assert_eq!(whatwg_ipv4_address("1.2.3.4.5"), None);
        assert_eq!(whatwg_ipv4_address("256.1.1.1"), None);
    }
}
