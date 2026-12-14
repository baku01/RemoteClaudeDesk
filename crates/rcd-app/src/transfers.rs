//! Downloading and uploading files from the file tree (`rcd_core::transfer`): the actions, and
//! the list of transfers with their progress under the tree.
//!
//! Downloads go to this computer's Downloads folder, as in a browser, under a name not taken
//! yet. Uploads go into a folder of the tree: dropped on it from Finder or Explorer, or picked
//! with its button. Each transfer belongs to the session; disconnecting stops it.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use gpui::{div, prelude::*, px, Context, PathPromptOptions, SharedString, WeakEntity};
use rcd_core::transfer::{self, Progress};

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{icon_button, tooltip, Ellipsis as _};
use crate::workspace::Workspace;

/// Finished transfers kept in the list, below the running ones.
const KEEP_FINISHED: usize = 8;

pub struct TransferView {
    pub id: u64,
    pub upload: bool,
    /// The file or folder's name, or `3 itens`.
    pub label: String,
    /// Where it goes: the remote folder, or this computer's Downloads folder.
    pub target: String,
    pub progress: Arc<Progress>,
    pub state: TransferState,
    task: Option<tokio::task::AbortHandle>,
}

pub enum TransferState {
    Running,
    /// For a download, what was saved here.
    Done(Option<PathBuf>),
    Failed(String),
    Cancelled,
}

impl Drop for TransferView {
    /// A transfer never outlives its session in the window (it holds the connection open).
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Workspace {
    /// Downloads `path` (a file or a folder on the host) to the Downloads folder.
    pub fn download_remote(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(remote) = self.remote() else { return };
        let session = remote.session.clone();
        let into = transfer::downloads_dir();
        let label = transfer::file_name_of(&path);
        let progress = Arc::new(Progress::default());
        let task = {
            let progress = progress.clone();
            let into = into.clone();
            self.rt
                .spawn(async move { transfer::download(&session, &path, &into, &progress).await.map(Some) })
        };
        self.track_transfer(false, label, into.display().to_string(), progress, task, None, cx);
    }

    /// Uploads `paths` (files and folders here) into the remote folder `dir`.
    pub fn upload_to(&mut self, dir: String, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let Some(remote) = self.remote() else { return };
        if remote.closed.is_some() {
            return;
        }
        let label = match paths.as_slice() {
            [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            many => format!("{} itens", many.len()),
        };
        let target = remote.tree.relative(&dir);
        // Open the folder, so what arrives shows.
        if self.remote_mut().is_some_and(|r| r.tree.expand(&dir)) {
            self.load_dir(dir.clone(), cx);
        }
        let Some(remote) = self.remote() else { return };
        let session = remote.session.clone();
        let progress = Arc::new(Progress::default());
        let task = {
            let (progress, dir) = (progress.clone(), dir.clone());
            self.rt
                .spawn(async move { transfer::upload(&session, &paths, &dir, &progress).await.map(|_| None) })
        };
        self.track_transfer(true, label, target, progress, task, Some(dir), cx);
    }

    /// The system's file picker, then `upload_to`. Folders can be picked on macOS; Windows'
    /// picker takes files or folders, not both, so there folders are dragged in instead.
    pub fn pick_upload(&mut self, dir: String, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: cfg!(target_os = "macos"),
            multiple: true,
            prompt: Some("Enviar".into()),
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| this.upload_to(dir, paths, cx));
            }
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn track_transfer(
        &mut self,
        upload: bool,
        label: String,
        target: String,
        progress: Arc<Progress>,
        task: tokio::task::JoinHandle<anyhow::Result<Option<PathBuf>>>,
        refresh: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.transfer_seq += 1;
        let id = self.transfer_seq;
        let Some(remote) = self.remote_mut() else {
            task.abort();
            return;
        };
        remote.transfers.push(TransferView {
            id,
            upload,
            label,
            target,
            progress,
            state: TransferState::Running,
            task: Some(task.abort_handle()),
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let state = match result {
                    Ok(Ok(saved)) => TransferState::Done(saved),
                    Ok(Err(e)) => TransferState::Failed(format!("{e:#}")),
                    Err(e) if e.is_cancelled() => TransferState::Cancelled,
                    Err(e) => TransferState::Failed(e.to_string()),
                };
                let toast = match (&state, upload) {
                    (TransferState::Done(_), false) => Some(("Baixado na pasta Downloads".to_string(), theme::GREEN)),
                    (TransferState::Done(_), true) => Some(("Enviado".to_string(), theme::GREEN)),
                    (TransferState::Failed(_), false) => Some(("O download falhou".to_string(), theme::RED)),
                    (TransferState::Failed(_), true) => Some(("O envio falhou".to_string(), theme::RED)),
                    _ => None,
                };
                let Some(remote) = this.remote_mut() else { return };
                let Some(view) = remote.transfers.iter_mut().find(|t| t.id == id) else {
                    return;
                };
                view.task = None;
                view.state = state;
                // Whatever arrived shows in the tree, even if not all of it did.
                if let Some(dir) = refresh {
                    this.load_dir(dir, cx);
                }
                if let Some((message, accent)) = toast {
                    this.show_toast(message, accent, cx);
                }
                this.trim_transfers();
                cx.notify();
            });
        })
        .detach();
        self.tick_transfers(cx);
        cx.notify();
    }

    /// Redraws while something is moving, for the progress bars.
    fn tick_transfers(&mut self, cx: &mut Context<Self>) {
        if self.transfer_ticking {
            return;
        }
        self.transfer_ticking = true;
        cx.spawn(async move |this: WeakEntity<Self>, cx| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let running = this
                .update(cx, |this, cx| {
                    let running = this
                        .remote()
                        .is_some_and(|r| r.transfers.iter().any(|t| matches!(t.state, TransferState::Running)));
                    if running {
                        cx.notify();
                    } else {
                        this.transfer_ticking = false;
                    }
                    running
                })
                .unwrap_or(false);
            if !running {
                break;
            }
        })
        .detach();
    }

    fn trim_transfers(&mut self) {
        let Some(remote) = self.remote_mut() else { return };
        let finished = remote
            .transfers
            .iter()
            .filter(|t| !matches!(t.state, TransferState::Running))
            .count();
        let mut extra = finished.saturating_sub(KEEP_FINISHED);
        remote.transfers.retain(|t| {
            if extra > 0 && !matches!(t.state, TransferState::Running) {
                extra -= 1;
                return false;
            }
            true
        });
    }

    pub fn cancel_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(view) = self.remote_mut().and_then(|r| r.transfers.iter_mut().find(|t| t.id == id)) {
            if let Some(task) = &view.task {
                task.abort();
            }
        }
        cx.notify();
    }

    pub fn dismiss_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.transfers.retain(|t| t.id != id || matches!(t.state, TransferState::Running));
        }
        cx.notify();
    }

    pub fn clear_finished_transfers(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.transfers.retain(|t| matches!(t.state, TransferState::Running));
        }
        cx.notify();
    }

    /// The transfers under the file tree; nothing when there are none.
    pub fn render_transfers(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let remote = self.remote()?;
        if remote.transfers.is_empty() {
            return None;
        }
        let any_finished = remote.transfers.iter().any(|t| !matches!(t.state, TransferState::Running));
        let rows: Vec<_> = remote
            .transfers
            .iter()
            .rev()
            .map(|t| self.render_transfer(t, cx).into_any_element())
            .collect();
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .border_t_1()
                .border_color(color(theme::BORDER))
                .bg(color(theme::BAR))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(28.))
                        .pl(px(12.))
                        .pr(px(6.))
                        .text_size(theme::UI_SMALL)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(color(theme::TEXT_BRIGHT))
                        .child(div().flex_1().child("Transferências"))
                        .when(any_finished, |d| {
                            d.child(
                                div()
                                    .id("clear-transfers")
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_color(color(theme::MUTED))
                                    .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
                                    .tooltip(tooltip("Tirar da lista as que terminaram"))
                                    .on_click(cx.listener(|this, _, _, cx| this.clear_finished_transfers(cx)))
                                    .child("Limpar"),
                            )
                        }),
                )
                .child(
                    div()
                        .id("transfers")
                        .flex()
                        .flex_col()
                        .max_h(px(190.))
                        .overflow_y_scroll()
                        .pb(px(4.))
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    fn render_transfer(&self, t: &TransferView, cx: &mut Context<Self>) -> impl IntoElement {
        let id = t.id;
        let p = &t.progress;
        let (bytes, total) = (p.bytes.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed));
        let (files, files_total) = (p.files.load(Ordering::Relaxed), p.files_total.load(Ordering::Relaxed));
        let running = matches!(t.state, TransferState::Running);
        let (status, status_color): (String, u32) = match &t.state {
            TransferState::Running if total == 0 && files_total == 0 => ("Preparando…".into(), theme::MUTED),
            TransferState::Running => {
                let mut s = format!("{} de {}", bytes_label(bytes), bytes_label(total));
                if files_total > 1 {
                    s.push_str(&format!(" · {files} de {files_total} arquivos"));
                }
                (s, theme::MUTED)
            }
            TransferState::Done(_) => {
                let mut s = format!("Concluído · {}", bytes_label(total));
                if files_total > 1 {
                    s.push_str(&format!(" · {files_total} arquivos"));
                }
                (s, theme::GREEN)
            }
            TransferState::Failed(e) => (e.clone(), theme::RED),
            TransferState::Cancelled => ("Cancelado".into(), theme::DIM),
        };
        let saved = match &t.state {
            TransferState::Done(Some(path)) => Some(path.clone()),
            _ => None,
        };
        let direction = if t.upload {
            format!("Para {}", t.target)
        } else {
            "Para Downloads".to_string()
        };
        let fraction = p.fraction();
        let tip: SharedString = match &t.state {
            TransferState::Failed(e) => format!("{}\n{e}", t.label).into(),
            _ if saved.is_some() => "Mostrar na pasta".into(),
            _ => format!("{} · {direction}", t.label).into(),
        };
        div()
            .id(("transfer", id as usize))
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .py(px(5.))
            .text_size(theme::UI_SMALL)
            .tooltip(tooltip(tip))
            .when_some(saved, |d, path| {
                d.cursor_pointer()
                    .hover(|s| s.bg(color(theme::HOVER)))
                    .on_click(move |_, _, cx| cx.reveal_path(&path))
            })
            .child(icon(if t.upload { Icon::Upload } else { Icon::Download }, color(status_color)).size(px(13.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(div().ellipsis().text_color(color(theme::TEXT_BRIGHT)).child(t.label.clone()))
                    .when(running, |d| {
                        d.child(
                            div()
                                .h(px(3.))
                                .w_full()
                                .rounded_full()
                                .bg(color(theme::BORDER))
                                .child(div().h_full().rounded_full().bg(color(theme::ACCENT)).w(gpui::relative(fraction))),
                        )
                    })
                    .child(div().ellipsis().text_size(px(11.)).text_color(color(status_color)).child(status)),
            )
            .child(if running {
                icon_button(("cancel-transfer", id as usize), Icon::Stop, false)
                    .tooltip(tooltip("Cancelar"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.cancel_transfer(id, cx);
                    }))
            } else {
                icon_button(("dismiss-transfer", id as usize), Icon::Close, false)
                    .tooltip(tooltip("Tirar da lista"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dismiss_transfer(id, cx);
                    }))
            })
    }
}

/// `850 B`, `12,3 KB`, `4,5 MB`, `1,2 GB`.
pub fn bytes_label(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit]).replace('.', ",")
}

#[cfg(test)]
mod tests {
    use super::bytes_label;

    #[test]
    fn sizes_read_in_portuguese() {
        assert_eq!(bytes_label(850), "850 B");
        assert_eq!(bytes_label(12_595), "12,3 KB");
        assert_eq!(bytes_label(4_718_592), "4,5 MB");
        assert_eq!(bytes_label(1_288_490_189), "1,2 GB");
    }
}
