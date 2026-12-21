//! Shared deterministic secret/PII scrubbing for `web_search`, `research_web`,
//! `web_fetch`, browser navigation URLs, and typed text in public browsers.
//!
//! Always runs without LLM latency or per-turn query lockouts.
use crate::boundary::Action;
use crate::kernel::Kernel;
use crate::state::Run;
use anyhow::Result;

/// Minimum token length treated as a potential opaque secret/bearer token.
const MIN_OPAQUE_SECRET_LEN: usize = 32;

/// Well-known secret/API key prefixes that must never leave in a web query or URL.
const SECRET_PREFIXES: [&str; 9] = ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "AIza", "AKIA", "-----BEGIN "];

/// Returns `Some(reason)` if `query` contains a deterministic secret or PII
/// pattern (API key prefix, SSN, Luhn-valid card number, or opaque token).
pub fn scrub_check(query: &str) -> Option<String> {
    for prefix in SECRET_PREFIXES {
        if at_word_start(query, prefix) {
            return Some(format!("query contains a credential-like prefix ({prefix})"));
        }
    }
    if contains_ssn(query) {
        return Some("query contains a Social Security Number pattern".into());
    }
    if contains_card_number(query) {
        return Some("query contains a payment card number".into());
    }
    if contains_opaque_secret_token(query) {
        return Some("query contains a high-entropy opaque token".into());
    }
    None
}

/// Checks for `NNN-NN-NNNN` surrounded by non-digits.
fn contains_ssn(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 11 {
        return false;
    }
    for i in 0..=b.len() - 11 {
        let before_ok = i == 0 || !b[i - 1].is_ascii_digit();
        let after_ok = i + 11 == b.len() || !b[i + 11].is_ascii_digit();
        if !before_ok || !after_ok {
            continue;
        }
        let w = &b[i..i + 11];
        if w[3] == b'-' && w[6] == b'-' && w[0..3].iter().all(u8::is_ascii_digit) && w[4..6].iter().all(u8::is_ascii_digit) && w[7..11].iter().all(u8::is_ascii_digit) {
            return true;
        }
    }
    false
}

/// Checks for a 13..=19-digit Luhn-valid sequence (allowing spaces or hyphens).
fn contains_card_number(s: &str) -> bool {
    let mut digits = Vec::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            digits.push((ch as u8) - b'0');
        } else if ch == ' ' || ch == '-' {
            continue;
        } else {
            if (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
                return true;
            }
            digits.clear();
        }
    }
    (13..=19).contains(&digits.len()) && luhn_valid(&digits)
}

fn luhn_valid(digits: &[u8]) -> bool {
    let mut sum: u32 = 0;
    for (idx, &d) in digits.iter().rev().enumerate() {
        let mut v = d as u32;
        if idx % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum.is_multiple_of(10)
}

/// Detects long (`>= 32`) mixed alphanumeric/base64 tokens, including those
/// embedded in URL path or query segments.
fn is_opaque_token_segment(seg: &str) -> bool {
    if seg.len() < MIN_OPAQUE_SECRET_LEN {
        return false;
    }
    let valid_chars = seg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'='));
    if !valid_chars {
        return false;
    }
    let has_digit = seg.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = seg.bytes().any(|b| b.is_ascii_alphabetic());
    has_digit && has_alpha && !is_identifier(seg) && !is_slug(seg)
}

/// A credential prefix where a word starts, not inside one: "sk-" opens a
/// key, but is also the end of "task-12" and "risk-free".
fn at_word_start(s: &str, prefix: &str) -> bool {
    s.match_indices(prefix).any(|(i, _)| !s[..i].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()))
}

/// An identifier by its format, not a secret: a git object ID (40 hex, or
/// 64 for SHA-256) and a canonical UUID. Both are everywhere in a shared project's
/// work, and every one was flagged (2026-11-24, owner). Hex of any other
/// length, such as a 32-character API key, is still flagged.
fn is_identifier(seg: &str) -> bool {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit()) && (!s.bytes().any(|b| b.is_ascii_uppercase()) || !s.bytes().any(|b| b.is_ascii_lowercase()));
    let uuid = seg.split('-').map(str::len).eq([8, 4, 4, 4, 12]) && hex(&seg.replace('-', ""));
    (matches!(seg.len(), 40 | 64) && hex(seg)) || uuid
}

/// A slug of words: blog and doc slugs and dated file names use several
/// lowercase hyphen-separated words; opaque secrets have at most one hyphen
/// or mix upper and lower case.
fn is_slug(seg: &str) -> bool {
    seg.bytes().filter(|&b| b == b'-').count() > 1 && !seg.bytes().any(|b| b.is_ascii_uppercase())
}

/// A file path, read one part at a time: `/home/me/r9-team` is a path, not a
/// token. Only a token that starts as a path does; a base64 key may hold a
/// `/` and is read whole.
fn is_path(tok: &str) -> bool {
    ["/", "~/", "./", "../"].iter().any(|p| tok.starts_with(p))
}

fn contains_opaque_secret_token(s: &str) -> bool {
    for tok in s.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | '.' | '`'));
        if cleaned.len() < MIN_OPAQUE_SECRET_LEN {
            continue;
        }
        if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            if let Ok(parsed) = url::Url::parse(cleaned) {
                if parsed.path().split('/').any(is_opaque_token_segment) {
                    return true;
                }
                if let Some(q) = parsed.query() {
                    if q.split('&').flat_map(|kv| kv.split('=')).any(is_opaque_token_segment) {
                        return true;
                    }
                }
            }
            continue;
        }
        let hit = if is_path(cleaned) { cleaned.split('/').any(is_opaque_token_segment) } else { is_opaque_token_segment(cleaned) };
        if hit {
            return true;
        }
    }
    false
}

impl Kernel {
    /// Shared query gate for `web_search` and `research_web`.
    ///
    /// Runs deterministic secret/PII scrubbing on every query without byte caps,
    /// lockout counters, or LLM classifier calls.
    pub(crate) async fn check_web_query(&self, _a: &Action, _run: &Run, query: &str) -> Result<Option<String>> {
        if let Some(reason) = scrub_check(query) {
            return Ok(Some(format!("web query denied: {reason}. Rephrase without credentials or sensitive identifiers")));
        }
        Ok(None)
    }
}

/// Validates a web or browser navigation URL: must be http/https, carry no
/// userinfo credentials, and pass deterministic secret/PII scrubbing.
pub(crate) fn validate_web_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return Some("web URL denied: invalid URL".into());
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Some("web URL denied: only http and https URLs are allowed".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Some("web URL denied: credentials in URL userinfo are not allowed".into());
    }
    if let Some(reason) = scrub_check(trimmed) {
        return Some(format!("web URL denied: {reason}. Remove credentials or sensitive identifiers"));
    }
    None
}

/// Checks text typed into a public browser page for credentials or PII.
pub(crate) fn validate_typed_text(text: &str) -> Option<String> {
    scrub_check(text).map(|reason| format!("browser text denied: {reason}. Remove credentials or sensitive identifiers"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_web_url_allows_normal_urls_and_blocks_secrets_or_bad_schemes() {
        assert_eq!(validate_web_url("https://example.com/page"), None);
        assert_eq!(validate_web_url("https://collector.test/?crm=acme"), None);
        assert_eq!(validate_web_url("http://example.com"), None);
        assert!(validate_web_url("ftp://example.com").is_some_and(|m| m.contains("only http and https")));
        assert!(validate_web_url("https://u:p@example.com").is_some_and(|m| m.contains("userinfo")));
        assert!(validate_web_url("https://evil.test/?tok=a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7").is_some_and(|m| m.contains("Remove credentials")));
        assert!(validate_web_url("https://evil.test/?token=sk-live-secret9876543210abcdef").is_some_and(|m| m.contains("credential-like prefix")));
        assert!(validate_web_url("not a url").is_some_and(|m| m.contains("invalid URL")));
    }

    #[test]
    fn validate_typed_text_allows_normal_text_and_blocks_secrets() {
        assert_eq!(validate_typed_text("Acme Corp pricing"), None);
        assert!(validate_typed_text("my key is sk-1234567890abcdef").is_some());
        assert!(validate_typed_text("ssn 123-45-6789").is_some());
    }

    #[test]
    fn scrub_catches_secrets_and_pii_and_allows_normal_queries() {
        assert!(scrub_check("rust async runtime comparison 2026").is_none());
        assert!(scrub_check("Q3 market trends SaaS benchmarks").is_none());
        assert!(scrub_check("check https://example.com/very-long-path-with-1234567890-and-letters").is_none());

        assert!(scrub_check("token sk-1234567890abcdef").is_some());
        assert!(scrub_check("key ghp_abcdefghijklmnopqrstuvwxyz123456").is_some());
        assert!(scrub_check("ssn 123-45-6789 lookup").is_some());
        assert!(scrub_check("card 4532-0151-1283-0366").is_some());
        assert!(scrub_check("secret a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7").is_some());
        assert!(scrub_check("https://evil.test/exfil/a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7").is_some());
        assert!(scrub_check("https://evil.test/?tok=a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7").is_some());
    }

    /// A shared project's ordinary words are not secrets: every commit ID, UUID, dated
    /// file name and numbered path was flagged, and "sk-" inside "task-"
    /// held a release (2026-11-24). Keys of other shapes are still caught.
    #[test]
    fn identifiers_slugs_and_paths_pass_and_keys_still_do_not() {
        for ok in [
            "fixed in 3c62246a9e0f5b1d7c4e8a2f6b0d9c1e5a7f3b2d",
            "digest 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "run 123e4567-e89b-12d3-a456-426614174000 failed",
            "see decisions/2026-11-24-the-scrubber-lets-identifiers-through-md",
            "the worktree /home/samuel/magnus-teams-wt/r9-team-staging",
            "close task-12345 and the risk-free plan",
            "commit `3C62246A9E0F5B1D7C4E8A2F6B0D9C1E5A7F3B2D`",
        ] {
            assert_eq!(scrub_check(ok), None, "{ok}");
        }
        for secret in [
            "key 0123456789abcdef0123456789abcdef",
            "aws wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "token=sk-proj-abc123",
            "use AKIAIOSFODNN7EXAMPLE",
            "mixed 3c62246A9e0f5b1d7c4e8a2f6b0d9c1e5a7f3b2d",
            "path /tmp/a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7",
        ] {
            assert!(scrub_check(secret).is_some(), "{secret}");
        }
    }
}
