//! The remote shell: bytes from the host's PTY go through a VT emulator (`alacritty_terminal`)
//! and its grid is painted cell by cell; keys go back as the byte sequences an xterm sends.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb, StdSyncHandler};
use alacritty_terminal::Term;
use gpui::{
    canvas, div, fill, point, prelude::*, px, size, App, Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle, Focusable,
    Font, FontFeatures, FontWeight, Hsla, KeyDownEvent, Keystroke, Pixels, ScrollWheelEvent, SharedString, TextRun, UTF16Selection, Window,
};
use rcd_core::controller::RemoteSession;

use crate::theme::{self, color};

const FONT_SIZE: Pixels = px(14.);
const LINE_HEIGHT: Pixels = px(19.);
const PADDING: Pixels = px(8.);

/// Answers the emulator sends back to the program (cursor position reports and the like).
#[derive(Clone, Default)]
struct Replies(Arc<Mutex<Vec<u8>>>);

impl EventListener for Replies {
    fn send_event(&self, event: TermEvent) {
        if let TermEvent::PtyWrite(text) = event {
            self.0.lock().unwrap().extend_from_slice(text.as_bytes());
        }
    }
}

struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct TerminalView {
    focus: FocusHandle,
    term: Term<Replies>,
    parser: Processor<StdSyncHandler>,
    replies: Replies,
    session: RemoteSession,
    cols: usize,
    rows: usize,
    opened: bool,
    exited: Option<String>,
    scroll_remainder: f32,
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    pub fn new(session: RemoteSession, cx: &mut Context<Self>) -> Self {
        let replies = Replies::default();
        let config = Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Term::new(config, &GridSize { cols: 80, rows: 24 }, replies.clone());
        Self {
            focus: cx.focus_handle(),
            term,
            parser: Processor::new(),
            replies,
            session,
            cols: 80,
            rows: 24,
            opened: false,
            exited: None,
            scroll_remainder: 0.,
        }
    }

    /// Output from the remote shell.
    pub fn feed(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.parser.advance(&mut self.term, bytes);
        let replies = std::mem::take(&mut *self.replies.0.lock().unwrap());
        if !replies.is_empty() {
            self.session.pty_input(replies);
        }
        cx.notify();
    }

    pub fn exited(&mut self, code: Option<u32>, cx: &mut Context<Self>) {
        let msg = match code {
            Some(c) => format!("[o shell remoto terminou com código {c}]"),
            None => "[o shell remoto terminou]".to_string(),
        };
        self.feed(format!("\r\n\x1b[2m{msg}\x1b[0m\r\n").as_bytes(), cx);
        self.exited = Some(msg);
    }

    fn send(&mut self, bytes: Vec<u8>) {
        if self.exited.is_none() && !bytes.is_empty() {
            // Typing jumps back to the live screen, like any terminal.
            self.term.scroll_display(Scroll::Bottom);
            self.session.pty_input(bytes);
        }
    }

    /// Called while painting with the size available; the first call opens the remote shell
    /// with the right size.
    fn fit(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.clamp(2, 1000), rows.clamp(1, 500));
        if !self.opened {
            self.opened = true;
            self.cols = cols;
            self.rows = rows;
            self.term.resize(GridSize { cols, rows });
            self.session.pty_open(cols as u16, rows as u16);
        } else if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            self.term.resize(GridSize { cols, rows });
            self.session.pty_resize(cols as u16, rows as u16);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        // Cmd+V on macOS; Ctrl+Shift+V everywhere (Ctrl+V alone is a terminal key).
        let paste = ks.key == "v" && (ks.modifiers.platform || (ks.modifiers.control && ks.modifiers.shift));
        if paste {
            if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                let text = text.replace("\r\n", "\r").replace('\n', "\r");
                let bytes = if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
                    format!("\x1b[200~{text}\x1b[201~").into_bytes()
                } else {
                    text.into_bytes()
                };
                self.send(bytes);
            }
            cx.stop_propagation();
            return;
        }
        if ks.modifiers.platform {
            // Cmd+K clears, like Terminal.app; other Cmd shortcuts belong to the app.
            if ks.key == "k" {
                self.feed(b"\x1b[H\x1b[2J", cx);
                self.send(b"\x0c".to_vec());
                cx.stop_propagation();
            }
            return;
        }
        let app_cursor = self.term.mode().contains(TermMode::APP_CURSOR);
        if let Some(bytes) = key_bytes(ks, app_cursor) {
            self.send(bytes);
            cx.stop_propagation();
        }
        // Printable text arrives through the input handler (accents, IME).
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(LINE_HEIGHT).y / LINE_HEIGHT + self.scroll_remainder;
        let lines = delta.trunc();
        self.scroll_remainder = delta - lines;
        if lines != 0. {
            if self.term.mode().contains(TermMode::ALT_SCREEN) {
                // Full-screen programs (less, vim) get arrow keys instead.
                let app_cursor = self.term.mode().contains(TermMode::APP_CURSOR);
                let key = if lines > 0. {
                    if app_cursor {
                        "\x1bOA"
                    } else {
                        "\x1b[A"
                    }
                } else if app_cursor {
                    "\x1bOB"
                } else {
                    "\x1b[B"
                };
                self.send(key.repeat(lines.abs().min(10.) as usize).into_bytes());
            } else {
                self.term.scroll_display(Scroll::Delta(lines as i32));
            }
            cx.notify();
        }
    }
}

/// The bytes an xterm sends for keys that are not plain text.
fn key_bytes(ks: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let m = &ks.modifiers;
    let csi = |app: &str, normal: &str| -> Vec<u8> {
        let mods = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.control as u8);
        if mods > 1 {
            // ESC [ 1 ; <mods> <final>
            let fin = normal.chars().last().unwrap();
            format!("\x1b[1;{mods}{fin}").into_bytes()
        } else if app_cursor {
            app.as_bytes().to_vec()
        } else {
            normal.as_bytes().to_vec()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        let mods = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.control as u8);
        if mods > 1 {
            format!("\x1b[{n};{mods}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let bytes = match ks.key.as_str() {
        "enter" => {
            if m.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        "backspace" => {
            if m.control {
                vec![0x08]
            } else if m.alt {
                b"\x1b\x7f".to_vec()
            } else {
                vec![0x7f]
            }
        }
        "tab" => {
            if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }
        }
        "escape" => vec![0x1b],
        "up" => csi("\x1bOA", "\x1b[A"),
        "down" => csi("\x1bOB", "\x1b[B"),
        "right" => csi("\x1bOC", "\x1b[C"),
        "left" => csi("\x1bOD", "\x1b[D"),
        "home" => csi("\x1bOH", "\x1b[H"),
        "end" => csi("\x1bOF", "\x1b[F"),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "delete" => tilde(3),
        "insert" => tilde(2),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if m.control => vec![0],
        key if m.control && key.chars().count() == 1 => {
            let c = key.chars().next()?.to_ascii_lowercase();
            let code = match c {
                'a'..='z' => c as u8 - b'a' + 1,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '6' | '^' => 0x1e,
                '-' | '_' | '7' | '/' => 0x1f,
                '2' | '@' => 0,
                _ => return None,
            };
            if m.alt {
                vec![0x1b, code]
            } else {
                vec![code]
            }
        }
        _ => return None,
    };
    Some(bytes)
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(&mut self, _: Range<usize>, _: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        None
    }
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}
    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.send(text.as_bytes().to_vec());
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        // Composition in progress (dead key); the final text arrives in replace_text_in_range.
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(&mut self, _: gpui::Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

fn terminal_font(bold: bool, italic: bool) -> Font {
    let mut font = gpui::font(theme::code_family());
    // Ligatures would merge glyphs and break the one-glyph-per-cell grid.
    font.features = FontFeatures::disable_ligatures();
    if bold {
        font.weight = FontWeight::BOLD;
    }
    if italic {
        font = font.italic();
    }
    font
}

fn rgb_hsla(c: Rgb) -> Hsla {
    color(((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32)
}

/// One Dark's terminal palette.
const ANSI: [u32; 16] = [
    0x24272d, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xc8ccd4, 0x5c6370, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef,
    0xc678dd, 0x56b6c2, 0xffffff,
];

fn indexed(i: u8) -> u32 {
    match i {
        0..=15 => ANSI[i as usize],
        16..=231 => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v as u32 };
            (level(i / 36) << 16) | (level((i / 6) % 6) << 8) | level(i % 6)
        }
        _ => {
            let v = 8 + 10 * (i as u32 - 232);
            (v << 16) | (v << 8) | v
        }
    }
}

fn resolve(c: AnsiColor, colors: &alacritty_terminal::term::color::Colors, fg: bool) -> Hsla {
    match c {
        AnsiColor::Spec(rgb) => rgb_hsla(rgb),
        AnsiColor::Indexed(i) => colors[i as usize].map(rgb_hsla).unwrap_or_else(|| color(indexed(i))),
        AnsiColor::Named(n) => {
            if let Some(rgb) = colors[n] {
                return rgb_hsla(rgb);
            }
            match n {
                NamedColor::Foreground | NamedColor::BrightForeground => color(theme::TEXT),
                NamedColor::Background => color(theme::BG),
                NamedColor::Cursor => color(theme::ACCENT),
                NamedColor::DimForeground => color(theme::MUTED),
                other => {
                    let i = other as usize;
                    if i < 16 {
                        color(ANSI[i])
                    } else if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) {
                        let mut c = color(ANSI[i - NamedColor::DimBlack as usize]);
                        c.l *= 0.7;
                        c
                    } else if fg {
                        color(theme::TEXT)
                    } else {
                        color(theme::BG)
                    }
                }
            }
        }
    }
}

/// What paint needs from one frame of the grid.
struct Frame {
    rows: Vec<(String, Vec<TextRun>)>,
    backgrounds: Vec<(usize, usize, usize, Hsla)>, // row, col, width in cells, color
    cursor: Option<(usize, usize, CursorShape)>,
}

impl TerminalView {
    fn frame(&self) -> Frame {
        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let mut rows: Vec<(String, Vec<TextRun>)> = (0..self.rows).map(|_| (String::new(), Vec::new())).collect();
        let mut backgrounds = Vec::new();
        let default_bg = color(theme::BG);
        for indexed in content.display_iter {
            let row = (indexed.point.line.0 + offset) as usize;
            let col = indexed.point.column.0;
            let Some((text, runs)) = rows.get_mut(row) else { continue };
            let cell = indexed.cell;
            let flags = cell.flags;
            let mut fg = resolve(cell.fg, content.colors, true);
            let mut bg = resolve(cell.bg, content.colors, false);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) {
                fg.a *= 0.7;
            }
            if bg != default_bg {
                backgrounds.push((row, col, if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 }, bg));
            }
            // A wide character's second cell is drawn by the character itself.
            let blank = flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN)
                || cell.c == '\0'
                || cell.c == '\t';
            let ch = if blank { ' ' } else { cell.c };
            let start = text.len();
            text.push(ch);
            let len = text.len() - start;
            let font = terminal_font(flags.contains(Flags::BOLD), flags.contains(Flags::ITALIC));
            let underline = flags.intersects(Flags::ALL_UNDERLINES).then(|| gpui::UnderlineStyle {
                thickness: px(1.),
                color: Some(fg),
                wavy: false,
            });
            match runs.last_mut() {
                Some(last) if last.color == fg && last.font == font && last.underline == underline => last.len += len,
                _ => runs.push(TextRun {
                    len,
                    font,
                    color: fg,
                    background_color: None,
                    underline,
                    strikethrough: None,
                }),
            }
        }
        let cursor = (content.cursor.shape != CursorShape::Hidden && offset == 0).then(|| {
            (
                content.cursor.point.line.0.max(0) as usize,
                content.cursor.point.column.0,
                content.cursor.shape,
            )
        });
        Frame { rows, backgrounds, cursor }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let focus = self.focus.clone();
        let focused = self.focus.is_focused(window);
        div()
            .id("terminal")
            .track_focus(&self.focus)
            .key_context("Terminal")
            .on_key_down(cx.listener(Self::key_down))
            .on_scroll_wheel(cx.listener(Self::scroll))
            .on_click(cx.listener(|this, _, window, cx| {
                window.focus(&this.focus);
                cx.notify();
            }))
            .size_full()
            .bg(color(theme::BG))
            .cursor_text()
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let font_id = window.text_system().resolve_font(&terminal_font(false, false));
                        let cell_width = window
                            .text_system()
                            .advance(font_id, FONT_SIZE, 'm')
                            .map(|s| s.width)
                            .unwrap_or(px(8.4));
                        let cols = ((bounds.size.width - PADDING * 2.) / cell_width).floor().max(1.) as usize;
                        let rows = ((bounds.size.height - PADDING * 2.) / LINE_HEIGHT).floor().max(1.) as usize;
                        entity.update(cx, |this, _| this.fit(cols, rows));
                        let frame = entity.read(cx).frame();
                        (frame, cell_width, entity)
                    },
                    move |bounds, (frame, cell_width, entity), window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                        let origin = bounds.origin + point(PADDING, PADDING);
                        let cell = |row: usize, col: usize| origin + point(cell_width * col as f32, LINE_HEIGHT * row as f32);
                        for (row, col, width, bg) in frame.backgrounds {
                            window.paint_quad(fill(Bounds::new(cell(row, col), size(cell_width * width as f32, LINE_HEIGHT)), bg));
                        }
                        if let Some((row, col, shape)) = frame.cursor {
                            let at = cell(row, col);
                            let cursor_color = color(theme::ACCENT);
                            let bounds = match (focused, shape) {
                                (true, CursorShape::Beam) => Bounds::new(at, size(px(2.), LINE_HEIGHT)),
                                (true, CursorShape::Underline) => {
                                    Bounds::new(at + point(px(0.), LINE_HEIGHT - px(2.)), size(cell_width, px(2.)))
                                }
                                _ => Bounds::new(at, size(cell_width, LINE_HEIGHT)),
                            };
                            if focused {
                                window.paint_quad(fill(bounds, cursor_color.opacity(0.75)));
                            } else {
                                window.paint_quad(gpui::outline(bounds, cursor_color, gpui::BorderStyle::Solid));
                            }
                        }
                        for (row, (text, runs)) in frame.rows.into_iter().enumerate() {
                            if text.trim_end().is_empty() {
                                continue;
                            }
                            let line = window
                                .text_system()
                                .shape_line(SharedString::from(text), FONT_SIZE, &runs, Some(cell_width));
                            let _ = line.paint(cell(row, 0), LINE_HEIGHT, window, cx);
                        }
                    },
                )
                .size_full(),
            )
    }
}
