//! The right pane: the remote file tree, loaded one directory at a time, with live search
//! filtering, folder disclosure chevrons, loading indicators, and collapse-all. Its rows also
//! download and upload (see `transfers`): a button on hover, and files dropped on a folder.

use std::collections::{HashMap, HashSet};

use gpui::{div, prelude::*, px, Context, Focusable, FontWeight, SharedString, Window};
use rcd_core::protocol::Op;
use rcd_core::tools::DirEntry;

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{icon_button, spinner, tooltip, Ellipsis as _};
use crate::workspace::{bar, Workspace};

pub struct Tree {
    pub root: String,
    windows: bool,
    children: HashMap<String, Vec<DirEntry>>,
    expanded: HashSet<String>,
    loading: HashSet<String>,
    pub selected: Option<String>,
}

enum RowKind {
    Entry {
        path: String,
        name: String,
        depth: usize,
        dir: bool,
        open: bool,
        loading: bool,
    },
    Empty {
        parent: String,
        depth: usize,
    },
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
            loading: HashSet::new(),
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

    /// Opens `dir`; whether it still has to be loaded.
    pub fn expand(&mut self, dir: &str) -> bool {
        let opened = self.expanded.insert(dir.to_string());
        opened || !self.children.contains_key(dir)
    }

    /// The folder `path` is in (the root for anything at its top).
    pub fn parent_of(&self, path: &str) -> String {
        match path.trim_end_matches(['/', '\\']).rfind(['/', '\\']) {
            Some(0) => path[..1].to_string(),
            Some(i) if path[..i].ends_with(':') => path[..=i].to_string(),
            Some(i) => path[..i].to_string(),
            None => self.root.clone(),
        }
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
        self.expanded.insert(self.root.clone());
    }

    fn rows(&self, filter: &str) -> Vec<RowKind> {
        let mut out = Vec::new();
        let needle = filter.trim().to_lowercase();
        if needle.is_empty() {
            self.push_rows(&self.root, 0, &mut out);
        } else {
            self.push_filtered(&self.root, &needle, &mut out);
        }
        out
    }

    fn push_rows(&self, dir: &str, depth: usize, out: &mut Vec<RowKind>) {
        let Some(entries) = self.children.get(dir) else {
            return;
        };
        if entries.is_empty() && depth > 0 {
            out.push(RowKind::Empty {
                parent: dir.to_string(),
                depth,
            });
            return;
        }
        for e in entries {
            let path = self.join(dir, &e.name);
            let open = e.dir && self.expanded.contains(&path);
            let loading = e.dir && self.loading.contains(&path);
            out.push(RowKind::Entry {
                path: path.clone(),
                name: e.name.clone(),
                depth,
                dir: e.dir,
                open,
                loading,
            });
            if open {
                self.push_rows(&path, depth + 1, out);
            }
        }
    }

    fn push_filtered(&self, dir: &str, needle: &str, out: &mut Vec<RowKind>) {
        let Some(entries) = self.children.get(dir) else {
            return;
        };
        for e in entries {
            let path = self.join(dir, &e.name);
            if e.name.to_lowercase().contains(needle) {
                out.push(RowKind::Entry {
                    path: path.clone(),
                    name: self.relative(&path),
                    depth: 0,
                    dir: e.dir,
                    open: e.dir && self.expanded.contains(&path),
                    loading: e.dir && self.loading.contains(&path),
                });
            }
            if e.dir {
                self.push_filtered(&path, needle, out);
            }
        }
    }
}

fn file_icon_color(name: &str) -> u32 {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => theme::NUMBER,
        Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs") => theme::YELLOW,
        Some("py" | "rb") => theme::GREEN,
        Some("json" | "toml" | "yml" | "yaml") => theme::PURPLE,
        Some("md" | "txt") => theme::ACCENT,
        Some("sh" | "bash" | "zsh" | "ps1") => theme::TYPE,
        _ => theme::MUTED,
    }
}

impl Workspace {
    pub fn load_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.tree.loading.insert(dir.clone());
        }
        let target = dir.clone();
        self.call_remote(Op::ListEntries { path: dir }, cx, move |this, outcome, _| {
            if let Some(remote) = this.remote_mut() {
                remote.tree.loading.remove(&target);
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
                .filter(|d| r.tree.children.contains_key(*d) || *d == &r.tree.root)
                .cloned()
                .collect(),
            None => return,
        };
        for d in dirs {
            self.load_dir(d, cx);
        }
    }

    fn collapse_tree(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.tree.collapse_all();
        }
        cx.notify();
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

    pub fn render_tree_pane(&mut self, width: gpui::Pixels, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div().flex().flex_col().flex_none().w(width).h_full().bg(color(theme::BG));
        let Some(remote) = self.remote() else { return pane };

        let filter_text = self.tree_filter.read(cx).text().to_string();
        let filter_focused = self.tree_filter.focus_handle(cx).is_focused(window);
        let root_loading = remote.tree.loading.contains(&remote.tree.root);

        let header = bar()
            .pl(px(12.))
            .pr(px(6.))
            .gap(px(2.))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child("Arquivos"),
            )
            .child(
                icon_button("upload-tree", Icon::Upload, false)
                    .tooltip(tooltip("Enviar arquivos para a pasta da sessão (ou arraste-os para uma pasta)"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(root) = this.remote().map(|r| r.tree.root.clone()) {
                            this.pick_upload(root, cx);
                        }
                    })),
            )
            .child(
                icon_button("collapse-tree", Icon::CollapseAll, false)
                    .tooltip(tooltip("Recolher todas as pastas"))
                    .on_click(cx.listener(|this, _, _, cx| this.collapse_tree(cx))),
            )
            .child(
                icon_button("refresh-tree", Icon::Refresh, false)
                    .tooltip(tooltip("Recarregar arquivos"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_tree(cx))),
            );

        let filter_bar = div()
            .flex()
            .flex_none()
            .items_center()
            .px(px(8.))
            .py(px(6.))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .id("tree-filter-box")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .w_full()
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(if filter_focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.tree_filter.update(cx, |f, _| f.focus(window))))
                    .child(icon(Icon::Search, color(theme::DIM)).size(px(12.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(theme::UI_SMALL)
                            .child(self.tree_filter.clone()),
                    )
                    .when(!filter_text.is_empty(), |d| {
                        d.child(
                            div()
                                .id("clear-tree-filter")
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(18.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(color(theme::HOVER_STRONG)))
                                .active(|s| s.bg(color(theme::SELECTED)))
                                .tooltip(tooltip("Limpar filtro"))
                                .child(icon(Icon::Close, color(theme::MUTED)).size(px(11.)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.tree_filter.update(cx, |f, cx| f.set_text("", cx));
                                })),
                        )
                    }),
            );

        let tree = &remote.tree;
        let root_name = tree
            .root
            .rsplit(['/', '\\'])
            .find(|s| !s.is_empty())
            .unwrap_or(&tree.root)
            .to_string();
        let root_path = tree.root.clone();

        // Before the rows, which hold on to `cx` until they are drawn.
        let transfers = self.render_transfers(cx);
        let drop_root = root_path.clone();
        let rows = tree.rows(&filter_text);
        let no_matches = !filter_text.trim().is_empty() && rows.is_empty();
        let rendered_rows = rows.into_iter().enumerate().map(|(row_ix, row)| match row {
            RowKind::Entry {
                path,
                name,
                depth,
                dir,
                open,
                loading,
            } => {
                let selected = tree.selected.as_deref() == Some(path.as_str());
                let click_path = path.clone();
                let tip_path = path.clone();
                let download_path = path.clone();
                // Dropped files go into the folder, or next to the file.
                let drop_dir = if dir { path.clone() } else { tree.parent_of(&path) };
                let upload_dir = path.clone();
                let glyph = match (dir, open) {
                    (true, true) => Icon::FolderOpen,
                    (true, false) => Icon::Folder,
                    _ => Icon::File,
                };
                let icon_col = if dir {
                    if open {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    }
                } else {
                    file_icon_color(&name)
                };
                div()
                    .id(SharedString::from(path))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(5.))
                    .h(theme::TREE_ROW)
                    .pl(px(8. + theme::TREE_INDENT * depth as f32))
                    .pr(px(8.))
                    .cursor_pointer()
                    .tooltip(tooltip(tip_path))
                    .when(selected, |d| d.bg(color(theme::SELECTED)).text_color(color(theme::TEXT_BRIGHT)))
                    .when(!selected, |d| d.hover(|s| s.bg(color(theme::HOVER))))
                    .child(if dir {
                        if loading {
                            spinner(SharedString::from(format!("dir-load:{click_path}")), px(11.), theme::ACCENT).into_any_element()
                        } else {
                            icon(if open { Icon::ChevronDown } else { Icon::ChevronRight }, color(theme::DIM))
                                .size(px(11.))
                                .into_any_element()
                        }
                    } else {
                        div().w(px(11.)).flex_none().into_any_element()
                    })
                    .child(icon(glyph, color(icon_col)).size(px(13.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .ellipsis()
                            .text_color(color(if selected { theme::TEXT_BRIGHT } else { theme::TEXT }))
                            .child(name),
                    )
                    .group("tree-row")
                    .when(dir, |d| {
                        d.child(
                            row_action(("upload-row", row_ix), Icon::Upload)
                                .tooltip(tooltip("Enviar arquivos para esta pasta"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.pick_upload(upload_dir.clone(), cx);
                                })),
                        )
                    })
                    .child(
                        row_action(("download-row", row_ix), Icon::Download)
                            .tooltip(tooltip(if dir {
                                "Baixar a pasta para Downloads"
                            } else {
                                "Baixar para Downloads"
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.download_remote(download_path.clone(), cx);
                            })),
                    )
                    .drag_over::<gpui::ExternalPaths>(|style, _, _, _| {
                        style.bg(color(theme::SELECTED)).text_color(color(theme::TEXT_BRIGHT))
                    })
                    .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                        this.upload_to(drop_dir.clone(), paths.paths().to_vec(), cx);
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.click_row(click_path.clone(), dir, cx)))
                    .into_any_element()
            }
            RowKind::Empty { parent, depth } => div()
                .id(SharedString::from(format!("empty:{parent}")))
                .flex()
                .flex_none()
                .items_center()
                .h(theme::TREE_ROW)
                .pl(px(24. + theme::TREE_INDENT * depth as f32))
                .text_size(px(11.5))
                .italic()
                .text_color(color(theme::DIM))
                .child("(pasta vazia)")
                .into_any_element(),
        });

        pane.child(header)
            .child(filter_bar)
            .child(
                div()
                    .id("tree")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .py(px(4.))
                    .text_size(theme::UI_TEXT)
                    // Dropped anywhere else in the tree: into the session folder.
                    .drag_over::<gpui::ExternalPaths>(|style, _, _, _| style.bg(color(theme::HOVER)))
                    .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                        this.upload_to(drop_root.clone(), paths.paths().to_vec(), cx);
                    }))
                    .child(
                        div()
                            .id("tree-root")
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(theme::TREE_ROW)
                            .px(px(10.))
                            .tooltip(tooltip(root_path))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(icon(Icon::FolderOpen, color(theme::ACCENT)).size(px(13.)))
                            .child(div().flex_1().min_w_0().ellipsis().child(root_name))
                            .when(root_loading, |d| d.child(spinner("root-load", px(11.), theme::ACCENT))),
                    )
                    .children(rendered_rows)
                    .when(no_matches, |d| {
                        d.child(
                            div()
                                .px(px(12.))
                                .py(px(12.))
                                .text_size(theme::UI_SMALL)
                                .text_color(color(theme::DIM))
                                .child("Nenhum arquivo carregado corresponde ao filtro."),
                        )
                    }),
            )
            .when_some(transfers, |pane, list| pane.child(list))
    }
}

/// A small button at the end of a row, shown while the row is hovered.
fn row_action(id: (&'static str, usize), glyph: Icon) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(20.))
        .rounded(px(4.))
        .cursor_pointer()
        .invisible()
        .group_hover("tree-row", |s| s.visible())
        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(icon(glyph, color(theme::MUTED)).size(px(12.)))
}

#[cfg(test)]
mod tests {
    use super::Tree;

    #[test]
    fn parents_of_paths_on_either_os() {
        let unix = Tree::new("/home/u/proj".into(), false);
        assert_eq!(unix.parent_of("/home/u/proj/src/main.rs"), "/home/u/proj/src");
        assert_eq!(unix.parent_of("/etc"), "/");
        let windows = Tree::new("C:\\work".into(), true);
        assert_eq!(windows.parent_of("C:\\work\\a.txt"), "C:\\work");
        assert_eq!(windows.parent_of("C:\\a.txt"), "C:\\");
        assert_eq!(windows.parent_of("a.txt"), "C:\\work");
    }
}
