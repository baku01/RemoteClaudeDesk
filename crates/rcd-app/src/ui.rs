//! Shared interaction pieces, so every control looks and responds the same way: tooltips,
//! icon buttons, popover menus, a spinner, and the short entrance animation used by popovers,
//! panes and thread items.

use std::time::Duration;

use gpui::{
    anchored, bounce, deferred, div, ease_in_out, ease_out_quint, percentage, prelude::*, px, Animation, AnimationElement,
    AnimationExt as _, AnyView, App, Context, Corner, Div, ElementId, FontWeight, Pixels, SharedString, Stateful, Transformation, Window,
};

use crate::icons::{icon, Icon};
use crate::theme::{self, color};

/// How long entrances take: quick enough to never be in the way.
pub const ENTER: Duration = Duration::from_millis(160);

// -------------------------------------------------------------------------------------------
// Tooltips

struct Tooltip {
    text: SharedString,
}

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // GPUI places a tooltip at the mouse; the padding keeps it clear of the cursor.
        div().pl(px(8.)).pt(px(12.)).child(
            div()
                .max_w(px(340.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(5.))
                .bg(color(theme::ELEVATED))
                .border_1()
                .border_color(color(theme::BORDER))
                .shadow_md()
                .font_family(theme::ui_font())
                .text_size(theme::UI_SMALL)
                .line_height(px(16.))
                .text_color(color(theme::TEXT))
                .child(self.text.clone()),
        )
    }
}

/// For `.tooltip(...)`.
pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip { text: text.clone() }).into()
}

/// A shortcut as the platform writes it: `⌘E` on macOS, `Ctrl+Shift+E` elsewhere.
pub fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{}", key.to_uppercase())
    } else {
        format!("Ctrl+Shift+{}", key.to_uppercase())
    }
}

// -------------------------------------------------------------------------------------------
// Text

/// One line of text that ends in `…` when it does not fit.
///
/// Use this instead of GPUI's `truncate()`. GPUI 0.2 caches a text's first measurement, and with
/// `white-space: nowrap` it never measures again, so text first measured without a width
/// (min/max-content passes in flex layouts) keeps its full width and is cut mid-glyph with no
/// ellipsis. A wrapping text clamped to one line is measured again for each new width, so
/// GPUI truncates it to the space it really gets.
pub trait Ellipsis: Styled + Sized {
    fn ellipsis(self) -> Self {
        self.overflow_hidden().whitespace_normal().text_ellipsis().line_clamp(1)
    }
}

impl<T: Styled> Ellipsis for T {}

// -------------------------------------------------------------------------------------------
// Controls

/// A square icon button. `active` marks a toggle that is on (its panel is showing).
pub fn icon_button(id: impl Into<ElementId>, glyph: Icon, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(5.))
        .cursor_pointer()
        .when(active, |d| d.bg(color(theme::HOVER)))
        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(icon(glyph, color(if active { theme::TEXT_BRIGHT } else { theme::MUTED })))
}

/// A compact text control for the status bar (model, effort, update).
pub fn status_item(id: impl Into<ElementId>, open: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .h(px(22.))
        .px(px(6.))
        .rounded(px(5.))
        .whitespace_nowrap()
        .cursor_pointer()
        .when(open, |d| d.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
        .active(|s| s.bg(color(theme::SELECTED)))
}

/// A turning arc, for work in progress.
pub fn spinner(id: impl Into<ElementId>, size: Pixels, c: u32) -> impl IntoElement {
    icon(Icon::Spinner, color(c))
        .size(size)
        .with_animation(id, Animation::new(Duration::from_millis(850)).repeat(), |svg, t| {
            svg.with_transformation(Transformation::rotate(percentage(t)))
        })
}

/// A gently breathing status dot for live sessions and active screen control.
pub fn pulse_dot(id: impl Into<ElementId>, size: Pixels, c: u32) -> impl IntoElement {
    div().size(size).flex_none().rounded_full().bg(color(c)).with_animation(
        id,
        Animation::new(Duration::from_millis(1800))
            .repeat()
            .with_easing(bounce(ease_in_out)),
        |el, t| el.opacity(0.45 + 0.55 * t),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Warning,
    Danger,
}

/// A standardized button with an optional leading icon and consistent hover/active states.
pub fn action_button(
    id: impl Into<ElementId>,
    glyph: Option<Icon>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
) -> Stateful<Div> {
    let icon_color = match variant {
        ButtonVariant::Primary | ButtonVariant::Danger => 0x1b1d22,
        ButtonVariant::Warning => theme::YELLOW,
        ButtonVariant::Secondary => theme::MUTED,
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .px(px(12.))
        .h(px(30.))
        .rounded(px(6.))
        .whitespace_nowrap()
        .text_size(theme::UI_TEXT)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .map(|d| match variant {
            ButtonVariant::Primary => d
                .bg(color(theme::ACCENT))
                .text_color(color(0x1b1d22))
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.75)),
            ButtonVariant::Secondary => d
                .bg(color(theme::ELEVATED))
                .border_1()
                .border_color(color(theme::BORDER_STRONG))
                .text_color(color(theme::TEXT))
                .hover(|s| s.bg(color(theme::HOVER_STRONG)).text_color(color(theme::TEXT_BRIGHT)))
                .active(|s| s.bg(color(theme::SELECTED))),
            ButtonVariant::Warning => d
                .bg(color(theme::BG))
                .border_1()
                .border_color(color(theme::YELLOW))
                .text_color(color(theme::TEXT_BRIGHT))
                .hover(|s| s.bg(color(theme::HOVER)))
                .active(|s| s.bg(color(theme::SELECTED))),
            ButtonVariant::Danger => d
                .bg(color(theme::RED))
                .text_color(color(0x1b1d22))
                .font_weight(FontWeight::SEMIBOLD)
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.75)),
        })
        .when_some(glyph, |d, g| d.child(icon(g, color(icon_color)).size(px(13.))))
        .child(label.into())
}

/// A compact pill badge with optional leading icon, standardized across chrome, cards, and tools.
pub fn badge(glyph: Option<Icon>, label: impl Into<SharedString>, fg: u32, bg: u32, border: Option<u32>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .px(px(6.))
        .h(px(20.))
        .rounded(px(5.))
        .whitespace_nowrap()
        .bg(color(bg))
        .when_some(border, |d, b| d.border_1().border_color(color(b)))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color(fg))
        .when_some(glyph, |d, g| d.child(icon(g, color(fg)).size(px(11.))))
        .child(label.into())
}

/// A subtle, auto-dismissing micro-feedback toast anchored at bottom-right.
pub fn toast(id: usize, message: SharedString, accent: u32) -> impl IntoElement {
    enter(
        div()
            .flex()
            .items_start()
            .gap(px(8.))
            .max_w(px(420.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(8.))
            .bg(color(theme::ELEVATED))
            .border_1()
            .border_color(color(theme::BORDER_STRONG))
            .shadow_lg()
            .text_size(theme::UI_SMALL)
            .line_height(px(17.))
            .text_color(color(theme::TEXT_BRIGHT))
            .child(div().pt(px(2.)).flex_none().child(icon(Icon::Check, color(accent)).size(px(13.))))
            .child(div().flex_1().min_w_0().child(message)),
        ("toast", id),
        8.,
    )
}

// -------------------------------------------------------------------------------------------
// Motion

/// Fades `el` in while it rises `rise` pixels into place. The animation runs once per `id`, so
/// a new id (e.g. one that counts openings) replays it.
pub fn enter<E: Styled + IntoElement + 'static>(el: E, id: impl Into<ElementId>, rise: f32) -> AnimationElement<E> {
    el.with_animation(id, Animation::new(ENTER).with_easing(ease_out_quint()), move |el, t| {
        // `top` on a relatively positioned element moves its painting, not the layout.
        el.opacity(t).relative().top(px(rise * (1. - t)))
    })
}

// -------------------------------------------------------------------------------------------
// Popovers

/// Floats `content` over the window, just above its trigger. Add it as a child of a
/// `relative()` element wrapping the trigger; `align_right` lines up the right edges instead
/// of the left ones. Near a window edge it flips or shifts to stay visible.
pub fn popover_above(content: impl IntoElement, align_right: bool) -> impl IntoElement {
    let spot = div().absolute().top(px(-6.)).size_0();
    let spot = if align_right { spot.right_0() } else { spot.left_0() };
    spot.child(
        deferred(
            anchored()
                .anchor(if align_right { Corner::BottomRight } else { Corner::BottomLeft })
                .snap_to_window_with_margin(px(8.))
                .child(content),
        )
        .with_priority(1),
    )
}

/// The popover surface.
pub fn popover() -> Div {
    div()
        .flex()
        .flex_col()
        .p(px(4.))
        .rounded(px(8.))
        .bg(color(theme::ELEVATED))
        .border_1()
        .border_color(color(theme::BORDER))
        .shadow_lg()
        .font_family(theme::ui_font())
        .text_size(theme::UI_TEXT)
        .text_color(color(theme::TEXT))
}

/// A muted heading inside a popover.
pub fn menu_title(text: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.))
        .pt(px(4.))
        .pb(px(4.))
        .text_size(theme::UI_SMALL)
        .text_color(color(theme::MUTED))
        .child(text.into())
}

/// One choice in a popover. `highlighted` is shared by the mouse (hover) and the keyboard
/// (arrows), so only one row is ever lit, as in Zed.
pub fn menu_item(id: impl Into<ElementId>, label: impl IntoElement, highlighted: bool, selected: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.))
        .h(px(28.))
        .px(px(8.))
        .rounded(px(5.))
        .cursor_pointer()
        .text_color(color(theme::TEXT))
        .when(highlighted, |d| {
            d.bg(color(theme::HOVER_STRONG)).text_color(color(theme::TEXT_BRIGHT))
        })
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(div().flex_1().min_w_0().ellipsis().child(label))
        .when(selected, |d| d.child(icon(Icon::Check, color(theme::ACCENT)).size(px(13.))))
}
