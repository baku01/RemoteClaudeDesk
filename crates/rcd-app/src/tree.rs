//! The right pane: the remote file tree, loaded one directory at a time.

use std::collections::{HashMap, HashSet};

use gpui::{div, prelude::*, px, Context, FontWeight, SharedString};
use rcd_core::protocol::Op;
use rcd_core::tools::DirEntry;

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{icon_button, shortcut, tooltip};
use crate::workspace::{bar, Workspace};

pub struct Tree {
    pub root: String,
    windows: bool,
    children: HashMap<String, Vec<DirEntry>>,
    expanded: HashSet<String>,
    pub selected: Option<String>,
}

struct Row {
    path: String,
    name: String,
    depth: usize,
    dir: bool,
    open: bool,
}

impl Tree {
    pub fn new(root: String, windows: bool) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(root.clone());
        Self {
            root,
            windows,
            children: HashMap::new(),
            expanded,
            selected: None,
        }
    }

    fn sep(&self) -> char {
        if self.windows {
            '\\'
        } else {
            '/'
        }
    }

    pub fn join(&self, dir: &str, name: &str) -> String {
        let sep = self.sep();
        if dir.ends_with(sep) {
            format!("{dir}{name}")
        } else {
            format!("{dir}{sep}{name}")
        }
    }

    /// A path as Claude wrote it (relative to the root, or absolute) as an absolute host path.
    pub fn absolute(&self, path: &str) -> String {
        let path = path.trim();
        let is_abs = path.starts_with('/') || path.starts_with('\\') || path.starts_with('~') || path.as_bytes().get(1) == Some(&b':');
        let joined = if is_abs {
            path.to_string()
        } else {
            self.join(&self.root, path.trim_start_matches("./").trim_start_matches(".\\"))
        };
        if self.windows {
            joined.replace('/', "\\")
        } else {
            joined
        }
    }

    /// For the breadcrumb: relative to the root when inside it.
    pub fn relative(&self, path: &str) -> String {
        let rel = path
            .strip_prefix(&self.root)
            .map(|r| r.trim_start_matches(['/', '\\']))
            .filter(|r| !r.is_empty());
        rel.unwrap_or(path).replace('\\', "/")
    }

    fn rows(&self) -> Vec<Row> {
        let mut out = Vec::new();
        self.push_rows(&self.root, 1, &mut out);
        out
    }

    fn push_rows(&self, dir: &str, depth: usize, out: &mut Vec<Row>) {
        let Some(entries) = self.children.get(dir) else { return };
        for e in entries {
            let path = self.join(dir, &e.name);
            let open = e.dir && self.expanded.contains(&path);
            out.push(Row {
                path: path.clone(),
                name: e.name.clone(),
                depth,
                dir: e.dir,
                open,
            });
            if open {
                self.push_rows(&path, depth + 1, out);
            }
        }
    }
}

impl Workspace {
    pub fn load_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        let target = dir.clone();
        self.call_remote(Op::ListEntries { path: dir }, cx, move |this, outcome, _| {
            if let Some(remote) = this.remote_mut() {
                let entries = if outcome.ok {
                    serde_json::from_str(&outcome.output).unwrap_or_default()
                } else {
                    Vec::new()
                };
                remote.tree.children.insert(target, entries);
            }
        });
    }

    /// Reloads every open directory (after Claude may have created or removed files).
    pub fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let dirs: Vec<String> = match self.remote() {
            Some(r) => r
                .tree
                .expanded
                .iter()
                .filter(|d| r.tree.children.contains_key(*d))
                .cloned()
                .collect(),
            None => return,
        };
        for d in dirs {
            self.load_dir(d, cx);
        }
    }

    fn click_row(&mut self, path: String, dir: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        if dir {
            if !remote.tree.expanded.remove(&path) {
                remote.tree.expanded.insert(path.clone());
                if !remote.tree.children.contains_key(&path) {
                    self.load_dir(path, cx);
                }
            }
            cx.notify();
        } else {
            self.open_file(&path, cx);
        }
    }

    pub fn render_tree_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(theme::TREE_WIDTH)
            .h_full()
            .bg(color(theme::BG));
        let connected = self.remote().is_some();
        let header = bar()
            .pl(px(12.))
            .pr(px(4.))
            .gap(px(2.))
            .child(div().flex_1().text_color(color(theme::MUTED)).child("Arquivos"))
            .when(connected, |d| {
                d.child(
                    icon_button("refresh-tree", Icon::Refresh, false)
                        .tooltip(tooltip("Recarregar"))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_tree(cx))),
                )
            })
            .child(
                icon_button("hide-files", Icon::Panel, true)
                    .tooltip(tooltip(format!("Ocultar arquivos  {}", shortcut("b"))))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_files(cx))),
            );
        let Some(remote) = self.remote() else {
            return pane.child(header).child(
                div()
                    .p(px(14.))
                    .text_size(px(12.))
                    .text_color(color(theme::DIM))
                    .child("Os arquivos do computador remoto aparecem aqui."),
            );
        };
        let tree = &remote.tree;
        let root_name = tree
            .root
            .rsplit(['/', '\\'])
            .find(|s| !s.is_empty())
            .unwrap_or(&tree.root)
            .to_string();
        let rows = tree.rows().into_iter().map(|row| {
            let selected = tree.selected.as_deref() == Some(row.path.as_str());
            let (path, dir) = (row.path.clone(), row.dir);
            let glyph = match (row.dir, row.open) {
                (true, true) => Icon::FolderOpen,
                (true, false) => Icon::Folder,
                _ => Icon::File,
            };
            div()
                .id(SharedString::from(row.path.clone()))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .h(theme::TREE_ROW)
                .pl(px(10. + theme::TREE_INDENT * row.depth as f32))
                .pr(px(8.))
                .cursor_pointer()
                .when(selected, |d| d.bg(color(theme::SELECTED)))
                .when(!selected, |d| d.hover(|s| s.bg(color(theme::HOVER))))
                .child(icon(glyph, color(theme::MUTED)).size(px(13.)))
                .child(div().min_w_0().truncate().text_color(color(theme::TEXT)).child(row.name))
                .on_click(cx.listener(move |this, _, _, cx| this.click_row(path.clone(), dir, cx)))
        });
        pane.child(header).child(
            div()
                .id("tree")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .py(px(4.))
                .text_size(theme::UI_TEXT)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(theme::TREE_ROW)
                        .px(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(theme::TEXT_BRIGHT))
                        .child(root_name),
                )
                .children(rows),
        )
    }
}
