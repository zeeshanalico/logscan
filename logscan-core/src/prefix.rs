//! What a container or service manager writes in front of an app's own log line.
//!
//! | written by                    | example                                                  |
//! |-------------------------------|----------------------------------------------------------|
//! | `docker compose logs`         | `web_1  \| {...}`                                        |
//! | `docker compose logs -t`      | `web_1  \| 2026-12-04T14:02:11.123456789Z {...}`         |
//! | `docker logs -t`              | `2026-12-04T14:02:11.123456789Z {...}`                   |
//! | `kubectl logs --prefix`       | `[pod/web-7d9f/app] {...}`                               |
//! | Kubernetes' files on the node | `2026-12-04T14:02:11.123456789Z stdout F {...}`          |
//! | syslog, `journalctl`          | `Dec  4 14:02:11 host app[71]: {...}`                    |
//!
//! Only these are recognized. In `ERROR payment failed {"order": 7}`, the words in front are the
//! message, so a line with anything else before its JSON must be read as text.

use std::borrow::Cow;

use crate::stamp;
use crate::summary::looks_like_error;

/// Levels in full and abbreviated, for `ERROR | {...}`.
const LEVELS: &[&str] = &[
    "trace", "trc", "debug", "dbg", "info", "inf", "notice", "success", "warn", "warning", "wrn",
    "error", "err", "fatal", "ftl", "critical", "crit", "alert", "emerg", "severe",
];

/// A line that may be a JSON object behind a known prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Prefixed<'a> {
    pub prefix: &'a str,
    pub object: &'a str,
    pub names: Names,
}

/// What the names in a prefix, such as that of a container, could be mistaken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Names {
    /// There are none, only a time.
    None,
    Neutral,
    /// One contains a word such as "failed".
    LikeError,
}

/// Split off the prefix. `None` if there is none, or an unknown one.
pub(crate) fn split(line: &str) -> Option<Prefixed<'_>> {
    // Cheap check first: most lines are not JSON.
    if !line.trim_end().ends_with('}') {
        return None;
    }
    let (prefix, object) = line.split_at(line.find('{')?);
    if !prefix.ends_with([' ', '\t', '|', 'm']) {
        return None;
    }
    let plain = without_colors(prefix)?;
    let names = read(plain.trim())?;
    Some(Prefixed {
        prefix,
        object,
        names,
    })
}

/// The name of a container, and what it wrote. Unlike [`split`], this doesn't need an object.
pub(crate) fn split_name(line: &str) -> Option<(&str, &str)> {
    if let Some((pod, body)) = line
        .strip_prefix("[pod/")
        .and_then(|rest| split_after(rest, "]"))
    {
        return is_name(pod).then_some((pod, body));
    }
    // Cheap check first: container names are short.
    let end = line.bytes().take(100).position(|b| b == b'|')?;
    let mut name = &line[..end];
    if let Some(color) = name.strip_prefix('\x1b') {
        name = color.split_once('m')?.1;
    }
    let name = name.trim_end();
    let body = &line[end + 1..];
    let body = body.strip_prefix(' ').unwrap_or(body);
    let body = body.strip_prefix("\x1b[0m").unwrap_or(body);
    is_name(name).then_some((name, body))
}

/// Split at the first `end` that a space follows. An empty line may have lost that space, because
/// many tools remove spaces at the end of a line.
fn split_after<'a>(line: &'a str, end: &str) -> Option<(&'a str, &'a str)> {
    let mut ends = line.match_indices(end).map(|(i, _)| i);
    ends.find_map(|i| {
        let after = &line[i + end.len()..];
        let body = if after.is_empty() {
            after
        } else {
            after.strip_prefix(' ')?
        };
        Some((&line[..i], body))
    })
}

/// What follows the time that Docker, Kubernetes or syslog put in front of a line, with its
/// indentation.
pub(crate) fn split_stamp(line: &str) -> Option<&str> {
    let rest = stamp::strip(line)?;
    if rest.is_empty() {
        return Some(rest);
    }
    let rest = rest.strip_prefix(' ')?;
    if let Some(("stdout" | "stderr", body)) = split_after(rest, " F") {
        return Some(body);
    }
    // `host app[71]: `
    if let Some((tag, body)) = split_after(rest, "]:") {
        let words = tag.split(' ').count();
        if words <= 2 && tag.contains('[') && !tag.starts_with('[') {
            return Some(body);
        }
    }
    Some(rest)
}

/// The names in a prefix, or `None` if it isn't a known one.
fn read(prefix: &str) -> Option<Names> {
    let mut rest = prefix;
    let mut names: Vec<&str> = Vec::new();

    if let Some((name, after)) = rest.split_once('|') {
        names.push(name.trim_end());
        rest = after.trim_start();
    } else if let Some((pod, after)) = rest.strip_prefix("[pod/").and_then(|r| r.split_once(']')) {
        names.push(pod);
        rest = after.trim_start();
    }

    if let Some(after) = stamp::strip(rest) {
        rest = after.trim_start();
        match *rest.split_whitespace().collect::<Vec<_>>() {
            [] | ["stdout" | "stderr", "F"] => {}
            [tag] => names.push(tag_name(tag)?),
            [host, tag] => names.extend([host, tag_name(tag)?]),
            _ => return None,
        }
    } else if !rest.is_empty() || names.is_empty() {
        return None;
    }

    if !names.iter().all(|name| is_name(name)) {
        return None;
    }
    Some(if names.is_empty() {
        Names::None
    } else if names.iter().any(|name| looks_like_error(name)) {
        Names::LikeError
    } else {
        Names::Neutral
    })
}

/// `app` in `app[71]:`
fn tag_name(tag: &str) -> Option<&str> {
    Some(tag.strip_suffix("]:")?.split_once('[')?.0)
}

/// Could this be the name of a container, pod, host or process, and not a level?
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.@/".contains(&b))
        && !LEVELS.iter().any(|level| s.eq_ignore_ascii_case(level))
}

/// Remove terminal colors such as ESC[36m. `None` if one is cut off.
fn without_colors(s: &str) -> Option<Cow<'_, str>> {
    if !s.contains('\x1b') {
        return Some(Cow::Borrowed(s));
    }
    let mut parts = s.split('\x1b');
    let mut out = parts.next()?.to_string();
    for part in parts {
        out.push_str(part.split_once('m')?.1);
    }
    Some(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_prefixes_are_split_off() {
        for (prefix, names) in [
            ("web_1  | ", Names::Neutral),
            ("web-1  |", Names::Neutral),
            ("web.1.x7k2@node-3    | ", Names::Neutral),
            ("web_1  | 2026-12-04T14:02:11.123456789Z ", Names::Neutral),
            ("\u{1b}[36mweb_1  | \u{1b}[0m", Names::Neutral),
            ("2026-12-04T14:02:11.123456789Z ", Names::None),
            ("2026-12-04 14:02:11,123 ", Names::None),
            ("[pod/web-7d9f/app] ", Names::Neutral),
            ("[pod/web-7d9f/app] 2026-12-04T14:02:11Z ", Names::Neutral),
            ("2026-12-04T14:02:11.1+02:00 stdout F ", Names::None),
            ("Dec  4 14:02:11 host app[71]: ", Names::Neutral),
            ("2026-12-04T14:02:11+00:00 app[web.1]: ", Names::Neutral),
            ("timeout-worker-1  | ", Names::LikeError),
        ] {
            let object = r#"{"msg":"a | {b}"}"#;
            let line = format!("{prefix}{object}");
            let expected = Prefixed {
                prefix,
                object,
                names,
            };
            assert_eq!(split(&line), Some(expected), "{line}");
        }
    }

    #[test]
    fn words_that_may_matter_are_not_a_prefix() {
        for line in [
            r#"{"msg":"up"}"#,
            r#"INFO {"msg":"up"}"#,
            r#"payment failed {"msg":"up"}"#,
            r#"payment failed | {"msg":"up"}"#,
            r#"ERROR | {"msg":"up"}"#,
            r#"| {"msg":"up"}"#,
            r#"[ERROR] {"msg":"up"}"#,
            r#"web_1 | GET / {"msg":"up"}"#,
            r#"web_1 | ERROR {"msg":"up"}"#,
            r#"2026-12-04T14:02:11Z ERROR {"msg":"up"}"#,
            r#"2026-12-04T14:02:11Z ERROR app[71]: {"msg":"up"}"#,
            r#"2026-12-04T14:02:11Z payment failed: {"msg":"up"}"#,
            r#"2026-12-04 14:02:11 | ERROR | {"msg":"up"}"#,
            r#"web_1 | {"msg":"up"} and more"#,
            r#"web_1 | x={"msg":"up"}"#,
            "\u{1b}[36 {}",
            "é}",
            "}{",
            "",
        ] {
            assert_eq!(split(line), None, "{line}");
        }
    }
}
