//! A small, dependency-free syntax highlighter with Delta's One Dark colors. It works line by
//! line (carrying block-comment state), which is all a read-only viewer needs: keywords,
//! strings, numbers, comments, function calls, macros, types and properties.

use std::ops::Range;

use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Rust,
    JavaScript,
    Python,
    Go,
    C,
    Shell,
    PowerShell,
    Toml,
    Json,
    Yaml,
    Markdown,
    Plain,
}

impl Lang {
    pub fn from_path(path: &str) -> Lang {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
        let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        match ext {
            "rs" => Lang::Rust,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" | "java" | "kt" | "swift" | "cs" | "dart" | "scala" => {
                Lang::JavaScript
            }
            "py" | "pyi" | "rb" => Lang::Python,
            "go" => Lang::Go,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "m" | "mm" | "zig" => Lang::C,
            "sh" | "bash" | "zsh" | "fish" => Lang::Shell,
            "ps1" | "psm1" | "psd1" => Lang::PowerShell,
            "toml" | "ini" | "cfg" | "conf" => Lang::Toml,
            "json" | "jsonc" | "lock" => Lang::Json,
            "yml" | "yaml" => Lang::Yaml,
            "md" | "markdown" => Lang::Markdown,
            _ if name == "dockerfile" || name == "makefile" || name.starts_with(".bash") || name.starts_with(".zsh") => Lang::Shell,
            _ => Lang::Plain,
        }
    }

    /// Names used after ``` in Markdown code fences.
    pub fn from_fence(tag: &str) -> Lang {
        match tag.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Lang::Rust,
            "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "java" | "kotlin" | "swift" | "csharp" | "cs" => Lang::JavaScript,
            "py" | "python" | "ruby" | "rb" => Lang::Python,
            "go" => Lang::Go,
            "c" | "cpp" | "c++" | "objc" => Lang::C,
            "sh" | "bash" | "zsh" | "shell" | "console" => Lang::Shell,
            "powershell" | "ps1" | "pwsh" => Lang::PowerShell,
            "toml" | "ini" => Lang::Toml,
            "json" => Lang::Json,
            "yaml" | "yml" => Lang::Yaml,
            other => Lang::from_path(&format!("x.{other}")),
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if",
                "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct",
                "super", "trait", "true", "type", "unsafe", "use", "where", "while", "yield",
            ],
            Lang::JavaScript => &[
                "abstract",
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "false",
                "finally",
                "for",
                "from",
                "function",
                "if",
                "implements",
                "import",
                "in",
                "instanceof",
                "interface",
                "let",
                "new",
                "null",
                "of",
                "private",
                "protected",
                "public",
                "readonly",
                "return",
                "static",
                "super",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "type",
                "typeof",
                "undefined",
                "var",
                "void",
                "while",
                "yield",
                "fun",
                "val",
                "func",
                "override",
                "package",
            ],
            Lang::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "False",
                "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise",
                "return", "True", "try", "while", "with", "yield", "self", "end", "do", "module", "require", "nil",
            ],
            Lang::Go => &[
                "break",
                "case",
                "chan",
                "const",
                "continue",
                "default",
                "defer",
                "else",
                "fallthrough",
                "false",
                "for",
                "func",
                "go",
                "goto",
                "if",
                "import",
                "interface",
                "map",
                "nil",
                "package",
                "range",
                "return",
                "select",
                "struct",
                "switch",
                "true",
                "type",
                "var",
            ],
            Lang::C => &[
                "auto",
                "break",
                "case",
                "char",
                "class",
                "const",
                "continue",
                "default",
                "delete",
                "do",
                "double",
                "else",
                "enum",
                "extern",
                "false",
                "float",
                "for",
                "goto",
                "if",
                "include",
                "define",
                "inline",
                "int",
                "long",
                "namespace",
                "new",
                "nullptr",
                "private",
                "public",
                "return",
                "short",
                "signed",
                "sizeof",
                "static",
                "struct",
                "switch",
                "template",
                "this",
                "true",
                "typedef",
                "union",
                "unsigned",
                "using",
                "void",
                "volatile",
                "while",
                "pub",
                "fn",
            ],
            Lang::Shell => &[
                "if",
                "then",
                "else",
                "elif",
                "fi",
                "for",
                "in",
                "do",
                "done",
                "while",
                "until",
                "case",
                "esac",
                "function",
                "return",
                "export",
                "local",
                "readonly",
                "set",
                "unset",
                "source",
                "echo",
                "exit",
                "cd",
                "FROM",
                "RUN",
                "COPY",
                "CMD",
                "ENV",
                "WORKDIR",
                "ENTRYPOINT",
            ],
            Lang::PowerShell => &[
                "begin", "break", "catch", "class", "continue", "do", "else", "elseif", "end", "exit", "filter", "finally", "for",
                "foreach", "function", "if", "in", "param", "process", "return", "switch", "throw", "trap", "try", "until", "while",
            ],
            Lang::Toml | Lang::Json | Lang::Yaml => &["true", "false", "null"],
            Lang::Markdown | Lang::Plain => &[],
        }
    }

    fn line_comment(self) -> &'static [&'static str] {
        match self {
            Lang::Rust | Lang::JavaScript | Lang::Go | Lang::C => &["//"],
            Lang::Python | Lang::Shell | Lang::PowerShell | Lang::Toml | Lang::Yaml => &["#"],
            Lang::Json => &["//"],
            Lang::Markdown | Lang::Plain => &[],
        }
    }

    fn block_comment(self) -> Option<(&'static str, &'static str)> {
        match self {
            Lang::Rust | Lang::JavaScript | Lang::Go | Lang::C | Lang::Json => Some(("/*", "*/")),
            Lang::PowerShell => Some(("<#", "#>")),
            _ => None,
        }
    }
}

/// State carried from one line to the next.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct LineState {
    in_block_comment: bool,
}

/// Colored byte ranges of one line, and the state for the next line.
pub fn highlight_line(lang: Lang, line: &str, state: LineState) -> (Vec<(Range<usize>, u32)>, LineState) {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut state = state;
    let keywords = lang.keywords();

    if lang == Lang::Markdown {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            spans.push((0..line.len(), theme::FUNCTION));
        } else if trimmed.starts_with("```") {
            spans.push((0..line.len(), theme::COMMENT));
        }
        return (spans, state);
    }
    if lang == Lang::Plain {
        return (spans, state);
    }

    while i < bytes.len() {
        if state.in_block_comment {
            let (_, end) = lang.block_comment().unwrap_or(("", ""));
            match line[i..].find(end) {
                Some(pos) => {
                    let stop = i + pos + end.len();
                    spans.push((i..stop, theme::COMMENT));
                    i = stop;
                    state.in_block_comment = false;
                }
                None => {
                    spans.push((i..line.len(), theme::COMMENT));
                    return (spans, state);
                }
            }
            continue;
        }
        let rest = &line[i..];
        if let Some((start, _)) = lang.block_comment() {
            if rest.starts_with(start) {
                state.in_block_comment = true;
                let stop = i + start.len();
                spans.push((i..stop, theme::COMMENT));
                i = stop;
                continue;
            }
        }
        if lang.line_comment().iter().any(|c| rest.starts_with(c)) && !(lang == Lang::Shell && rest.starts_with("#!") && i > 0) {
            spans.push((i..line.len(), theme::COMMENT));
            break;
        }
        let c = bytes[i];
        if c == b'"' || c == b'\'' || c == b'`' {
            // Rust lifetimes ('a) are not strings.
            if c == b'\'' && lang == Lang::Rust && !is_char_literal(rest) {
                let end = i + 1 + ident_len(&line[i + 1..]);
                spans.push((i..end, theme::KEYWORD));
                i = end.max(i + 1);
                continue;
            }
            let end = string_end(line, i, c);
            spans.push((i..end, theme::STRING));
            i = end;
            continue;
        }
        if c.is_ascii_digit() {
            let end = i + line[i..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
                .count();
            // "1..2": the range dots are not part of the number.
            let end = line[i..end].find("..").map_or(end, |p| i + p);
            spans.push((i..end, theme::NUMBER));
            i = end.max(i + 1);
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || (c == b'$' && matches!(lang, Lang::Shell | Lang::PowerShell)) || c >= 0x80 {
            let len = if c == b'$' {
                1 + ident_len(&line[i + 1..])
            } else {
                ident_len(rest)
            };
            let len = len.max(next_char_len(rest));
            let word = &line[i..i + len];
            let after = line[i + len..].trim_start();
            let before = line[..i].trim_end();
            let color = if c == b'$' {
                Some(theme::PROPERTY)
            } else if keywords.contains(&word) {
                Some(theme::KEYWORD)
            } else if matches!(lang, Lang::Toml | Lang::Yaml)
                && i == line.len() - line.trim_start().len()
                && (after.starts_with('=') || after.starts_with(':'))
            {
                Some(theme::PROPERTY)
            } else if after.starts_with('(') || (lang == Lang::Rust && after.starts_with('!') && !after.starts_with("!=")) {
                Some(theme::FUNCTION)
            } else if before.ends_with('.') && !before.ends_with("..") {
                Some(theme::PROPERTY)
            } else if word.chars().next().is_some_and(|ch| ch.is_uppercase()) {
                if word.len() > 1 && word.chars().all(|ch| ch.is_uppercase() || ch == '_' || ch.is_ascii_digit()) {
                    Some(theme::NUMBER)
                } else {
                    Some(theme::TYPE)
                }
            } else if lang == Lang::Rust && after.starts_with("::") {
                Some(theme::TYPE)
            } else {
                None
            };
            if let Some(color) = color {
                let end = if lang == Lang::Rust && color == theme::FUNCTION && after.starts_with('!') {
                    i + len + 1
                } else {
                    i + len
                };
                spans.push((i..end, color));
                i = end;
            } else {
                i += len;
            }
            continue;
        }
        i += next_char_len(rest);
    }
    (spans, state)
}

fn is_char_literal(rest: &str) -> bool {
    // 'x', '\n', '\''
    let b = rest.as_bytes();
    if b.len() >= 3 && b[1] == b'\\' {
        return rest[2..].find('\'').is_some_and(|p| p <= 8);
    }
    let mut chars = rest[1..].chars();
    chars.next().is_some() && chars.next() == Some('\'')
}

fn ident_len(s: &str) -> usize {
    s.char_indices()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
        .map_or(s.len(), |(i, _)| i)
}

fn next_char_len(s: &str) -> usize {
    s.chars().next().map_or(1, char::len_utf8)
}

fn string_end(line: &str, start: usize, quote: u8) -> usize {
    let bytes = line.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    line.len()
}

/// A line's text and its colored byte ranges.
pub type HighlightedLine = (String, Vec<(Range<usize>, u32)>);

/// Highlights a whole text, one entry per line (lines split on '\n', '\r' dropped).
pub fn highlight_text(lang: Lang, text: &str) -> Vec<HighlightedLine> {
    let mut state = LineState::default();
    text.split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line).replace('\t', "    ");
            let (spans, next) = highlight_line(lang, &line, state);
            state = next;
            (line, spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colored<'a>(line: &'a str, spans: &[(Range<usize>, u32)], color: u32) -> Vec<&'a str> {
        spans.iter().filter(|(_, c)| *c == color).map(|(r, _)| &line[r.clone()]).collect()
    }

    #[test]
    fn rust_line_like_the_screenshot() {
        let line = "pub fn is_valid_id(id: &str) -> bool { id.len() == 9 && format!(\"{}\", 'a') }";
        let (spans, _) = highlight_line(Lang::Rust, line, LineState::default());
        assert_eq!(colored(line, &spans, theme::KEYWORD), vec!["pub", "fn"]);
        assert_eq!(colored(line, &spans, theme::FUNCTION), vec!["is_valid_id", "len", "format!"]);
        assert_eq!(colored(line, &spans, theme::NUMBER), vec!["9"]);
        assert_eq!(colored(line, &spans, theme::STRING), vec!["\"{}\"", "'a'"]);
    }

    #[test]
    fn block_comments_span_lines_and_ranges_stay_out_of_numbers() {
        let lines = highlight_text(Lang::Rust, "/* a\nb */ let x = 1..2;");
        assert_eq!(lines[0].1, vec![(0..2, theme::COMMENT), (2..4, theme::COMMENT)]);
        assert_eq!(colored(&lines[1].0, &lines[1].1, theme::NUMBER), vec!["1", "2"]);
    }
}
