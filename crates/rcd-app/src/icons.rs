//! Monochrome stroke icons, embedded in the binary and served to GPUI as assets. GPUI paints
//! an SVG as a mask in the element's text color, so each icon follows the theme.

use std::borrow::Cow;

use gpui::{prelude::*, px, svg, AssetSource, Hsla, Pixels, SharedString, Svg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Logo,
    Folder,
    FolderOpen,
    File,
    Terminal,
    Monitor,
    Plug,
    Unplug,
    Bulb,
    Sparkle,
    Stop,
    Close,
    Refresh,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    Sidebar,
    Shield,
    Search,
    Panel,
    Check,
    Spinner,
    Code,
    ArrowUp,
    ArrowDown,
    Copy,
    Trash,
    Plus,
    Wrap,
    CollapseAll,
    Clock,
    Camera,
    Cursor,
    Maximize,
    ShieldPen,
    ShieldAlert,
    Table,
    ListTodo,
    Key,
    Image,
    History,
    ChevronLeft,
    Download,
    Upload,
}

const HEAD: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="black" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round">"#;

impl Icon {
    fn name(self) -> &'static str {
        match self {
            Icon::Logo => "logo",
            Icon::Folder => "folder",
            Icon::FolderOpen => "folder-open",
            Icon::File => "file",
            Icon::Terminal => "terminal",
            Icon::Monitor => "monitor",
            Icon::Plug => "plug",
            Icon::Unplug => "unplug",
            Icon::Bulb => "bulb",
            Icon::Sparkle => "sparkle",
            Icon::Stop => "stop",
            Icon::Close => "close",
            Icon::Refresh => "refresh",
            Icon::ChevronRight => "chevron-right",
            Icon::ChevronDown => "chevron-down",
            Icon::ChevronUp => "chevron-up",
            Icon::Sidebar => "sidebar",
            Icon::Shield => "shield",
            Icon::Search => "search",
            Icon::Panel => "panel",
            Icon::Check => "check",
            Icon::Spinner => "spinner",
            Icon::Code => "code",
            Icon::ArrowUp => "arrow-up",
            Icon::ArrowDown => "arrow-down",
            Icon::Copy => "copy",
            Icon::Trash => "trash",
            Icon::Plus => "plus",
            Icon::Wrap => "wrap",
            Icon::CollapseAll => "collapse-all",
            Icon::Clock => "clock",
            Icon::Camera => "camera",
            Icon::Cursor => "cursor",
            Icon::Maximize => "maximize",
            Icon::ShieldPen => "shield-pen",
            Icon::ShieldAlert => "shield-alert",
            Icon::Table => "table",
            Icon::ListTodo => "list-todo",
            Icon::Key => "key",
            Icon::Image => "image",
            Icon::History => "history",
            Icon::ChevronLeft => "chevron-left",
            Icon::Download => "download",
            Icon::Upload => "upload",
        }
    }

    fn body(self) -> &'static str {
        match self {
            // Twin opposing nested chevrons (> · <) + central 4-point spark (matches app icon).
            Icon::Logo => {
                r#"<path d="M3.2 4.2L6.2 8l-3 3.8M1.8 6l1.8 2-1.8 2M12.8 4.2L9.8 8l3 3.8M14.2 6l-1.8 2 1.8 2" stroke-width="1.35"/><path d="M8 5.9l.6 1.5L10.1 8l-1.5.6L8 10.1l-.6-1.5L5.9 8l1.5-.6z" fill="black" stroke="none"/>"#
            }
            Icon::Folder => {
                r#"<path d="M1.8 4.2c0-.6.5-1.1 1.1-1.1h3l1.4 1.5h5.8c.6 0 1.1.5 1.1 1.1v6.4c0 .6-.5 1.1-1.1 1.1H2.9c-.6 0-1.1-.5-1.1-1.1z"/>"#
            }
            Icon::FolderOpen => {
                r#"<path d="M1.8 12V4.2c0-.6.5-1.1 1.1-1.1h3l1.4 1.5h5c.6 0 1.1.5 1.1 1.1v1.1"/><path d="M1.8 12l1.9-4.6c.2-.4.6-.7 1-.7h9.6c.5 0 .8.5.6.9L13 12.4c-.2.4-.5.6-.9.6H2.3"/>"#
            }
            Icon::File => r#"<path d="M4 1.8h5l3.2 3.2v8.2c0 .6-.5 1-1 1H4c-.6 0-1-.4-1-1V2.8c0-.6.4-1 1-1z"/><path d="M9 1.8V5h3.2"/>"#,
            Icon::Terminal => {
                r#"<rect x="1.8" y="2.6" width="12.4" height="10.8" rx="1.4"/><path d="M4.6 6.2l2.2 1.9-2.2 1.9M8.4 10.4h3"/>"#
            }
            Icon::Monitor => r#"<rect x="1.8" y="2.4" width="12.4" height="8.6" rx="1.2"/><path d="M6 13.8h4M8 11v2.8"/>"#,
            Icon::Plug => r#"<path d="M5.5 1.8v3M10.5 1.8v3M3.8 4.8h8.4v2.4a4.2 4.2 0 0 1-8.4 0zM8 11.4v2.8"/>"#,
            Icon::Unplug => r#"<path d="M5.5 1.8v3M10.5 1.8v3M3.8 4.8h8.4v2.4a4.2 4.2 0 0 1-8.4 0zM8 11.4v2.8M2 2l12 12"/>"#,
            Icon::Bulb => r#"<path d="M6 12.2h4M6.6 14.2h2.8M5.6 10.2c-.1-1-.6-1.6-1.2-2.3a4 4 0 1 1 7.2 0c-.6.7-1.1 1.3-1.2 2.3z"/>"#,
            Icon::Sparkle => {
                r#"<path d="M8 1.8l1.4 4.1 4.1 1.4-4.1 1.4L8 12.8l-1.4-4.1-4.1-1.4 4.1-1.4zM12.8 11.2l.5 1.4 1.4.5-1.4.5-.5 1.4-.5-1.4-1.4-.5 1.4-.5z"/>"#
            }
            Icon::Stop => r#"<rect x="3.5" y="3.5" width="9" height="9" rx="1.4" fill="black"/>"#,
            Icon::Close => r#"<path d="M4 4l8 8M12 4l-8 8"/>"#,
            Icon::Refresh => r#"<path d="M13.2 7.8a5.2 5.2 0 1 1-1.5-3.7M13.2 2.6v2.8h-2.8"/>"#,
            Icon::ChevronRight => r#"<path d="M6.2 3.8L10.4 8l-4.2 4.2"/>"#,
            Icon::ChevronDown => r#"<path d="M3.8 6.2L8 10.4l4.2-4.2"/>"#,
            Icon::ChevronUp => r#"<path d="M3.8 9.8L8 5.6l4.2 4.2"/>"#,
            Icon::Sidebar => r#"<rect x="1.8" y="2.4" width="12.4" height="11.2" rx="1.4"/><path d="M6 2.4v11.2"/>"#,
            Icon::Shield => r#"<path d="M8 1.8l5.2 2v4c0 3.2-2.3 5.4-5.2 6.4-2.9-1-5.2-3.2-5.2-6.4v-4z"/><path d="M5.8 8l1.6 1.6 2.9-3"/>"#,
            Icon::Search => r#"<circle cx="7" cy="7" r="4.4"/><path d="M10.2 10.2l3.6 3.6"/>"#,
            Icon::Panel => r#"<rect x="1.8" y="2.4" width="12.4" height="11.2" rx="1.4"/><path d="M10 2.4v11.2"/>"#,
            Icon::Check => r#"<path d="M3.2 8.4l3 3 6.6-6.8"/>"#,
            // Three quarters of a circle; `ui::spinner` turns it.
            Icon::Spinner => r#"<path d="M8 2.2a5.8 5.8 0 1 1-5.8 5.8"/>"#,
            Icon::Code => r#"<path d="M5.6 4.4L2.2 8l3.4 3.6M10.4 4.4L13.8 8l-3.4 3.6"/>"#,
            Icon::ArrowUp => r#"<path d="M8 13.2V3M3.8 7.2L8 3l4.2 4.2" stroke-width="1.7"/>"#,
            Icon::ArrowDown => r#"<path d="M8 2.8V13M3.8 8.8L8 13l4.2-4.2" stroke-width="1.7"/>"#,
            Icon::Copy => {
                r#"<rect x="5.4" y="5.4" width="8.4" height="8.4" rx="1.4"/><path d="M10.6 5.4V3.6c0-.8-.6-1.4-1.4-1.4H3.6c-.8 0-1.4.6-1.4 1.4v5.6c0 .8.6 1.4 1.4 1.4h1.8"/>"#
            }
            Icon::Trash => {
                r#"<path d="M2.6 4.4h10.8M6 4.4V2.8c0-.5.4-.9.9-.9h2.2c.5 0 .9.4.9.9v1.6M4.2 4.4l.7 8.4c.1.7.6 1.2 1.3 1.2h3.6c.7 0 1.2-.5 1.3-1.2l.7-8.4"/>"#
            }
            Icon::Plus => r#"<path d="M8 3v10M3 8h10"/>"#,
            Icon::Wrap => r#"<path d="M2.5 4h11M2.5 8h8.5a2.2 2.2 0 1 1 0 4.4H8.6M10.2 10.8L8.4 12.4l1.8 1.6M2.5 12h3.2"/>"#,
            Icon::CollapseAll => r#"<path d="M4.5 5.8L8 2.8l3.5 3M4.5 10.2L8 13.2l3.5-3"/>"#,
            Icon::Clock => r#"<circle cx="8" cy="8" r="5.6"/><path d="M8 4.8v3.4l2.4 1.4"/>"#,
            Icon::Camera => {
                r#"<path d="M2 5.2c0-.7.5-1.2 1.2-1.2h1.9l1-1.4h3.8l1 1.4h1.9c.7 0 1.2.5 1.2 1.2v6.6c0 .7-.5 1.2-1.2 1.2H3.2c-.7 0-1.2-.5-1.2-1.2z"/><circle cx="8" cy="8.6" r="2.2"/>"#
            }
            Icon::Cursor => r#"<path d="M3.2 2.4l9.6 4.4-4.2 1.6-1.6 4.2z"/>"#,
            Icon::Maximize => r#"<path d="M2.5 6V2.5H6M10 2.5h3.5V6M13.5 10v3.5H10M6 13.5H2.5V10"/>"#,
            // The access modes: read only is `Shield` (with a check).
            Icon::ShieldPen => {
                r#"<path d="M8 1.8l5.2 2v3.4M8 14.2c-2.9-1-5.2-3.2-5.2-6.4v-4L8 1.8"/><path d="M12.6 8.6l1.4 1.4-3.8 3.8H8.8v-1.4z"/>"#
            }
            Icon::ShieldAlert => {
                r#"<path d="M8 1.8l5.2 2v4c0 3.2-2.3 5.4-5.2 6.4-2.9-1-5.2-3.2-5.2-6.4v-4z"/><path d="M8 5v3.4M8 10.6v.1"/>"#
            }
            Icon::Table => r#"<rect x="2" y="2.6" width="12" height="10.8" rx="1.4"/><path d="M2 6.4h12M2 10h12M6.4 6.4v7"/>"#,
            Icon::ListTodo => r#"<path d="M2.4 4.6l1.3 1.3 2.3-2.3M8 4.8h5.6M2.4 8.6l1.3 1.3 2.3-2.3M8 8.8h5.6M3.6 12.6h.1M8 12.6h5.6"/>"#,
            Icon::Key => r#"<circle cx="5.4" cy="8.4" r="2.8"/><path d="M7.8 7.2L13.6 3.6M11.4 5l1.2 1.8M9.6 6.1l1.1 1.6"/>"#,
            // A framed picture: sun and hills.
            Icon::Image => {
                r#"<rect x="1.9" y="2.6" width="12.2" height="10.8" rx="1.4"/><circle cx="5.6" cy="6.1" r="1.2"/><path d="M2.2 12l3.6-3.4 2.4 2.2 2.6-2.8 3.2 3.4"/>"#
            }
            // A clock with a counter-clockwise arrow: earlier conversations.
            Icon::ChevronLeft => r#"<path d="M9.8 3.8L5.6 8l4.2 4.2"/>"#,
            // An arrow into a tray, and out of it.
            Icon::Download => r#"<path d="M8 2.4v7.4M4.9 6.9L8 10l3.1-3.1M2.6 10.4v1.8c0 .8.6 1.4 1.4 1.4h8c.8 0 1.4-.6 1.4-1.4v-1.8"/>"#,
            Icon::Upload => r#"<path d="M8 10V2.6M4.9 5.5L8 2.4l3.1 3.1M2.6 10.4v1.8c0 .8.6 1.4 1.4 1.4h8c.8 0 1.4-.6 1.4-1.4v-1.8"/>"#,
            Icon::History => r#"<path d="M2.6 8a5.4 5.4 0 1 0 1.6-3.8"/><path d="M2.4 2.6v2.2h2.2"/><path d="M8 5.2v3l2.1 1.3"/>"#,
        }
    }

    pub fn path(self) -> SharedString {
        format!("icons/{}.svg", self.name()).into()
    }

    pub fn render(self, size: Pixels, color: Hsla) -> Svg {
        svg().path(self.path()).size(size).flex_none().text_color(color)
    }
}

const ALL: [Icon; 44] = [
    Icon::Logo,
    Icon::Folder,
    Icon::FolderOpen,
    Icon::File,
    Icon::Terminal,
    Icon::Monitor,
    Icon::Plug,
    Icon::Unplug,
    Icon::Bulb,
    Icon::Sparkle,
    Icon::Stop,
    Icon::Close,
    Icon::Refresh,
    Icon::ChevronRight,
    Icon::ChevronDown,
    Icon::ChevronUp,
    Icon::Sidebar,
    Icon::Shield,
    Icon::Search,
    Icon::Panel,
    Icon::Check,
    Icon::Spinner,
    Icon::Code,
    Icon::ArrowUp,
    Icon::ArrowDown,
    Icon::Copy,
    Icon::Trash,
    Icon::Plus,
    Icon::Wrap,
    Icon::CollapseAll,
    Icon::Clock,
    Icon::Camera,
    Icon::Cursor,
    Icon::Maximize,
    Icon::ShieldPen,
    Icon::ShieldAlert,
    Icon::Table,
    Icon::ListTodo,
    Icon::Key,
    Icon::Image,
    Icon::History,
    Icon::ChevronLeft,
    Icon::Download,
    Icon::Upload,
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(ALL
            .iter()
            .find(|icon| icon.path().as_ref() == path)
            .map(|icon| Cow::Owned(format!("{HEAD}{}</svg>", icon.body()).into_bytes())))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ALL.iter().map(|i| i.path()).filter(|p| p.starts_with(path)).collect())
    }
}

pub fn icon(icon: Icon, color: Hsla) -> Svg {
    icon.render(px(14.), color)
}
