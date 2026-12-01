//! Delta's "One Dark" look, sampled from a Delta screenshot. Sizes are in logical pixels.

use std::sync::OnceLock;

use gpui::{px, rgb, Hsla, Pixels, SharedString};

static CODE_FAMILY: OnceLock<SharedString> = OnceLock::new();
static CAPTION_FAMILY: OnceLock<SharedString> = OnceLock::new();

/// Picks fonts once at startup, from the fonts installed.
pub fn init_fonts(installed: &[String]) {
    let has = |name: &str| installed.iter().any(|f| f == name);
    let code = if has(code_font()) { code_font() } else { code_font_fallback() };
    let _ = CODE_FAMILY.set(code.into());
    // Windows 11 draws its caption buttons with Segoe Fluent Icons; Windows 10 only has the
    // older Segoe MDL2 Assets, with the same code points.
    let caption = if has("Segoe Fluent Icons") {
        "Segoe Fluent Icons"
    } else {
        "Segoe MDL2 Assets"
    };
    let _ = CAPTION_FAMILY.set(caption.into());
}

pub fn caption_font() -> SharedString {
    CAPTION_FAMILY.get().cloned().unwrap_or_else(|| "Segoe MDL2 Assets".into())
}

pub fn code_family() -> SharedString {
    CODE_FAMILY.get().cloned().unwrap_or_else(|| code_font_fallback().into())
}

pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

// Surfaces
pub const BG: u32 = 0x24272d; // panes, editor, status bar
pub const BAR: u32 = 0x282a30; // tab bars and pane headers
pub const BORDER: u32 = 0x2c2f37;
pub const BORDER_STRONG: u32 = 0x3b404b;
pub const ACTIVE_LINE: u32 = 0x292c34;
pub const SELECTED: u32 = 0x3d414b; // selected tree row
pub const HOVER: u32 = 0x30333b;
pub const HOVER_STRONG: u32 = 0x373b44; // hover over an already raised surface (popovers, active toggles)
pub const ELEVATED: u32 = 0x2b2e35; // dialogs, input boxes
pub const CARD: u32 = 0x262930; // subtle cards (user messages, code blocks)
pub const THINKING_BG: u32 = 0x21242b; // model reasoning block surface
pub const INLINE_CODE_BG: u32 = 0x323640; // inline `code` chip
pub const FOCUS_BORDER: u32 = 0x4d6f94; // the input that has the keyboard
pub const ADDED_BG: u32 = 0x232e2a; // added lines in diffs
pub const REMOVED_BG: u32 = 0x33272b;
pub const WARNING_BG: u32 = 0x322d22;
pub const ACCENT_BG: u32 = 0x243040; // subtle accent pill/card surface
pub const SELECTION_BG: u32 = 0x3a5273; // text selection highlight
pub const MATCH_BG: u32 = 0x4b4228; // find-in-file match
pub const MATCH_ACTIVE_BG: u32 = 0x6f5b28; // current find-in-file match

// Text
pub const TEXT: u32 = 0xc8ccd4;
pub const TEXT_BRIGHT: u32 = 0xdce0e5;
pub const MUTED: u32 = 0x878a98;
pub const DIM: u32 = 0x5d626b;
pub const LINE_NUMBER: u32 = 0x4e525a;
pub const LINE_NUMBER_ACTIVE: u32 = 0xa1a5ab;

// Accents and syntax
pub const ACCENT: u32 = 0x74ade8;
pub const GREEN: u32 = 0x98b577;
pub const RED: u32 = 0xc66f6f;
pub const YELLOW: u32 = 0xdec184;
pub const PURPLE: u32 = 0xb477cf;
pub const KEYWORD: u32 = 0xb477cf;
pub const FUNCTION: u32 = 0x73ade9;
pub const TYPE: u32 = 0x6eb4bf;
pub const NUMBER: u32 = 0xbf956a;
pub const STRING: u32 = 0xa1c181;
pub const COMMENT: u32 = 0x6b7079;
pub const PROPERTY: u32 = 0x74ade8;

pub const BAR_HEIGHT: Pixels = px(32.);
pub const TITLE_BAR_HEIGHT: Pixels = px(38.);
pub const STATUS_HEIGHT: Pixels = px(28.);
pub const TREE_WIDTH: Pixels = px(252.);
pub const TREE_MIN_WIDTH: Pixels = px(180.);
pub const TREE_MAX_WIDTH: Pixels = px(440.);
pub const TREE_ROW: Pixels = px(24.);
pub const TREE_INDENT: f32 = 14.;

pub const UI_TEXT: Pixels = px(13.);
pub const UI_SMALL: Pixels = px(12.);
pub const PROSE_TEXT: Pixels = px(14.);
pub const CODE_TEXT: Pixels = px(13.5);
pub const CODE_LINE: Pixels = px(21.);
pub const GUTTER: Pixels = px(56.);

/// Delta's code font is a 0.6 em monospace with ligatures; JetBrains Mono matches it.
pub fn code_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "JetBrains Mono"
    } else if cfg!(windows) {
        "Cascadia Mono"
    } else {
        "DejaVu Sans Mono"
    }
}

/// Used when `code_font()` is not installed.
pub fn code_font_fallback() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(windows) {
        "Consolas"
    } else {
        "monospace"
    }
}

pub fn ui_font() -> &'static str {
    if cfg!(windows) {
        "Segoe UI"
    } else {
        ".SystemUIFont"
    }
}
