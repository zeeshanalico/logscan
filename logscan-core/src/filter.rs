//! Which lines of a log are read.
//!
//! A filter is applied before the lines are grouped, so the patterns, their counts and their ids
//! are those of the lines that pass. The same filter must be given to see the lines of a pattern.

use crate::summary::Severity;

/// Which lines of a log are read. Without anything set, all of them are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Read only lines that contain one of these texts. Upper and lower case differ.
    pub grep: Vec<String>,
    /// Leave out lines that contain one of these texts.
    pub exclude: Vec<String>,
    /// Read only lines of this level or a worse one.
    pub level: Option<Level>,
    /// Read only lines from this time on, written like the time for a comparison. The logs must
    /// have timestamps then, and lines of a file without them are not read.
    pub from: Option<String>,
    /// Read only lines before this time.
    pub until: Option<String>,
}

/// How bad a line looks. Logs don't agree on where the level is written, so this is what the
/// words of the line say, which is also what marks a pattern with `!`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Warning,
    Error,
}

impl Filter {
    /// Does it leave every line in?
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    /// Is an entry with these lines read? A stack trace is read whole or not at all.
    pub(crate) fn keeps<'a>(
        &self,
        severity: Severity,
        lines: impl Iterator<Item = &'a str> + Clone,
    ) -> bool {
        let level = match self.level {
            None => true,
            Some(Level::Warning) => severity.flagged || severity.warning,
            Some(Level::Error) => severity.flagged,
        };
        let has = |texts: &[String]| {
            let mut lines = lines.clone();
            lines.any(|line| texts.iter().any(|text| line.contains(text.as_str())))
        };
        level && (self.grep.is_empty() || has(&self.grep)) && !has(&self.exclude)
    }

    /// Does it leave lines out by their time?
    pub(crate) fn has_times(&self) -> bool {
        self.from.is_some() || self.until.is_some()
    }

    /// What to tell the reader of a summary, who must not take it for the whole log. The
    /// [`Timeline`](crate::timeline::Timeline) says which times were read.
    pub(crate) fn note(&self) -> Option<String> {
        let quoted = |texts: &[String]| -> String {
            let texts: Vec<String> = texts.iter().map(|text| format!("{text:?}")).collect();
            texts.join(" or ")
        };
        let mut parts = Vec::new();
        match self.level {
            Some(Level::Error) => parts.push("that look like errors".to_string()),
            Some(Level::Warning) => parts.push("that look like errors or warnings".to_string()),
            None => {}
        }
        if !self.grep.is_empty() {
            parts.push(format!("that contain {}", quoted(&self.grep)));
        }
        if !self.exclude.is_empty() {
            parts.push(format!("without {}", quoted(&self.exclude)));
        }
        if parts.is_empty() {
            return None;
        }
        // "lines that contain "a", without "b", were read"
        let commas = parts.len() > 1;
        let end = if commas { "," } else { "" };
        Some(format!("Only lines {}{end} were read.", parts.join(", ")))
    }
}
