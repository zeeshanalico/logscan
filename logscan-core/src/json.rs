//! JSON log lines.
//!
//! Split on whitespace, a JSON line is mostly keys and punctuation, which look alike on
//! every line. Drain would then merge unrelated messages, and whether it did would depend
//! on the spacing the logger used. So a line that is a JSON object is reduced to what a
//! plain-text logger would have printed:
//!
//! | input                                              | tokens                              |
//! |----------------------------------------------------|-------------------------------------|
//! | `{"ts": 1, "level": "info", "msg": "job 7 done"}`  | `info job <NUM> done`               |
//! | `{"level":50,"msg":"boom"}`                        | `error boom`                        |
//! | `{"level":"info","msg":"done","err":"disk full"}`  | `info+error done err=disk full`     |
//! | `{"level":"info","path":"/users/8"}`               | `info path=/users/<NUM>`            |
//!
//! A prefix that Docker, Kubernetes or syslog put in front of the object is left out, like the
//! other fields (see [`prefix`](crate::prefix)).
//!
//! Three rules keep errors visible:
//!
//! - The level comes first, so it is part of Drain's bucket key and is never averaged away.
//! - A line that looks like an error although its level doesn't say so gets `+error` on that
//!   first token, so it can't join a pattern of healthy lines.
//! - Fields other than the message are dropped, except those that look like errors.

use std::borrow::Cow;

use serde_json::Value;

use crate::drain::TraceKind;
use crate::mask::mask_token;
use crate::prefix::{self, Names};
use crate::stamp::{self, Stamp};
use crate::summary::looks_like_error;
use crate::trace;

/// Fields that hold the level, best first. Names are compared in lowercase.
const LEVEL_FIELDS: &[&str] = &[
    "level",
    "severity",
    "lvl",
    "levelname",
    "loglevel",
    "log.level",
    "level.name",
    "record.level.name", // loguru
    "severitytext",      // OpenTelemetry
    "severity_text",
    "@l", // Serilog
];

/// Fields that hold the message, best first.
const MESSAGE_FIELDS: &[&str] = &[
    "message",
    "msg",
    "fields.message", // Rust `tracing`
    "record.message", // loguru
    "jsonpayload.message",
    "textpayload", // Google Cloud
    "@m",          // Serilog
    "@mt",
    "renderedmessage",
    "messagetemplate",
    "event", // structlog
    "log",   // Docker
    "body",
    "text",
];

/// Fields that hold the time, best first.
const TIME_FIELDS: &[&str] = &[
    "time",
    "timestamp",
    "@timestamp",
    "ts",
    "@t", // Serilog
    "datetime",
    "date",
    "asctime", // Python
    "eventtime",
    "timeunixnano",          // OpenTelemetry
    "record.time.timestamp", // loguru
    "t.$date",               // MongoDB
    "t",
];

/// Any non-empty value under one of these names means that something went wrong.
const ERROR_FIELDS: &[&str] = &[
    "err",
    "error",
    "errors",
    "exc",
    "exc_info",
    "exc_text",
    "exception",
    "panic",
    "stacktrace",
    "stack_trace",
    "traceback",
    "@x",
];

/// Level names that mean an error but contain none of the words `looks_like_error` knows.
const ERROR_LEVELS: &[&str] = &[
    "err",
    "crit",
    "alert",
    "emerg",
    "emergency",
    "severe",
    "e",
    "f",
];

/// Caps on words kept per line, so one stack trace can't outgrow the summary's budget.
const MAX_MESSAGE_WORDS: usize = 50;
const MAX_FIELD_WORDS: usize = 30;

/// Loggers wrapped in loggers, e.g. Docker around an app that already logs JSON.
const MAX_NESTING: usize = 3;

/// A scalar inside the object, with its dotted path in lowercase.
struct Field {
    path: String,
    value: Value,
    /// This was the stack trace of an error, and now is only that error.
    is_trace: bool,
}

/// What is left of a JSON line.
pub(crate) struct JsonLine {
    /// Masked.
    pub tokens: Vec<Cow<'static, str>>,
    /// Set if one of the fields has the stack trace of an error.
    pub trace: Option<TraceKind>,
}

/// Masked tokens for a line that is a JSON object, or `None` if it should be read as text.
pub(crate) fn tokenize_json(line: &str) -> Option<Vec<Cow<'static, str>>> {
    read_json(line).map(|json| json.tokens)
}

/// Read a line that is a JSON object. `None` if it should be read as text.
pub(crate) fn read_json(line: &str) -> Option<JsonLine> {
    let (_, mut fields) = parse_line(line)?;
    let mut message = take_message(&mut fields);
    for _ in 0..MAX_NESTING {
        let Some(mut inner) = message.as_deref().and_then(parse_object) else {
            break;
        };
        // Inner fields go first: the app's own level beats the wrapper's.
        message = take_message(&mut inner);
        inner.append(&mut fields);
        fields = inner;
    }

    let level = take_level(&mut fields).unwrap_or_default();
    let trace = take_trace(&mut message, &mut fields);
    // Sorted, so that the order the logger wrote the fields in doesn't matter.
    fields.sort_by(|a, b| a.path.cmp(&b.path));
    let (signals, rest): (Vec<Field>, Vec<Field>) = fields.into_iter().partition(is_error_signal);

    let is_error = !signals.is_empty()
        || ERROR_LEVELS.contains(&level.to_lowercase().as_str())
        || message.as_deref().is_some_and(looks_like_error);
    let head = if is_error && !looks_like_error(&level) {
        format!("{level}+error")
    } else {
        level
    };

    let mut tokens = Vec::new();
    if !head.is_empty() {
        tokens.push(Cow::Owned(head));
    }
    if let Some(m) = &message {
        push_words(m, MAX_MESSAGE_WORDS, &mut tokens);
    }
    push_fields(&signals, &mut tokens);
    if message.is_none() {
        push_fields(&rest, &mut tokens);
    }
    (!tokens.is_empty()).then_some(JsonLine { tokens, trace })
}

/// If the message or a field has a stack trace, leave only its error there.
fn take_trace(message: &mut Option<String>, fields: &mut Vec<Field>) -> Option<TraceKind> {
    // Where a healthy program was when it logged, as from Python's `stack_info=True`.
    fields.retain(|f| {
        let trace = f.value.as_str().and_then(split_trace);
        trace.is_none_or(|(_, kind)| kind.is_some())
    });
    let in_message = message.as_deref().and_then(split_trace);
    let (text, kind) = match in_message {
        Some((text, kind)) => {
            *message = Some(text.clone());
            (text, kind?)
        }
        None => {
            let (i, text, kind) = fields.iter().enumerate().find_map(|(i, field)| {
                let (text, kind) = split_trace(field.value.as_str()?)?;
                Some((i, text, kind?))
            })?;
            fields[i].value = Value::String(text.clone());
            fields[i].is_trace = true;
            (text, kind)
        }
    };
    // Many loggers write the type and the message of the error in fields of their own, too.
    fields.retain(|f| f.is_trace || !f.value.as_str().is_some_and(|s| text.contains(s)));
    Some(kind)
}

/// The text of a field without its stack trace. There is no `TraceKind` if that isn't an error.
fn split_trace(text: &str) -> Option<(String, Option<TraceKind>)> {
    if !text.contains('\n') {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let trace = trace::find(&lines).into_iter().next()?;
    let before = lines.first().filter(|_| trace.lines[0] > 0);
    let text = match before {
        Some(first) => format!("{first} {}", trace.headline(&lines)),
        None => trace.headline(&lines),
    };
    let kind = trace.is_error.then_some(TraceKind {
        types: trace.types,
        location: trace.location,
    });
    Some((text, kind))
}

/// Is the line a JSON object that [`tokenize_json`] understands?
pub(crate) fn is_json(line: &str) -> bool {
    tokenize_json(line).is_some()
}

/// The prefix and the time of a line that is a JSON object, or `None` if it should be read as
/// text. The time is `None` if the object has none.
pub(crate) fn time_field(line: &str) -> Option<(&str, Option<Stamp>)> {
    let (prefix, fields) = parse_line(line)?;
    let time = TIME_FIELDS.iter().find_map(|name| {
        let field = fields.iter().find(|f| f.path == *name)?;
        match &field.value {
            Value::String(s) => stamp::parse_string(s),
            Value::Number(n) => stamp::from_epoch(n.as_f64()?),
            _ => None,
        }
    });
    Some((prefix, time))
}

/// The prefix and the fields of a line that is a JSON object.
fn parse_line(line: &str) -> Option<(&str, Vec<Field>)> {
    if let Some(fields) = parse_object(line) {
        return Some(("", fields));
    }
    let split = prefix::split(line)?;
    let fields = parse_object(split.object)?;
    // `order_shipped | {"id": 7}` looks like a container's line, but there the name matters. So
    // the object must be able to stand alone, and to deny an error that the name suggests.
    let complete = match split.names {
        Names::None => true,
        Names::Neutral => find_level(&fields).is_some() || find_message(&fields).is_some(),
        Names::LikeError => find_level(&fields).is_some(),
    };
    complete.then_some((split.prefix, fields))
}

fn parse_object(s: &str) -> Option<Vec<Field>> {
    let s = s.trim();
    // Cheap check first: plain-text lines must not pay for JSON support.
    if !(s.starts_with('{') && s.ends_with('}')) {
        return None;
    }
    let value: Value = serde_json::from_str(s).ok()?;
    let mut fields = Vec::new();
    flatten(String::new(), value, &mut fields);
    Some(fields)
}

fn flatten(path: String, value: Value, out: &mut Vec<Field>) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                let mut p = path.clone();
                if !p.is_empty() {
                    p.push('.');
                }
                p.push_str(&key.to_lowercase());
                flatten(p, v, out);
            }
        }
        // Items share the array's path: their positions carry no meaning.
        Value::Array(items) => {
            for v in items {
                flatten(path.clone(), v, out);
            }
        }
        value => out.push(Field {
            path,
            value,
            is_trace: false,
        }),
    }
}

/// Remove and return the first non-blank string among `MESSAGE_FIELDS`.
fn take_message(fields: &mut Vec<Field>) -> Option<String> {
    let i = find_message(fields)?;
    match fields.remove(i).value {
        Value::String(s) => Some(s),
        _ => None,
    }
}

fn find_message(fields: &[Field]) -> Option<usize> {
    MESSAGE_FIELDS.iter().find_map(|name| {
        fields.iter().position(|f| {
            f.path == *name && matches!(&f.value, Value::String(s) if !s.trim().is_empty())
        })
    })
}

fn take_level(fields: &mut Vec<Field>) -> Option<String> {
    let (i, level) = find_level(fields)?;
    fields.remove(i);
    Some(level)
}

fn find_level(fields: &[Field]) -> Option<(usize, String)> {
    LEVEL_FIELDS.iter().find_map(|name| {
        fields.iter().enumerate().find_map(|(i, f)| {
            let level = (f.path == *name).then(|| level_name(&f.value))??;
            Some((i, level))
        })
    })
}

fn level_name(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        // pino and bunyan. Other numeric scales disagree with each other, so keep the number.
        Value::Number(n) => Some(match n.as_u64() {
            Some(10) => "trace".into(),
            Some(20) => "debug".into(),
            Some(30) => "info".into(),
            Some(40) => "warn".into(),
            Some(50) => "error".into(),
            Some(60) => "fatal".into(),
            _ => format!("level={n}"),
        }),
        _ => None,
    }
}

/// Does this field say that something went wrong, whatever the level claims?
fn is_error_signal(field: &Field) -> bool {
    if field.is_trace {
        return true;
    }
    let named_error = || field.path.split('.').any(|key| ERROR_FIELDS.contains(&key));
    match &field.value {
        Value::String(s) => looks_like_error(s) || (named_error() && !is_nothing(s)),
        Value::Bool(b) => *b && (named_error() || looks_like_error(&field.path)),
        Value::Number(n) => n.as_f64() != Some(0.0) && named_error(),
        _ => false,
    }
}

/// Ways to write "no error" as a string.
fn is_nothing(s: &str) -> bool {
    let s = s.trim();
    ["", "0", "-", "none", "null", "nil", "<nil>", "false", "ok"]
        .iter()
        .any(|n| s.eq_ignore_ascii_case(n))
}

fn push_fields(fields: &[Field], out: &mut Vec<Cow<'static, str>>) {
    let end = out.len() + MAX_FIELD_WORDS;
    for f in fields {
        let room = end.saturating_sub(out.len());
        match &f.value {
            Value::Null => {}
            Value::String(s) => push_words(&format!("{}={s}", f.path), room, out),
            v => push_words(&format!("{}={v}", f.path), room, out),
        }
    }
}

fn push_words(s: &str, max: usize, out: &mut Vec<Cow<'static, str>>) {
    out.extend(
        s.split_whitespace()
            .take(max)
            .map(|w| Cow::Owned(mask_token(w).into_owned())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(line: &str) -> String {
        tokenize_json(line).expect("a JSON line").join(" ")
    }

    #[test]
    fn spacing_and_field_order_do_not_matter() {
        let expected = "info job <NUM> done";
        for line in [
            r#"{"time":"2026-12-04T14:02:11Z","level":"info","msg":"job 7 done","id":7}"#,
            r#"{"time": "2026-12-04T14:02:11Z", "level": "info", "msg": "job 7 done", "id": 7}"#,
            r#"  {"msg": "job 8 done", "id": 8, "level": "info"}  "#,
        ] {
            assert_eq!(tokens(line), expected, "line {line}");
        }
    }

    #[test]
    fn common_loggers_are_understood() {
        for (line, expected) in [
            // pino
            (r#"{"level":60,"time":1,"msg":"boom"}"#, "fatal boom"),
            // Rust tracing
            (
                r#"{"level":"WARN","fields":{"message":"slow"},"target":"db"}"#,
                "WARN slow",
            ),
            // Elastic Common Schema
            (r#"{"log":{"level":"debug"},"message":"hi"}"#, "debug hi"),
            // Google Cloud
            (r#"{"severity":"INFO","textPayload":"hi"}"#, "INFO hi"),
            // Serilog
            (
                r#"{"@t":"x","@l":"Warning","@mt":"hi {Id}"}"#,
                "Warning hi {Id}",
            ),
            // other numeric scales are left alone
            (r#"{"level":3,"msg":"hi"}"#, "level=3 hi"),
            // no level
            (r#"{"msg":"hi"}"#, "hi"),
        ] {
            assert_eq!(tokens(line), expected, "line {line}");
        }
    }

    #[test]
    fn docker_wrapped_json_is_unwrapped() {
        assert_eq!(
            tokens(
                r#"{"log":"{\"level\": \"fatal\", \"msg\": \"worker 3 died\"}\n","stream":"stdout"}"#
            ),
            "fatal worker <NUM> died"
        );
        assert_eq!(
            tokens(r#"{"log":"GET /users/3\n","stream":"stdout"}"#),
            "GET /users/<NUM>"
        );
    }

    #[test]
    fn a_known_prefix_makes_no_difference() {
        for prefix in [
            "",
            "web_1  | ",
            "2026-12-04T14:02:11.5Z ",
            "web_1  | 2026-12-04T14:02:11.5Z ",
            "[pod/web-7d9f/app] ",
            "2026-12-04T14:02:11.5Z stderr F ",
            "Dec  4 14:02:11 host app[71]: ",
            // The level says more than the name.
            "timeout-worker-1  | ",
        ] {
            for (object, expected) in [
                (
                    r#"{"level":"info","msg":"job 7 done"}"#,
                    "info job <NUM> done",
                ),
                (r#"{"level":50,"msg":"boom"}"#, "error boom"),
                (
                    r#"{"level":"info","msg":"done","err":"disk full"}"#,
                    "info+error done err=disk full",
                ),
            ] {
                assert_eq!(tokens(&format!("{prefix}{object}")), expected, "{prefix}");
            }
        }
        assert_eq!(tokens(r#"web_1 | {"msg":"up"}"#), "up");
        assert_eq!(
            tokens(r#"2026-12-04T14:02:11Z {"path":"/users/8"}"#),
            "path=/users/<NUM>"
        );
    }

    #[test]
    fn errors_outside_the_message_are_kept() {
        for (line, expected) in [
            (
                r#"{"level":"info","msg":"done","err":"disk full"}"#,
                "info+error done err=disk full",
            ),
            (
                r#"{"level":"info","msg":"done","error":{"code":7}}"#,
                "info+error done error.code=<NUM>",
            ),
            (
                r#"{"level":"info","msg":"done","outcome":"timeout"}"#,
                "info+error done outcome=timeout",
            ),
            (
                r#"{"level":"info","msg":"done","failed":true}"#,
                "info+error done failed=true",
            ),
            (
                r#"{"level":"crit","msg":"overheating"}"#,
                "crit+error overheating",
            ),
            (r#"{"msg":"worker panic"}"#, "+error worker panic"),
        ] {
            assert_eq!(tokens(line), expected, "line {line}");
        }
    }

    #[test]
    fn empty_error_fields_are_not_errors() {
        for value in ["null", "false", "0", "\"\"", "\"none\"", "[]", "{}"] {
            let line = format!(r#"{{"level":"info","msg":"done","error":{value}}}"#);
            assert_eq!(tokens(&line), "info done", "error={value}");
        }
    }

    #[test]
    fn without_a_message_all_fields_are_used() {
        assert_eq!(
            tokens(r#"{"level":"info","path":"/users/8","ms":12,"user":null}"#),
            "info ms=<NUM> path=/users/<NUM>"
        );
    }

    #[test]
    fn long_values_are_capped() {
        let words = "word ".repeat(5_000);
        let line = format!(r#"{{"level":"error","msg":"{words}","stacktrace":"{words}"}}"#);
        assert_eq!(
            tokenize_json(&line).unwrap().len(),
            1 + MAX_MESSAGE_WORDS + MAX_FIELD_WORDS
        );
    }

    #[test]
    fn other_lines_are_read_as_text() {
        for line in [
            "INFO started",
            "{not json}",
            r#"{"level":"info","msg":"cut o"#,
            r#"INFO {"a":1}"#,
            r#"ERROR payment failed {"level":"info","msg":"x"}"#,
            r#"order_shipped | {"id":7}"#,
            r#"payment_failed | {"msg":"order 7"}"#,
            r#"web_1 | {"level":"info","msg":"cut o"#,
            r#"web_1 | {"level":"info"} {"level":"info"}"#,
            r#"web_1 | started"#,
            "[1, 2]",
            "{}",
            r#"{"a":null}"#,
        ] {
            assert!(tokenize_json(line).is_none(), "line {line}");
        }
    }

    #[test]
    fn a_stack_trace_without_an_error_is_left_out() {
        let stack = r#"Stack (most recent call last):\n  File \"/app/main.py\", line 9, in <module>\n    fail_over()"#;
        for line in [
            format!(r#"{{"level":"INFO","message":"cache miss","stack_info":"{stack}"}}"#),
            format!(r#"{{"level":"INFO","message":"cache miss\n{stack}"}}"#),
        ] {
            let json = read_json(&line).unwrap();
            assert_eq!(json.tokens.join(" "), "INFO cache miss");
            assert_eq!(json.trace, None);
        }
    }

    #[test]
    fn a_stack_trace_in_a_field_is_reduced_to_its_error() {
        let stack =
            r"TypeError: x is null\n    at Array.map (<anonymous>)\n    at load (/app/a.js:4:2)";
        let java = r"java.io.IOException: closed\n\tat com.acme.Db.run(Db.java:8)\n";
        for (line, expected, location) in [
            (
                format!(
                    r#"{{"level":50,"msg":"request 7 failed","err":{{"type":"TypeError","message":"x is null","stack":"{stack}"}}}}"#
                ),
                "error request <NUM> failed err.stack=TypeError: x is null",
                "load (/app/a.js:4:2)",
            ),
            (
                format!(r#"{{"level":"ERROR","message":"save failed\n{java}"}}"#),
                "ERROR save failed java.io.IOException: closed",
                "com.acme.Db.run(Db.java:8)",
            ),
            (
                format!(r#"{{"level":"WARN","message":"retry","stack_trace":"{java}"}}"#),
                "WARN+error retry stack_trace=java.io.IOException: closed",
                "com.acme.Db.run(Db.java:8)",
            ),
        ] {
            let json = read_json(&line).unwrap();
            assert_eq!(json.tokens.join(" "), expected);
            assert_eq!(json.trace.unwrap().location.as_deref(), Some(location));
        }
        let plain = read_json(r#"{"level":"info","msg":"two\nlines"}"#).unwrap();
        assert_eq!(plain.trace, None);
    }
}
