//! Token masking.
//!
//! Before grouping, each whitespace-separated token that contains a digit is
//! rewritten so that values which change on every line collapse to the same
//! placeholder. Composite tokens are split on separators so only the variable
//! part is masked:
//!
//! | input                  | output                 |
//! |------------------------|------------------------|
//! | `12ms`                 | `<NUM>`                |
//! | `/api/users/8812`      | `/api/users/<NUM>`     |
//! | `ip=10.0.4.17:8443`    | `ip=<IP>:<NUM>`        |
//! | `550e8400-e29b-41d4-…` | `<HEX>`                |
//! | `replica-3`            | `<ID>`                 |
//!
//! Tokens without digits are returned borrowed (no allocation), which is the
//! common case and keeps this hot path cheap.

use std::borrow::Cow;

pub const NUM: &str = "<NUM>";
pub const IP: &str = "<IP>";
pub const HEX: &str = "<HEX>";
pub const ID: &str = "<ID>";

/// Split a line on whitespace and mask every token.
pub fn tokenize(line: &str) -> Vec<Cow<'_, str>> {
    line.split_whitespace().map(mask_token).collect()
}

/// Mask a single token. See the module docs for examples.
pub fn mask_token(tok: &str) -> Cow<'_, str> {
    if !has_digit(tok) {
        return Cow::Borrowed(tok);
    }
    let mut out = String::with_capacity(tok.len());
    let mut seg_start = 0;
    for (i, ch) in tok.char_indices() {
        if is_separator(ch) {
            out.push_str(classify(&tok[seg_start..i]));
            out.push(ch);
            seg_start = i + ch.len_utf8();
        }
    }
    out.push_str(classify(&tok[seg_start..]));
    Cow::Owned(out)
}

fn is_separator(c: char) -> bool {
    matches!(
        c,
        '=' | ':' | '/' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '|'
    )
}

fn has_digit(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_digit())
}

/// Return the placeholder for a segment, or the segment itself if it has no digits.
fn classify(seg: &str) -> &str {
    if !has_digit(seg) {
        seg
    } else if is_ipv4(seg) {
        IP
    } else if is_number(seg) {
        NUM
    } else if is_hex(seg) {
        HEX
    } else {
        ID
    }
}

fn is_ipv4(s: &str) -> bool {
    let mut parts = 0;
    for p in s.split('.') {
        parts += 1;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts == 4
}

/// A number with an optional short unit: `42`, `-3.5`, `1,204`, `12ms`, `45%`, `1.5GB`.
fn is_number(s: &str) -> bool {
    let s = s.strip_prefix(|c: char| c == '-' || c == '+').unwrap_or(s);
    let num_end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(num_end);
    has_digit(num)
        && unit.len() <= 3
        && unit.chars().all(|c| c.is_ascii_alphabetic() || c == '%')
}

/// Hex ids and UUIDs: at least 6 chars of hex digits (dashes allowed).
fn is_hex(s: &str) -> bool {
    let s = s.strip_prefix("0x").unwrap_or(s);
    s.len() >= 6 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_are_borrowed_unchanged() {
        assert!(matches!(mask_token("hello"), Cow::Borrowed("hello")));
    }

    #[test]
    fn numbers_with_units() {
        for t in ["200", "12ms", "-3.5", "1,204", "45%", "1.5GB"] {
            assert_eq!(mask_token(t), NUM, "token {t}");
        }
    }

    #[test]
    fn paths_keep_their_static_parts() {
        assert_eq!(mask_token("/api/users/8812"), "/api/users/<NUM>");
        assert_eq!(mask_token("src/handler.rs:88"), "src/handler.rs:<NUM>");
    }

    #[test]
    fn key_value_pairs_and_ips() {
        assert_eq!(mask_token("ip=10.0.4.17"), "ip=<IP>");
        assert_eq!(
            mask_token("(upstream=10.0.4.17:8443)"),
            "(upstream=<IP>:<NUM>)"
        );
    }

    #[test]
    fn hex_and_uuids() {
        assert_eq!(mask_token("0x7ffee4a1"), HEX);
        assert_eq!(mask_token("550e8400-e29b-41d4-a716-446655440000"), HEX);
    }

    #[test]
    fn other_tokens_with_digits_are_ids() {
        assert_eq!(mask_token("replica-3"), ID);
    }

    #[test]
    fn timestamps_mask_consistently() {
        assert_eq!(
            mask_token("2026-12-04T14:02:11.123Z"),
            mask_token("2026-12-05T09:59:00.001Z")
        );
    }
}
