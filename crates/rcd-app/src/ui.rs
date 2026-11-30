//! Shared interaction pieces, so every control looks and responds the same way: tooltips,
//! icon buttons, popover menus, a spinner, and the short entrance animation used by popovers,
//! panes and thread items.

use std::time::Duration;

use gpui::{
    anchored, deferred, div, ease_out_quint, percentage, prelude::*, px, Animation, AnimationElement, AnimationExt as _, AnyView, App,
    Context, Corner, Div, ElementId, Pixels, SharedString, Stateful, Transformation, Window,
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
                .px(px(8.))
                .py(px(4.))
                .rounded(px(5.))
                .bg(color(theme::ELEVATED))
                .border_1()
                .border_color(color(theme::BORDER))
                .shadow_md()
                .font_family(theme::ui_font())
                .text_size(theme::UI_SMALL)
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
        .child(div().flex_1().min_w_0().truncate().child(label))
        .when(selected, |d| d.child(icon(Icon::Check, color(theme::ACCENT)).size(px(13.))))
}
