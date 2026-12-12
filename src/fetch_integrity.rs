//! Subresource Integrity verification for Fetch response bodies.
//!
//! The Fetch layer carries the authored metadata unchanged. This module provides
//! the canonical SRI metadata tokenizer, parser, and verifier shared by both
//! `Integrity-Policy` preflight checks and response-body SRI enforcement.

use sha2::{Digest, Sha256, Sha384, Sha512};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SriAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl SriAlgorithm {
    pub(crate) fn parse(token: &str) -> Option<Self> {
        if token.eq_ignore_ascii_case("sha256") {
            Some(Self::Sha256)
        } else if token.eq_ignore_ascii_case("sha384") {
            Some(Self::Sha384)
        } else if token.eq_ignore_ascii_case("sha512") {
            Some(Self::Sha512)
        } else {
            None
        }
    }

    pub(crate) const fn digest_len_bytes(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    pub(crate) fn digest_bytes(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(bytes).to_vec(),
            Self::Sha384 => Sha384::digest(bytes).to_vec(),
            Self::Sha512 => Sha512::digest(bytes).to_vec(),
        }
    }

    #[cfg(test)]
    fn digest_base64(self, bytes: &[u8]) -> String {
        base64_encode(&self.digest_bytes(bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SriDigest {
    Valid(Vec<u8>),
    /// Token followed valid unmixed Base64 grammar for a known algorithm, but
    /// failed exact digest length or Base64 padding/mod-4 decoding.
    WrongDigestLength,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SriExpression {
    pub(crate) algorithm: SriAlgorithm,
    pub(crate) digest: SriDigest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntegrityMatch {
    Absent,
    Matched,
    Mismatch,
    UnsupportedOnly,
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ParsedIntegrityMetadata {
    pub(crate) is_absent: bool,
    pub(crate) supported: Vec<SriExpression>,
    pub(crate) has_unsupported_algorithm: bool,
    pub(crate) has_malformed_token: bool,
}

impl ParsedIntegrityMetadata {
    /// Whether metadata contains at least one syntactically valid expression
    /// using an algorithm implemented by this engine.
    pub(crate) fn has_supported_expression(&self) -> bool {
        self.supported
            .iter()
            .any(|expr| matches!(expr.digest, SriDigest::Valid(_)))
    }

    /// Verify `bytes` against the strongest supported algorithm present,
    /// distinguishing absent, matched, mismatch, unsupported-only, and malformed
    /// metadata.
    pub(crate) fn verify_bytes(&self, bytes: &[u8]) -> IntegrityMatch {
        if self.is_absent {
            return IntegrityMatch::Absent;
        }
        if let Some(strongest) = self.supported.iter().map(|item| item.algorithm).max() {
            let actual = strongest.digest_bytes(bytes);
            if self.supported.iter().any(|item| {
                item.algorithm == strongest
                    && matches!(&item.digest, SriDigest::Valid(expected) if expected.as_slice() == actual.as_slice())
            }) {
                IntegrityMatch::Matched
            } else {
                IntegrityMatch::Mismatch
            }
        } else if self.has_malformed_token {
            IntegrityMatch::Malformed
        } else {
            IntegrityMatch::UnsupportedOnly
        }
    }
}

/// Decode a standard or URL-safe Base64 SRI digest and verify its exact byte length.
///
/// Mixed standard (`+`/`/`) and URL-safe (`-`/`_`) alphabets inside one token
/// are rejected, as are internal `=` characters or invalid padding lengths.
pub(crate) fn decode_sri_base64_digest(value: &str, expected_len: usize) -> Option<Vec<u8>> {
    if value.is_empty() {
        return None;
    }

    let unpadded = value.trim_end_matches('=');
    let padding = value.len().saturating_sub(unpadded.len());
    if unpadded.is_empty()
        || padding > 2
        || unpadded.contains('=')
        || (padding > 0 && !value.len().is_multiple_of(4))
        || unpadded.len() % 4 == 1
    {
        return None;
    }

    if unpadded.len().saturating_mul(6) / 8 != expected_len {
        return None;
    }

    let has_standard = unpadded.bytes().any(|b| matches!(b, b'+' | b'/'));
    let has_url_safe = unpadded.bytes().any(|b| matches!(b, b'-' | b'_'));
    if has_standard && has_url_safe {
        return None;
    }

    let mut sextets = Vec::with_capacity(unpadded.len());
    for byte in unpadded.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        sextets.push(val);
    }

    let mut out = Vec::with_capacity(expected_len);
    for chunk in sextets.chunks(4) {
        match chunk {
            [a, b, c, d] => {
                out.push((a << 2) | (b >> 4));
                out.push(((b & 0x0f) << 4) | (c >> 2));
                out.push(((c & 0x03) << 6) | d);
            }
            [a, b, c] => {
                out.push((a << 2) | (b >> 4));
                out.push(((b & 0x0f) << 4) | (c >> 2));
            }
            [a, b] => {
                out.push((a << 2) | (b >> 4));
            }
            _ => return None,
        }
    }

    (out.len() == expected_len).then_some(out)
}

fn is_sri_base64_value_syntax(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let unpadded = value.trim_end_matches('=');
    let padding = value.len().saturating_sub(unpadded.len());
    if unpadded.is_empty() || padding > 2 || unpadded.contains('=') {
        return false;
    }
    let has_standard = unpadded.bytes().any(|b| matches!(b, b'+' | b'/'));
    let has_url_safe = unpadded.bytes().any(|b| matches!(b, b'-' | b'_'));
    if has_standard && has_url_safe {
        return false;
    }
    unpadded
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

fn is_valid_unmixed_base64_token(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let unpadded = value.trim_end_matches('=');
    let padding = value.len().saturating_sub(unpadded.len());
    if (padding > 0 && !value.len().is_multiple_of(4)) || unpadded.len() % 4 == 1 {
        return false;
    }
    is_sri_base64_value_syntax(value)
}

/// Canonical SRI metadata tokenizer and parser.
///
/// Per the W3C Subresource Integrity Recommendation (§3.1 ABNF
/// `WSP = %x20 / %x09`), hash expressions are separated strictly by HTTP
/// `WSP` (`' '` or `'\t'`), deliberately rejecting `\n`, `\r`, `\x0c`, and
/// `\x0b` identically across `Integrity-Policy` gating and SRI verification so
/// no parser differential can arise. Expression splitting uses `split_once('-')`
/// so URL-safe Base64 `-` characters inside the digest are never treated as
/// delimiters.
///
/// Syntax-invalid digest tokens (such as non-Base64 characters, mixed
/// standard/URL-safe alphabets, or `>`2 trailing `=` characters) are ignored as
/// non-expressions when another valid hash expression is present, while still
/// failing closed (`IntegrityMatch::Malformed` / `PolicyBlocked`) when no
/// supported expression succeeds. Syntactically valid `base64-value` tokens
/// whose decoded length mismatches a known algorithm still participate in
/// strongest-algorithm precedence (`SriDigest::WrongDigestLength`).
pub(crate) fn parse_integrity_metadata(metadata: &str) -> ParsedIntegrityMetadata {
    let mut parsed = ParsedIntegrityMetadata::default();
    let mut saw_token = false;

    for item in metadata.split([' ', '\t']).filter(|item| !item.is_empty()) {
        saw_token = true;
        let expression = match item.split_once('?') {
            Some((expr, opts)) => {
                if !opts.bytes().all(|b| b.is_ascii_graphic()) {
                    parsed.has_malformed_token = true;
                    continue;
                }
                expr
            }
            None => item,
        };

        let Some((algorithm, digest)) = expression.split_once('-') else {
            parsed.has_malformed_token = true;
            continue;
        };

        if algorithm.is_empty() || !algorithm.bytes().all(|b| b.is_ascii_alphanumeric()) {
            parsed.has_malformed_token = true;
            continue;
        }

        if let Some(alg) = SriAlgorithm::parse(algorithm) {
            match decode_sri_base64_digest(digest, alg.digest_len_bytes()) {
                Some(bytes) => parsed.supported.push(SriExpression {
                    algorithm: alg,
                    digest: SriDigest::Valid(bytes),
                }),
                None => {
                    parsed.has_malformed_token = true;
                    if is_sri_base64_value_syntax(digest) {
                        parsed.supported.push(SriExpression {
                            algorithm: alg,
                            digest: SriDigest::WrongDigestLength,
                        });
                    }
                }
            }
        } else if is_valid_unmixed_base64_token(digest) {
            parsed.has_unsupported_algorithm = true;
        } else {
            parsed.has_malformed_token = true;
        }
    }

    parsed.is_absent = !saw_token;
    parsed
}

/// Return whether `bytes` satisfy the request's integrity metadata for classic
/// Fetch (`fetch()`), failing closed on malformed tokens while preserving hash
/// agility when all tokens are syntactically valid unsupported algorithms.
pub(crate) fn bytes_match_integrity(metadata: &str, bytes: &[u8]) -> bool {
    matches!(
        parse_integrity_metadata(metadata).verify_bytes(bytes),
        IntegrityMatch::Absent | IntegrityMatch::Matched | IntegrityMatch::UnsupportedOnly
    )
}

/// Strict SRI verification that fails closed on both malformed and
/// unsupported-only metadata whenever non-absent metadata was supplied.
#[allow(dead_code)]
pub(crate) fn bytes_match_integrity_strict(metadata: &str, bytes: &[u8]) -> bool {
    matches!(
        parse_integrity_metadata(metadata).verify_bytes(bytes),
        IntegrityMatch::Absent | IntegrityMatch::Matched
    )
}

#[cfg(test)]
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(((bytes.len() + 2) / 3) * 4);
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let chunk = ((bytes[index] as u32) << 16)
            | ((bytes[index + 1] as u32) << 8)
            | bytes[index + 2] as u32;
        output.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        output.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        output.push(TABLE[(chunk & 0x3f) as usize] as char);
        index += 3;
    }

    match bytes.len() - index {
        1 => {
            let chunk = (bytes[index] as u32) << 16;
            output.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
            output.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
            output.push('=');
            output.push('=');
        }
        2 => {
            let chunk = ((bytes[index] as u32) << 16) | ((bytes[index + 1] as u32) << 8);
            output.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
            output.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
            output.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
            output.push('=');
        }
        _ => {}
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256_OK: &str = "Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=";
    const SHA512_OK: &str =
        "n7u7Wg8yn5eC4jVvpB2Jz5s2lDJ8GpNNavKp3y1/k2zoNxf7UTGWpM5VSEcXCM1xNMKumbPDV7yrsur8e5t1cA==";

    #[test]
    fn known_sha2_digests_match_standard_base64() {
        assert_eq!(SriAlgorithm::Sha256.digest_base64(b"ok"), SHA256_OK);
        assert_eq!(
            SriAlgorithm::Sha384.digest_base64(b"ok"),
            "xGY5+2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz+5roxSCgi6m1"
        );
        assert_eq!(SriAlgorithm::Sha512.digest_base64(b"ok"), SHA512_OK);
    }

    #[test]
    fn strongest_supported_algorithm_controls_matching() {
        let weak_good = format!("sha256-{SHA256_OK}");
        assert!(!bytes_match_integrity(
            &format!("{weak_good} sha512-not-the-digest"),
            b"ok"
        ));
        assert!(bytes_match_integrity(
            &format!("sha512-wrong sha512-{SHA512_OK}"),
            b"ok"
        ));
    }

    #[test]
    fn horizontal_tab_is_valid_sri_wsp_between_records() {
        assert!(bytes_match_integrity(
            &format!("sha256-wrong\tsha512-{SHA512_OK}"),
            b"ok"
        ));
    }

    #[test]
    fn line_break_is_not_sri_wsp() {
        assert!(!bytes_match_integrity(
            &format!("sha256-wrong\nsha512-{SHA512_OK}"),
            b"ok"
        ));
    }

    #[test]
    fn option_expressions_are_ignored_for_current_sri() {
        assert!(bytes_match_integrity(
            &format!("sha256-{SHA256_OK}?future-option=value"),
            b"ok"
        ));
    }

    #[test]
    fn algorithm_tokens_are_ascii_case_insensitive() {
        assert!(bytes_match_integrity(&format!("SHA256-{SHA256_OK}"), b"ok"));
    }

    #[test]
    fn unsupported_algorithms_are_ignored_for_hash_agility() {
        assert!(bytes_match_integrity("md5-deadbeef sha999-anything", b"ok"));
    }

    #[test]
    fn strict_verifier_fails_closed_on_malformed_and_unsupported_metadata() {
        assert!(bytes_match_integrity_strict("", b"ok"));
        assert!(bytes_match_integrity_strict("   \t ", b"ok"));
        assert!(!bytes_match_integrity_strict(
            "md5-deadbeef sha999-anything",
            b"ok"
        ));
        assert!(!bytes_match_integrity_strict(
            "\nsha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            b"ok"
        ));
        assert!(!bytes_match_integrity(
            "\nsha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            b"ok"
        ));
        assert!(!bytes_match_integrity(
            "\rsha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            b"ok"
        ));
        assert!(!bytes_match_integrity(
            "\x0csha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            b"ok"
        ));
    }

    #[test]
    fn url_safe_base64_and_mixed_alphabets_are_handled_consistently() {
        let url_safe_384 =
            "sha384-xGY5-2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz-5roxSCgi6m1";
        assert!(bytes_match_integrity_strict(url_safe_384, b"ok"));
        assert!(!bytes_match_integrity_strict(url_safe_384, b"tampered"));
        let mixed = "sha384-xGY5+2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz-5roxSCgi6m1";
        assert!(!parse_integrity_metadata(mixed).has_supported_expression());
        assert!(!bytes_match_integrity_strict(mixed, b"ok"));
    }
}
