//! Which files the patterns are from, when several files are analyzed together.

use std::cmp::Reverse;

use serde::Serialize;

use crate::drain::Cluster;
use crate::files::Logs;
use crate::summary::{group_digits, tokens, write_raw};

/// List the files that have a pattern most often, but no more than this.
const MAX_MOST: usize = 5;
/// The list of all files gets 1 in this many tokens of the budget.
const BUDGET_SHARE: usize = 10;

/// The files that were analyzed.
#[derive(Debug, Clone, Serialize)]
pub struct Files {
    pub count: usize,
    /// The ones with the most lines, as many as fit the token budget. They are in the order in
    /// which they were written, if the log times tell.
    pub list: Vec<FileLines>,
    /// Lines in the files that are not in the list.
    pub other_lines: u64,
    /// What the paths of all files start with.
    #[serde(skip)]
    folder: String,
}

/// Lines in a file, not counting blank ones.
#[derive(Debug, Clone, Serialize)]
pub struct FileLines {
    pub path: String,
    pub lines: u64,
}

/// How often a pattern is in a file.
#[derive(Debug, Clone, Serialize)]
pub struct FileCount {
    pub path: String,
    pub count: u64,
}

/// Where the lines of one pattern are.
#[derive(Debug, Clone, Serialize)]
pub struct PatternFiles {
    /// The file in which the pattern first appeared.
    pub first: String,
    /// How many files have the pattern.
    pub count: usize,
    /// Up to 5 files that have the pattern most often.
    pub most: Vec<FileCount>,
    /// `first`, without the folder that all files are in.
    #[serde(skip)]
    name: String,
}

impl PatternFiles {
    /// `in api.log` or `in 3 files`
    pub(crate) fn describe(&self) -> String {
        if self.count == 1 {
            format!("in {}", self.name)
        } else {
            format!("in {} files", self.count)
        }
    }

    /// Follows the number of the first line: ` of api.log, in 3 files`
    pub(crate) fn describe_first(&self) -> String {
        if self.count == 1 {
            format!(" of {}", self.name)
        } else {
            format!(" of {}, in {} files", self.name, self.count)
        }
    }
}

/// The names of files that are analyzed together.
pub(crate) struct Names {
    names: Vec<String>,
    folder: String,
}

impl Names {
    /// `None` if the output doesn't have to say which file it is about.
    pub fn of(logs: &Logs) -> Option<Self> {
        if !logs.are_named() {
            return None;
        }
        let names: Vec<String> = logs.files.iter().map(|f| f.name.clone()).collect();
        let folder = common_folder(&names).to_string();
        Some(Names { names, folder })
    }

    pub fn path(&self, file: usize) -> &str {
        &self.names[file]
    }

    /// The path without the folder that all files are in.
    pub fn short(&self, file: usize) -> &str {
        &self.names[file][self.folder.len()..]
    }

    pub fn pattern(&self, c: &Cluster) -> PatternFiles {
        let first = self.names[c.places.first].clone();
        PatternFiles {
            name: self.short(c.places.first).to_string(),
            first,
            count: c.places.counts.len(),
            most: self.most(c),
        }
    }

    fn most(&self, c: &Cluster) -> Vec<FileCount> {
        let mut counts: Vec<(usize, u64)> =
            c.places.counts.iter().map(|(f, n)| (*f, n.count)).collect();
        counts.sort_by_key(|&(file, count)| (Reverse(count), file));
        counts.truncate(MAX_MOST);
        let most = counts.into_iter().map(|(file, count)| FileCount {
            path: self.names[file].clone(),
            count,
        });
        most.collect()
    }

    /// The list of files, for an output of `max_tokens`.
    pub fn files(&self, clusters: &[Cluster], max_tokens: usize) -> Files {
        let mut lines = vec![0; self.names.len()];
        for c in clusters {
            for (&file, n) in &c.places.counts {
                lines[file] += n.lines;
            }
        }
        let mut order: Vec<usize> = (0..lines.len()).collect();
        order.sort_by_key(|&file| Reverse(lines[file]));
        let mut spent = 0;
        order.retain(|&file| {
            spent += tokens(self.names[file].len() - self.folder.len() + 22);
            spent <= max_tokens / BUDGET_SHARE
        });
        order.sort_unstable();

        let list: Vec<FileLines> = order
            .iter()
            .map(|&file| FileLines {
                path: self.names[file].clone(),
                lines: lines[file],
            })
            .collect();
        Files {
            count: lines.len(),
            other_lines: lines.iter().sum::<u64>() - list.iter().map(|f| f.lines).sum::<u64>(),
            list,
            folder: self.folder.clone(),
        }
    }

    /// Raw example lines, under the names of their files.
    pub fn write_examples(&self, out: &mut String, c: &Cluster) {
        let mut start = 0;
        for files in c.places.examples.chunk_by(|a, b| a == b) {
            let end = start + files.len();
            out.push_str(&format!("{}:\n", self.names[files[0]]));
            write_raw(out, &c.examples[start..end]);
            start = end;
        }
    }

    /// `in 7 files: a.log 90x, b.log 12x and 5 more` or `only in a.log`
    pub fn render_counts(&self, c: &Cluster) -> String {
        let most = self.most(c);
        let count = c.places.counts.len();
        let shown: Vec<String> = most
            .iter()
            .map(|f| format!("{} {}x", f.path, group_digits(f.count)))
            .collect();
        let mut out = match count {
            1 => format!("only in {}", most[0].path),
            _ => format!("in {count} files: {}", shown.join(", ")),
        };
        if count > shown.len() {
            out.push_str(&format!(" and {} more", count - shown.len()));
        }
        out
    }
}

/// The part of the output that says what was read. Empty for a single file without notes.
pub(crate) fn render_files(files: Option<&Files>, notes: &[String]) -> String {
    let mut out = String::new();
    if let Some(files) = files {
        out.push_str(&match files.folder.as_str() {
            "" => "\nFiles:\n".to_string(),
            folder => format!("\nFiles in {folder}:\n"),
        });
        for f in &files.list {
            let name = f.path.strip_prefix(&files.folder).unwrap_or(&f.path);
            out.push_str(&format!("  {:>11} lines  {name}\n", group_digits(f.lines)));
        }
        let others = files.count - files.list.len();
        if others > 0 {
            let lines = group_digits(files.other_lines);
            out.push_str(&format!("  {lines:>11} lines  in {others} other files\n"));
        }
    }
    if !notes.is_empty() {
        out.push('\n');
    }
    for note in notes {
        out.push_str(&format!("Note: {note}\n"));
    }
    out
}

/// The longest folder that all paths are in, with its final separator.
fn common_folder(paths: &[String]) -> &str {
    let is_separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let Some(first) = paths.first() else {
        return "";
    };
    let mut folder = first.as_str();
    loop {
        let Some(end) = folder.rfind(is_separator) else {
            return "";
        };
        if paths.iter().all(|p| p.starts_with(&folder[..=end])) {
            return &folder[..=end];
        }
        folder = &folder[..end];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_that_all_files_share() {
        for (paths, expected) in [
            (&["logs/api.log", "logs/app/web.log"][..], "logs/"),
            (&["logs/api.log", "logs2/api.log"], ""),
            (&["/a/b/c.log", "/a/bc/d.log"], "/a/"),
            (&["/a.log", "/b/c.log"], "/"),
            (&["a.log", "-"], ""),
            (&["logs/a.log"], "logs/"),
        ] {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            assert_eq!(common_folder(&paths), expected);
        }
    }
}
