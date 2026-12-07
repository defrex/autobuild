//! The single choke point for every upstream-derived string that the crate
//! retains in a public error or diagnostic type.
//!
//! Each raw value goes through two checks, in order:
//! 1. **Secret check** ([`Sanitizer::is_tainted`]) on the raw value, before
//!    any parse, grammar match or truncation.
//! 2. **Grammar check** (per field).
//!
//! Free-text fields are scrubbed ([`Sanitizer::text`]); typed fields
//! ([`RequestId`], [`SafeResource`], [`GraphQlKind`], [`DocUrl`], parsed
//! integers) are discarded on a secret match.

use std::fmt;

use serde_json::{Map, Value};

const REDACTED: &str = "<redacted>";
const TOKEN_PREFIXES: [&str; 6] = ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"];

/// The set of known credentials that must never appear in retained text.
#[derive(Clone, Default)]
pub(crate) struct Secrets {
    /// ASCII-lowercased, non-empty, deduplicated, longest first.
    lowered: Vec<String>,
}

impl Secrets {
    pub(crate) fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut lowered: Vec<String> = secrets
            .into_iter()
            .map(|s| s.as_ref().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        lowered.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        lowered.dedup();
        Self { lowered }
    }
}

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secrets(<{} redacted>)", self.lowered.len())
    }
}

/// Scrubs or rejects upstream-derived strings against the known secrets.
#[derive(Clone, Debug, Default)]
pub(crate) struct Sanitizer {
    secrets: Secrets,
}

impl Sanitizer {
    pub(crate) fn new(secrets: Secrets) -> Self {
        Self { secrets }
    }

    #[cfg(test)]
    pub(crate) fn for_test(secrets: &[&str]) -> Self {
        Self::new(Secrets::new(secrets.iter().copied()))
    }

    /// The secret check: (a) contains a known secret (ASCII case-insensitive),
    /// (b) contains a GitHub token shape, or (c) is an 8+ byte fragment of a
    /// known secret (ASCII case-insensitive).
    pub(crate) fn is_tainted(&self, raw: &str) -> bool {
        let raw_lower = raw.to_ascii_lowercase();
        for secret in &self.secrets.lowered {
            if find_ci(raw.as_bytes(), secret.as_bytes(), 0).is_some() {
                return true;
            }
            if raw.len() >= 8 && secret.contains(raw_lower.as_str()) {
                return true;
            }
        }
        find_token_shape(raw, 0).is_some()
    }

    /// Typed-field gate: `None` when the raw value is tainted.
    pub(crate) fn typed<'a>(&self, raw: &'a str) -> Option<&'a str> {
        if self.is_tainted(raw) {
            None
        } else {
            Some(raw)
        }
    }

    /// Free-text scrub. Steps, in order: known secrets (case-insensitive),
    /// GitHub token shapes, URL userinfo, control characters, then truncation
    /// to `cap` chars (last, so a partial token can never escape matching).
    pub(crate) fn text(&self, raw: &str, cap: usize) -> String {
        let mut s = raw.to_owned();
        for secret in &self.secrets.lowered {
            s = replace_ci(&s, secret);
        }
        s = replace_token_shapes(&s);
        s = strip_userinfo(&s);
        let s: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if s.chars().count() > cap {
            s.chars().take(cap).collect()
        } else {
            s
        }
    }

    /// Parses a raw numeric header after the secret check.
    pub(crate) fn number(&self, raw: &str) -> Option<u64> {
        self.typed(raw)?.trim().parse().ok()
    }
}

/// Recursively scrubs every string value and every object key in `value`.
/// Numbers, booleans and nulls are unchanged; the structure is preserved.
pub(crate) fn sanitize_value(value: Value, s: &Sanitizer) -> Value {
    match value {
        Value::String(text) => Value::String(s.text(&text, usize::MAX)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| sanitize_value(v, s)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(s.text(&k, usize::MAX), sanitize_value(v, s));
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// ASCII case-insensitive byte search; `needle` must already be lowercased.
/// Because `needle` is valid UTF-8 and non-ASCII bytes must match exactly, a
/// match always starts and ends on char boundaries.
fn find_ci(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len())
        .find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

fn replace_ci(hay: &str, needle_lower: &str) -> String {
    let bytes = hay.as_bytes();
    let mut out = String::with_capacity(hay.len());
    let mut pos = 0;
    while let Some(i) = find_ci(bytes, needle_lower.as_bytes(), pos) {
        out.push_str(&hay[pos..i]);
        out.push_str(REDACTED);
        pos = i + needle_lower.len();
    }
    out.push_str(&hay[pos..]);
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Finds the next `(start, end)` of a GitHub token shape at or after `from`.
fn find_token_shape(s: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        for prefix in TOKEN_PREFIXES {
            if bytes[i..].starts_with(prefix.as_bytes()) {
                let body_start = i + prefix.len();
                let mut end = body_start;
                while end < bytes.len() && is_token_char(bytes[end]) {
                    end += 1;
                }
                if end > body_start {
                    return Some((i, end));
                }
            }
        }
        i += 1;
    }
    None
}

fn replace_token_shapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    while let Some((start, end)) = find_token_shape(s, pos) {
        out.push_str(&s[pos..start]);
        out.push_str(REDACTED);
        pos = end;
    }
    out.push_str(&s[pos..]);
    out
}

/// Rewrites `scheme://userinfo@host` to `scheme://***@host`.
fn strip_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("://") {
        let after = idx + 3;
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let auth_end = tail
            .find(|c: char| {
                matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>') || c.is_whitespace()
            })
            .unwrap_or(tail.len());
        match tail[..auth_end].rfind('@') {
            Some(at) => {
                out.push_str("***");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// `X-GitHub-Request-Id`, retained only if it passes the secret check and
/// matches `[A-Za-z0-9:._-]{1,64}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(String);

impl RequestId {
    pub(crate) fn parse(raw: &str, s: &Sanitizer) -> Option<Self> {
        let raw = s.typed(raw)?;
        let ok = (1..=64).contains(&raw.len())
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'));
        ok.then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `X-RateLimit-Resource`, retained only if it passes the secret check and
/// matches `[a-z_]{1,32}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SafeResource(String);

impl SafeResource {
    pub(crate) fn parse(raw: &str, s: &Sanitizer) -> Option<Self> {
        let raw = s.typed(raw)?;
        Self::grammar_ok(raw).then(|| Self(raw.to_owned()))
    }

    /// The field grammar alone, without the secret check.
    pub(crate) fn grammar_ok(raw: &str) -> bool {
        (1..=32).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A GraphQL error `type`, retained only if it passes the secret check and
/// matches `[A-Z_]{1,64}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQlKind(String);

impl GraphQlKind {
    pub(crate) fn parse(raw: &str, s: &Sanitizer) -> Option<Self> {
        let raw = s.typed(raw)?;
        let ok = (1..=64).contains(&raw.len())
            && raw.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
        ok.then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GraphQlKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A GraphQL error `extensions.code` (e.g. `undefinedField`), retained only
/// if it passes the secret check and is 1-64 ASCII alphanumerics starting
/// with a letter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQlCode(String);

impl GraphQlCode {
    pub(crate) fn parse(raw: &str, s: &Sanitizer) -> Option<Self> {
        let raw = s.typed(raw)?;
        let ok = (1..=64).contains(&raw.len())
            && raw.as_bytes()[0].is_ascii_alphabetic()
            && raw.bytes().all(|b| b.is_ascii_alphanumeric());
        ok.then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GraphQlCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A GitHub `documentation_url`: `https` on `docs.github.com` or
/// `github.com`, no userinfo, no `%`, no control characters, at most 300
/// chars, and passing the secret check. Discarded (never scrubbed) otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocUrl(String);

impl DocUrl {
    pub(crate) fn parse(raw: &str, s: &Sanitizer) -> Option<Self> {
        let raw = s.typed(raw)?;
        if raw.len() > 300 || !raw.bytes().all(|b| b.is_ascii_graphic()) || raw.contains('%') {
            return None;
        }
        let uri: http::Uri = raw.parse().ok()?;
        if uri.scheme_str() != Some("https") {
            return None;
        }
        let authority = uri.authority()?;
        if authority.as_str().contains('@') || authority.port().is_some() {
            return None;
        }
        let host = authority.host().to_ascii_lowercase();
        if host != "docs.github.com" && host != "github.com" {
            return None;
        }
        Some(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DocUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "test-token-Zq9SECRETzq9";

    /// One row per rule; each row runs through both `typed()` and `text()`.
    #[test]
    fn sanitizer_rule_table() {
        let s = Sanitizer::for_test(&[TOKEN, ""]);
        struct Row {
            name: &'static str,
            raw: &'static str,
            tainted: bool,
            scrubbed: &'static str,
        }
        let rows = [
            Row {
                name: "(a) contains known secret",
                raw: "id-test-token-Zq9SECRETzq9-x",
                tainted: true,
                scrubbed: "id-<redacted>-x",
            },
            Row {
                name: "(a) case-insensitive",
                raw: "TEST-TOKEN-ZQ9SECRETZQ9",
                tainted: true,
                scrubbed: "<redacted>",
            },
            Row {
                name: "(b) token shape",
                raw: "see ghp_abcdefghij now",
                tainted: true,
                scrubbed: "see <redacted> now",
            },
            Row {
                name: "(b) github_pat shape",
                raw: "github_pat_11AB_cd",
                tainted: true,
                scrubbed: "<redacted>",
            },
            Row {
                name: "(c) >=8-char fragment",
                raw: "Zq9SECRE",
                tainted: true,
                // A fragment is not a full secret, so free text keeps it.
                scrubbed: "Zq9SECRE",
            },
            Row {
                name: "(c) short fragment is not tainted",
                raw: "Zq9SEC",
                tainted: false,
                scrubbed: "Zq9SEC",
            },
            Row {
                name: "empty secret never matches",
                raw: "harmless",
                tainted: false,
                scrubbed: "harmless",
            },
            Row {
                name: "clean value",
                raw: "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3",
                tainted: false,
                scrubbed: "C0DE:1A2B:3C4D5E:6F7A8B:65A1B2C3",
            },
            Row {
                name: "bare prefix is not a token shape",
                raw: "ghp_",
                tainted: false,
                scrubbed: "ghp_",
            },
        ];
        for row in rows {
            assert_eq!(s.is_tainted(row.raw), row.tainted, "{}", row.name);
            assert_eq!(s.typed(row.raw).is_none(), row.tainted, "{}", row.name);
            assert_eq!(s.text(row.raw, 512), row.scrubbed, "{}", row.name);
        }
    }

    #[test]
    fn text_strips_userinfo_control_chars_and_truncates_last() {
        let s = Sanitizer::for_test(&[TOKEN]);
        assert_eq!(
            s.text("clone https://u:pw@github.com/o/n failed", 512),
            "clone https://***@github.com/o/n failed"
        );
        assert_eq!(s.text("a\nb\u{7}c", 512), "a b c");
        // Truncation happens after replacement, so a cap that cuts through the
        // token can never leave a partial token behind.
        let out = s.text(&format!("xx{TOKEN}"), 6);
        assert_eq!(out, "xx<red");
        assert!(!out.contains("test-t"));
    }

    #[test]
    fn short_secret_is_still_matched() {
        let s = Sanitizer::for_test(&["q"]);
        assert!(s.is_tainted("Quux"));
        assert!(!s.text("Quux", 64).to_ascii_lowercase().contains('q'));
    }

    #[test]
    fn sanitize_value_scrubs_keys_and_values_and_keeps_structure() {
        let s = Sanitizer::for_test(&[TOKEN]);
        let v = serde_json::json!({
            "repo": {TOKEN: format!("leak {TOKEN} ghp_SECRET123"), "n": 1, "b": true, "z": null},
            "list": [TOKEN, 2]
        });
        let out = sanitize_value(v, &s);
        let text = out.to_string();
        assert!(!text.contains("Zq9SECRETzq9"));
        assert!(!text.contains("ghp_SECRET123"));
        assert_eq!(out["repo"]["n"], 1);
        assert_eq!(out["repo"]["b"], true);
        assert_eq!(out["repo"]["<redacted>"], "leak <redacted> <redacted>");
        assert_eq!(out["list"][1], 2);
    }

    #[test]
    fn typed_newtypes_apply_secret_check_before_grammar() {
        let empty = Sanitizer::for_test(&[]);
        let s = Sanitizer::for_test(&[TOKEN]);
        assert!(RequestId::parse(TOKEN, &empty).is_some());
        assert!(RequestId::parse(TOKEN, &s).is_none());
        assert!(RequestId::parse("a b", &empty).is_none());
        assert!(RequestId::parse(&"a".repeat(65), &empty).is_none());

        assert!(SafeResource::parse("core", &s).is_some());
        assert!(SafeResource::parse("Core", &empty).is_none());
        assert!(SafeResource::grammar_ok("ghp_abcdefghij"));
        assert!(SafeResource::parse("ghp_abcdefghij", &empty).is_none());

        assert!(GraphQlKind::parse("RATE_LIMITED", &s).is_some());
        assert!(GraphQlKind::parse("rate_limited", &empty).is_none());

        assert_eq!(
            GraphQlCode::parse("undefinedField", &s).map(|c| c.as_str().to_owned()),
            Some("undefinedField".to_owned())
        );
        assert!(GraphQlCode::parse("argumentNotAccepted", &empty).is_some());
        assert!(GraphQlCode::parse("", &empty).is_none());
        assert!(GraphQlCode::parse("1field", &empty).is_none());
        assert!(GraphQlCode::parse("undefined_field", &empty).is_none());
        assert!(GraphQlCode::parse("undefined field", &empty).is_none());
        assert!(GraphQlCode::parse(&"a".repeat(65), &empty).is_none());
        assert!(GraphQlCode::parse(&"a".repeat(64), &empty).is_some());
        // A grammatical code that is a fragment of a known secret is dropped.
        assert!(GraphQlCode::parse("Zq9SECRETzq9", &empty).is_some());
        assert!(GraphQlCode::parse("Zq9SECRETzq9", &s).is_none());
    }

    #[test]
    fn doc_url_rules() {
        let s = Sanitizer::for_test(&[TOKEN]);
        let good = "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api";
        assert_eq!(DocUrl::parse(good, &s).unwrap().as_str(), good);
        assert!(DocUrl::parse("https://github.com/x#frag", &s).is_some());
        for bad in [
            "https://docs.github.com/test-token-Zq9SECRETzq9",
            "https://evil.example/x",
            "http://docs.github.com/x",
            "https://u:p@docs.github.com/x",
            "https://docs.github.com/a%20b",
            "https://docs.github.com:444/x",
            "https://docs.github.com/a b",
            "not a url",
        ] {
            assert!(DocUrl::parse(bad, &s).is_none(), "{bad}");
        }
        assert!(
            DocUrl::parse(&format!("https://docs.github.com/{}", "a".repeat(300)), &s).is_none()
        );
    }

    #[test]
    fn secrets_debug_is_redacted() {
        let secrets = Secrets::new([TOKEN, "other"]);
        let dbg = format!("{secrets:?} {:?}", Sanitizer::new(secrets.clone()));
        assert!(!dbg.to_ascii_lowercase().contains("zq9secret"));
        assert!(!dbg.contains("other"));
    }
}
