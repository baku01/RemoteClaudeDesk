//! `grep` and `glob` on the host, with ripgrep's crates: hidden files and whatever .gitignore
//! excludes are skipped, as in opencode's and Claude Code's tools of the same names. Cheaper
//! than reading whole files or listing folder after folder.

use std::io::BufRead as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;

const DEFAULT_GREP_LIMIT: usize = 100;
const DEFAULT_GLOB_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;
const MAX_MATCH_CHARS: usize = 300;
/// A search of a whole disk must not hold the session.
const MAX_TIME: Duration = Duration::from_secs(20);
/// Larger files are skipped by `grep` (logs, dumps).
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub struct GrepQuery<'a> {
    pub pattern: &'a str,
    pub include: Option<&'a str>,
    pub literal: bool,
    pub ignore_case: bool,
    pub limit: Option<usize>,
}

/// `path:line: text` per match, paths relative to `dir`.
pub fn grep(dir: &Path, q: &GrepQuery) -> Result<String> {
    let pattern = if q.literal {
        regex::escape(q.pattern)
    } else {
        q.pattern.to_string()
    };
    let re = RegexBuilder::new(&pattern)
        .case_insensitive(q.ignore_case)
        .build()
        .context("invalid regular expression (set literal to search plain text)")?;
    let include = q.include.map(matcher).transpose()?;
    let limit = q.limit.unwrap_or(DEFAULT_GREP_LIMIT).clamp(1, MAX_LIMIT);
    let started = Instant::now();
    let (mut out, mut count, mut files) = (String::new(), 0usize, 0usize);
    let mut stopped = None;
    'walk: for entry in WalkBuilder::new(dir).build().flatten() {
        if started.elapsed() > MAX_TIME {
            stopped = Some(format!("search stopped after {} s", MAX_TIME.as_secs()));
            break;
        }
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file()) || entry.metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
            continue;
        }
        let rel = path.strip_prefix(dir).unwrap_or(path);
        if include.as_ref().is_some_and(|m| !matches(m, rel)) {
            continue;
        }
        let Ok(file) = std::fs::File::open(path) else { continue };
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        let mut number = 0usize;
        let mut in_file = false;
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            number += 1;
            // Binary files: skip at the first NUL.
            if line.contains(&0) {
                break;
            }
            let text = crate::text::decode_line(&line);
            let text = text.trim_end_matches(['\n', '\r']);
            if re.is_match(text) {
                if count == limit {
                    stopped = Some(format!("showing the first {limit} matches; narrow the search or raise limit"));
                    break 'walk;
                }
                let shown: String = text.trim().chars().take(MAX_MATCH_CHARS).collect();
                out.push_str(&format!("{}:{number}: {shown}\n", slash_path(rel)));
                count += 1;
                in_file = true;
            }
        }
        files += usize::from(in_file);
    }
    if count == 0 {
        return Ok(match stopped {
            Some(why) => format!("No matches ({why})."),
            None => "No matches.".into(),
        });
    }
    out.push_str(&format!("\n{count} match(es) in {files} file(s)"));
    if let Some(why) = stopped {
        out.push_str(&format!(" ({why})"));
    }
    Ok(out)
}

/// Matching paths relative to `dir`, newest first (what was just worked on comes up top).
pub fn glob(dir: &Path, pattern: &str, limit: Option<usize>) -> Result<String> {
    let m = matcher(pattern)?;
    let limit = limit.unwrap_or(DEFAULT_GLOB_LIMIT).clamp(1, MAX_LIMIT);
    let started = Instant::now();
    let mut found = Vec::new();
    let mut stopped = None;
    for entry in WalkBuilder::new(dir).build().flatten() {
        if started.elapsed() > MAX_TIME {
            stopped = Some(format!("search stopped after {} s", MAX_TIME.as_secs()));
            break;
        }
        let path = entry.path();
        let rel = path.strip_prefix(dir).unwrap_or(path);
        if rel.as_os_str().is_empty() || !matches(&m, rel) {
            continue;
        }
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
        let dir = entry.file_type().is_some_and(|t| t.is_dir());
        found.push((modified, slash_path(rel), dir));
    }
    if found.is_empty() {
        return Ok("No files found.".into());
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = found.len();
    let mut out: String = found
        .iter()
        .take(limit)
        .map(|(_, p, dir)| if *dir { format!("{p}/\n") } else { format!("{p}\n") })
        .collect();
    if total > limit {
        out.push_str(&format!("\n({limit} of {total} shown; narrow the pattern or raise limit)"));
    }
    if let Some(why) = stopped {
        out.push_str(&format!("\n({why})"));
    }
    Ok(out)
}

/// A pattern without a slash matches the file name anywhere (`*.rs`), as in .gitignore.
fn matcher(pattern: &str) -> Result<GlobMatcher> {
    let pattern = pattern.trim().trim_start_matches("./");
    let full = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    // `*` stays within one folder; `**` crosses them.
    let glob = GlobBuilder::new(&full).literal_separator(true).build();
    Ok(glob.with_context(|| format!("invalid glob {pattern}"))?.compile_matcher())
}

fn slash_path(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn matches(m: &GlobMatcher, rel: &Path) -> bool {
    // Globs use `/`; Windows paths use `\`.
    m.is_match(slash_path(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {\n    let total = 1;\n}\n").unwrap();
        std::fs::write(root.join("src/deep/lib.rs"), "pub fn total() {}\n").unwrap();
        std::fs::write(root.join("notes.txt"), "Total: 3\n").unwrap();
        std::fs::write(root.join("blob.bin"), b"total\0\x01").unwrap();
        dir
    }

    #[test]
    fn grep_finds_lines_with_numbers() {
        let dir = tree();
        let q = |pattern, include, ignore_case| GrepQuery {
            pattern,
            include,
            literal: false,
            ignore_case,
            limit: None,
        };
        let out = grep(dir.path(), &q("total", None, false)).unwrap();
        assert!(out.contains("src/main.rs:2: let total = 1;"), "{out}");
        assert!(out.contains("src/deep/lib.rs:1:"), "{out}");
        assert!(!out.contains("notes.txt") && !out.contains("blob.bin"), "{out}");
        let out = grep(dir.path(), &q("total", Some("*.txt"), true)).unwrap();
        assert!(out.starts_with("notes.txt:1: Total: 3"), "{out}");
        assert!(grep(dir.path(), &q("(", None, false)).is_err());
        let literal = GrepQuery {
            pattern: "main(",
            include: None,
            literal: true,
            ignore_case: false,
            limit: Some(5),
        };
        assert!(grep(dir.path(), &literal).unwrap().contains("src/main.rs:1:"));
    }

    #[test]
    fn glob_matches_names_anywhere_and_paths() {
        let dir = tree();
        let out = glob(dir.path(), "*.rs", None).unwrap();
        assert!(out.contains("src/main.rs") && out.contains("src/deep/lib.rs"), "{out}");
        let out = glob(dir.path(), "src/*.rs", None).unwrap();
        assert!(out.contains("src/main.rs") && !out.contains("lib.rs"), "{out}");
        assert_eq!(glob(dir.path(), "*.xlsx", None).unwrap(), "No files found.");
    }
}
