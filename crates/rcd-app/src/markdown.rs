//! Dependency-free Markdown parser and GPUI renderer for Claude's responses:
//! headings, paragraphs, bullet/numbered lists, blockquotes, horizontal rules, tables,
//! syntax-highlighted code fences with copy buttons, and inline bold/italic/code/links
//! (nested, as in `**`code`**`) — all selectable with the mouse via `SelectableText`.

use std::ops::Range;

use gpui::{
    div, prelude::*, px, AnyElement, ClipboardItem, Entity, FontStyle, FontWeight, HighlightStyle, StrikethroughStyle, UnderlineStyle,
    WeakEntity,
};

use crate::highlight::{highlight_text, Lang};
use crate::icons::{icon, Icon};
use crate::selectable_text::{selection_key, SelectableText, TextSelection};
use crate::theme::{self, color};
use crate::ui::Ellipsis as _;
use crate::workspace::Workspace;

#[derive(Debug, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    ListItem {
        marker: String,
        text: String,
        indent: usize,
    },
    Quote(String),
    Code {
        lang_tag: String,
        body: String,
    },
    Rule,
    /// A GitHub table: the header row, then the body rows (each padded to the header's width).
    Table {
        header: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

pub fn parse_blocks(input: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut para = String::new();
    let mut quote = String::new();
    let mut code: Option<(String, String)> = None;

    let flush_para = |para: &mut String, blocks: &mut Vec<Block>| {
        let trimmed = para.trim();
        if !trimmed.is_empty() {
            blocks.push(Block::Paragraph(trimmed.to_string()));
        }
        para.clear();
    };
    let flush_quote = |quote: &mut String, blocks: &mut Vec<Block>| {
        let trimmed = quote.trim();
        if !trimmed.is_empty() {
            blocks.push(Block::Quote(trimmed.to_string()));
        }
        quote.clear();
    };

    let lines: Vec<&str> = input.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut table: Option<(Vec<String>, Vec<Vec<String>>)> = None;
    let mut skip_delimiter = false;

    for (line_ix, &line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();

        if skip_delimiter {
            skip_delimiter = false;
            continue;
        }
        if code.is_none() {
            if table.is_some() {
                if let Some(mut cells) = table_cells(trimmed) {
                    if let Some((header, rows)) = table.as_mut() {
                        cells.resize(header.len(), String::new());
                        rows.push(cells);
                    }
                    continue;
                }
                if let Some((header, rows)) = table.take() {
                    blocks.push(Block::Table { header, rows });
                }
            } else if let Some(header) = table_cells(trimmed) {
                let delimiter = lines.get(line_ix + 1).map(|l| l.trim());
                if delimiter.is_some_and(|d| is_table_delimiter(d, header.len())) {
                    flush_para(&mut para, &mut blocks);
                    flush_quote(&mut quote, &mut blocks);
                    table = Some((header, Vec::new()));
                    skip_delimiter = true;
                    continue;
                }
            }
        }

        if let Some((tag, body)) = &mut code {
            if trimmed.starts_with("```") {
                blocks.push(Block::Code {
                    lang_tag: tag.clone(),
                    body: body.trim_end_matches('\n').to_string(),
                });
                code = None;
            } else {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(line);
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_para(&mut para, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            code = Some((rest.trim().to_string(), String::new()));
            continue;
        }

        if trimmed.is_empty() {
            flush_para(&mut para, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            continue;
        }

        if is_horizontal_rule(trimmed) {
            flush_para(&mut para, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            blocks.push(Block::Rule);
            continue;
        }

        if let Some((level, text)) = parse_heading(trimmed) {
            flush_para(&mut para, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            blocks.push(Block::Heading {
                level,
                text: text.to_string(),
            });
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix('>') {
            flush_para(&mut para, &mut blocks);
            if !quote.is_empty() {
                quote.push('\n');
            }
            quote.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            continue;
        } else {
            flush_quote(&mut quote, &mut blocks);
        }

        if let Some((indent, marker, text)) = parse_list_item(line) {
            flush_para(&mut para, &mut blocks);
            blocks.push(Block::ListItem {
                marker,
                text: text.to_string(),
                indent,
            });
            continue;
        }

        if !para.is_empty() {
            para.push('\n');
        }
        para.push_str(line);
    }

    if let Some((tag, body)) = code {
        blocks.push(Block::Code {
            lang_tag: tag,
            body: body.trim_end_matches('\n').to_string(),
        });
    }
    if let Some((header, rows)) = table {
        blocks.push(Block::Table { header, rows });
    }
    flush_quote(&mut quote, &mut blocks);
    flush_para(&mut para, &mut blocks);
    blocks
}

/// The cells of a table row (`| a | b |`), or `None` when the line is not one.
fn table_cells(trimmed: &str) -> Option<Vec<String>> {
    let row = trimmed.trim_end();
    let inner = row.strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    if inner.trim().is_empty() {
        return None;
    }
    // `\|` is a pipe inside a cell, not a border.
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '|' => cells.push(std::mem::take(&mut cell).trim().to_string()),
            c => cell.push(c),
        }
    }
    cells.push(cell.trim().to_string());
    Some(cells)
}

/// `|---|:---:|` under a header with as many columns.
fn is_table_delimiter(trimmed: &str, columns: usize) -> bool {
    let Some(cells) = table_cells(trimmed) else {
        return false;
    };
    cells.len() == columns
        && cells.iter().all(|c| {
            let c = c.trim_start_matches(':').trim_end_matches(':');
            !c.is_empty() && c.chars().all(|ch| ch == '-')
        })
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    chars.len() >= 3 && (chars.iter().all(|&c| c == '-') || chars.iter().all(|&c| c == '*') || chars.iter().all(|&c| c == '_'))
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=4).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if let Some(text) = rest.strip_prefix(' ') {
            return Some((hashes as u8, text.trim()));
        }
    }
    None
}

fn parse_list_item(line: &str) -> Option<(usize, String, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    let trimmed = &line[spaces..];
    let indent = (spaces / 2).min(4);
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(bullet) {
            return Some((indent, "•".into(), rest));
        }
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let after = &trimmed[digits..];
        if let Some(rest) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some((indent, format!("{}.", &trimmed[..digits]), rest));
        }
    }
    None
}

/// The style of inline `code`. `SelectableText` sets this background in the code font.
pub fn inline_code_style() -> HighlightStyle {
    HighlightStyle {
        color: Some(color(theme::TEXT_BRIGHT)),
        background_color: Some(color(theme::INLINE_CODE_BG)),
        ..Default::default()
    }
}

/// Parses inline markdown (`**bold**`, `*italic*`, `` `code` ``, `~~strike~~`, `[text](url)`)
/// into clean display text and sorted, non-overlapping GPUI `HighlightStyle` spans. Bold,
/// italic, strikethrough and link text are parsed again inside, so `` **`x`** `` is bold code.
pub fn parse_inline(input: &str) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
    let mut out = String::with_capacity(input.len());
    let mut spans: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    // Appends `inner` parsed as inline markdown, with `outer` under its own styles.
    let nested = |inner: &str, outer: HighlightStyle, out: &mut String, spans: &mut Vec<(Range<usize>, HighlightStyle)>| {
        let base = out.len();
        let (text, inner_spans) = parse_inline(inner);
        out.push_str(&text);
        let mut at = 0;
        for (range, style) in inner_spans {
            if at < range.start {
                spans.push((base + at..base + range.start, outer));
            }
            spans.push((base + range.start..base + range.end, outer.highlight(style)));
            at = range.end;
        }
        if at < text.len() {
            spans.push((base + at..base + text.len(), outer));
        }
    };

    while i < bytes.len() {
        let rest = &input[i..];

        // Inline code: `code`
        if bytes[i] == b'`' {
            if let Some(end_rel) = rest[1..].find('`') {
                let inner = &rest[1..1 + end_rel];
                if !inner.is_empty() && !inner.contains('\n') {
                    let start = out.len();
                    out.push_str(inner);
                    spans.push((start..out.len(), inline_code_style()));
                    i += 1 + end_rel + 1;
                    continue;
                }
            }
        }

        // Bold: **text**
        if let Some(after_bold) = rest.strip_prefix("**") {
            if let Some(end_rel) = after_bold.find("**") {
                let inner = &after_bold[..end_rel];
                if !inner.is_empty() && !inner.starts_with(' ') {
                    let bold = HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        color: Some(color(theme::TEXT_BRIGHT)),
                        ..Default::default()
                    };
                    nested(inner, bold, &mut out, &mut spans);
                    i += 2 + end_rel + 2;
                    continue;
                }
            }
        }

        // Strikethrough: ~~text~~
        if let Some(after_strike) = rest.strip_prefix("~~") {
            if let Some(end_rel) = after_strike.find("~~") {
                let inner = &after_strike[..end_rel];
                if !inner.is_empty() {
                    let strike = HighlightStyle {
                        color: Some(color(theme::MUTED)),
                        strikethrough: Some(StrikethroughStyle {
                            thickness: px(1.),
                            color: Some(color(theme::MUTED)),
                        }),
                        ..Default::default()
                    };
                    nested(inner, strike, &mut out, &mut spans);
                    i += 2 + end_rel + 2;
                    continue;
                }
            }
        }

        // Link: [label](url)
        if bytes[i] == b'[' {
            if let Some(close_bracket) = rest[1..].find(']') {
                let after = &rest[1 + close_bracket + 1..];
                if let Some(after_open) = after.strip_prefix('(') {
                    if let Some(close_paren) = after_open.find(')') {
                        let label = &rest[1..1 + close_bracket];
                        let url = &after_open[..close_paren];
                        if !label.is_empty() && !url.contains('\n') {
                            let link = HighlightStyle {
                                color: Some(color(theme::ACCENT)),
                                underline: Some(UnderlineStyle {
                                    thickness: px(1.),
                                    color: Some(color(theme::ACCENT)),
                                    wavy: false,
                                }),
                                ..Default::default()
                            };
                            nested(label, link, &mut out, &mut spans);
                            i += 1 + close_bracket + 1 + 1 + close_paren + 1;
                            continue;
                        }
                    }
                }
            }
        }

        // Italic: *text* (avoid matching list bullets or empty **)
        if bytes[i] == b'*' && !rest.starts_with("**") {
            if let Some(end_rel) = rest[1..].find('*') {
                let inner = &rest[1..1 + end_rel];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') && !inner.contains('\n') {
                    let italic = HighlightStyle {
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    };
                    nested(inner, italic, &mut out, &mut spans);
                    i += 1 + end_rel + 1;
                    continue;
                }
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, spans)
}

/// Renders Markdown into GPUI elements where every text block and code fence is mouse-selectable.
pub fn render_markdown(item_ix: usize, text: &str, ws: &WeakEntity<Workspace>, selection: &Entity<TextSelection>) -> AnyElement {
    let blocks = parse_blocks(text);
    let mut elements: Vec<AnyElement> = Vec::with_capacity(blocks.len());

    for (block_ix, block) in blocks.into_iter().enumerate() {
        let sel_id = selection_key(("md", item_ix, block_ix));
        let el = match block {
            Block::Heading { level, text } => {
                let (plain, hl) = parse_inline(&text);
                let (size, lh, pt) = match level {
                    1 => (px(18.), px(26.), px(6.)),
                    2 => (px(16.), px(24.), px(5.)),
                    3 => (px(15.), px(22.), px(4.)),
                    _ => (px(14.), px(21.), px(3.)),
                };
                div()
                    .pt(pt)
                    .text_size(size)
                    .line_height(lh)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child(SelectableText::new(sel_id, plain, selection.clone()).with_highlights(hl))
                    .into_any_element()
            }
            Block::Paragraph(text) => {
                let (plain, hl) = parse_inline(&text);
                div()
                    .text_size(theme::PROSE_TEXT)
                    .line_height(px(23.))
                    .text_color(color(theme::TEXT))
                    .child(SelectableText::new(sel_id, plain, selection.clone()).with_highlights(hl))
                    .into_any_element()
            }
            Block::ListItem { marker, text, indent } => {
                let (plain, hl) = parse_inline(&text);
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .pl(px(8. + indent as f32 * 16.))
                    .text_size(theme::PROSE_TEXT)
                    .line_height(px(23.))
                    .child(div().flex_none().min_w(px(14.)).text_color(color(theme::ACCENT)).child(marker))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(color(theme::TEXT))
                            .child(SelectableText::new(sel_id, plain, selection.clone()).with_highlights(hl)),
                    )
                    .into_any_element()
            }
            Block::Quote(text) => {
                let (plain, hl) = parse_inline(&text);
                div()
                    .pl(px(12.))
                    .py(px(4.))
                    .border_l_2()
                    .border_color(color(theme::ACCENT))
                    .bg(color(theme::CARD))
                    .rounded_r(px(4.))
                    .text_size(theme::PROSE_TEXT)
                    .line_height(px(22.))
                    .text_color(color(theme::MUTED))
                    .child(SelectableText::new(sel_id, plain, selection.clone()).with_highlights(hl))
                    .into_any_element()
            }
            Block::Rule => div().w_full().h(px(1.)).my(px(4.)).bg(color(theme::BORDER)).into_any_element(),
            Block::Table { header, rows } => render_table(item_ix, block_ix, &header, &rows, selection),
            Block::Code { lang_tag, body } => {
                let lang = Lang::from_fence(&lang_tag);
                let label = if lang_tag.is_empty() { "código".to_string() } else { lang_tag };
                render_selectable_code_card(
                    sel_id,
                    ("md-copy", item_ix * 1000 + block_ix),
                    &label,
                    lang,
                    &body,
                    None,
                    ws,
                    selection,
                )
            }
        };
        elements.push(el);
    }

    div().flex().flex_col().gap(px(8.)).children(elements).into_any_element()
}

/// A table whose columns share the width by how much text they hold, wrapping inside each
/// cell instead of running off the pane.
fn render_table(item_ix: usize, block_ix: usize, header: &[String], rows: &[Vec<String>], selection: &Entity<TextSelection>) -> AnyElement {
    let weights: Vec<f32> = (0..header.len())
        .map(|c| {
            let widest = std::iter::once(header.get(c))
                .chain(rows.iter().map(|r| r.get(c)))
                .flatten()
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0);
            (widest as f32).clamp(4., 48.)
        })
        .collect();
    let row = |row_ix: usize, cells: &[String], head: bool| {
        div()
            .flex()
            .w_full()
            .when(head, |d| d.bg(color(theme::BAR)))
            .when(row_ix > 0, |d| d.border_t_1().border_color(color(theme::BORDER)))
            .children(cells.iter().enumerate().map(|(c, cell)| {
                let (plain, hl) = parse_inline(cell);
                let sel_id = selection_key(("md-cell", item_ix, block_ix, row_ix, c));
                let mut td = div()
                    .flex_basis(px(0.))
                    .min_w_0()
                    .px(px(10.))
                    .py(px(6.))
                    .when(c > 0, |d| d.border_l_1().border_color(color(theme::BORDER)))
                    .when(head, |d| d.font_weight(FontWeight::SEMIBOLD).text_color(color(theme::TEXT_BRIGHT)))
                    .child(SelectableText::new(sel_id, plain, selection.clone()).with_highlights(hl));
                td.style().flex_grow = Some(weights.get(c).copied().unwrap_or(4.));
                td
            }))
    };
    div()
        .flex()
        .flex_col()
        .rounded(px(6.))
        .border_1()
        .border_color(color(theme::BORDER))
        .overflow_hidden()
        .text_size(px(13.))
        .line_height(px(19.))
        .text_color(color(theme::TEXT))
        .child(row(0, header, true))
        .children(rows.iter().enumerate().map(|(r, cells)| row(r + 1, cells.as_slice(), false)))
        .into_any_element()
}

/// Builds a multi-line syntax-highlighted string + merged GPUI `HighlightStyle` spans so the
/// entire code block is selectable across lines in a single drag.
pub fn highlighted_multiline(lang: Lang, text: &str) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
    let lines = highlight_text(lang, text);
    let mut joined = String::with_capacity(text.len());
    let mut highlights = Vec::new();
    for (ix, (line, spans)) in lines.into_iter().enumerate() {
        if ix > 0 {
            joined.push('\n');
        }
        let base = joined.len();
        joined.push_str(&line);
        for (r, c) in spans {
            highlights.push((
                base + r.start..base + r.end,
                HighlightStyle {
                    color: Some(color(c)),
                    ..Default::default()
                },
            ));
        }
    }
    (joined, highlights)
}

/// Syntax-highlighted code block with a clean language header and a one-click Copy button.
#[allow(clippy::too_many_arguments)]
pub fn render_selectable_code_card(
    sel_id: u64,
    copy_id: impl Into<gpui::ElementId>,
    label: &str,
    lang: Lang,
    body: &str,
    bg_override: Option<u32>,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let (joined, highlights) = highlighted_multiline(lang, body);
    let copy_text = body.to_string();
    let ws_copy = ws.clone();
    let bg = color(bg_override.unwrap_or(theme::CARD));
    div()
        .flex()
        .flex_col()
        .rounded(px(6.))
        .bg(bg)
        .border_1()
        .border_color(color(theme::BORDER))
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(26.))
                .px(px(10.))
                .bg(color(theme::BAR))
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ellipsis()
                        .text_size(px(11.))
                        .font_family(theme::code_family())
                        .text_color(color(theme::MUTED))
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .id(copy_id)
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(px(4.))
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(color(theme::MUTED))
                        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
                        .active(|s| s.bg(color(theme::SELECTED)))
                        .child(icon(Icon::Copy, color(theme::MUTED)).size(px(11.)))
                        .child("Copiar")
                        .on_click(move |_, _, cx| {
                            if ws_copy
                                .update(cx, |w, cx| w.copy_with_toast(copy_text.clone(), "Código copiado", cx))
                                .is_err()
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                            }
                        }),
                ),
        )
        .child(
            div()
                .id(("code-scroll", sel_id as usize))
                .px(px(10.))
                .py(px(8.))
                .overflow_x_scroll()
                .font_family(theme::code_family())
                .text_size(theme::CODE_TEXT)
                .line_height(theme::CODE_LINE)
                .text_color(color(theme::TEXT))
                .child(
                    SelectableText::new(sel_id, joined, selection.clone())
                        .with_highlights(highlights)
                        .nowrap(),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_lists_quotes_rules_and_code() {
        let md =
            "# Título\n\nParágrafo com **negrito** e `código`.\n\n- item 1\n- item 2\n\n> citação\n\n---\n\n```rust\nfn main() {}\n```";
        let blocks = parse_blocks(md);
        assert_eq!(
            blocks,
            vec![
                Block::Heading {
                    level: 1,
                    text: "Título".into()
                },
                Block::Paragraph("Parágrafo com **negrito** e `código`.".into()),
                Block::ListItem {
                    marker: "•".into(),
                    text: "item 1".into(),
                    indent: 0
                },
                Block::ListItem {
                    marker: "•".into(),
                    text: "item 2".into(),
                    indent: 0
                },
                Block::Quote("citação".into()),
                Block::Rule,
                Block::Code {
                    lang_tag: "rust".into(),
                    body: "fn main() {}".into()
                },
            ]
        );
    }

    #[test]
    fn parses_tables_and_leaves_lone_pipes_as_text() {
        let md = "Arquivos:\n\n| # | Arquivo | Tamanho |\n|---|:---|---:|\n| 1 | `a.pst` | 18 GB |\n| 2 | b \\| c.pst |\n\nFim.";
        assert_eq!(
            parse_blocks(md),
            vec![
                Block::Paragraph("Arquivos:".into()),
                Block::Table {
                    header: vec!["#".into(), "Arquivo".into(), "Tamanho".into()],
                    rows: vec![
                        vec!["1".into(), "`a.pst`".into(), "18 GB".into()],
                        vec!["2".into(), "b | c.pst".into(), String::new()],
                    ],
                },
                Block::Paragraph("Fim.".into()),
            ]
        );
        // Without the delimiter row it is not a table.
        assert_eq!(parse_blocks("| a | b |\ntexto"), vec![Block::Paragraph("| a | b |\ntexto".into())]);
    }

    #[test]
    fn nested_inline_formatting_keeps_both_styles() {
        let (plain, spans) = parse_inline("**`.gitignore`**: ignora `/target`");
        assert_eq!(plain, ".gitignore: ignora /target");
        assert_eq!(spans.len(), 2);
        assert_eq!(&plain[spans[0].0.clone()], ".gitignore");
        assert_eq!(spans[0].1.font_weight, Some(FontWeight::SEMIBOLD));
        assert_eq!(spans[0].1.background_color, inline_code_style().background_color);
        assert_eq!(&plain[spans[1].0.clone()], "/target");
    }

    #[test]
    fn parses_inline_formatting_cleanly() {
        let (plain, spans) = parse_inline("Use **cargo test** ou `clippy` com *atenção* e [docs](https://gpui.rs).");
        assert_eq!(plain, "Use cargo test ou clippy com atenção e docs.");
        assert_eq!(spans.len(), 4);
        assert_eq!(&plain[spans[0].0.clone()], "cargo test");
        assert_eq!(&plain[spans[1].0.clone()], "clippy");
        assert_eq!(&plain[spans[2].0.clone()], "atenção");
        assert_eq!(&plain[spans[3].0.clone()], "docs");
    }
}
