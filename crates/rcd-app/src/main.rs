//! RemoteClaudeDesk: access another computer by its ID, with that computer's user approving
//! each connection, and let Claude Code (running here, through the local proxy) work on it.

// Release builds on Windows are GUI apps: no console window behind them.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod editor;
mod highlight;
mod home;
mod icons;
mod menus;
mod terminal_view;
mod text_field;
mod theme;
mod thread;
mod tree;
mod ui;
mod workspace;

use gpui::{actions, point, prelude::*, px, size, App, Application, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions};

use crate::workspace::Workspace;

actions!(remote_claude_desk, [Quit]);

fn main() {
    // Host, sessions and the agent run on Tokio; the window talks to them over channels.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    Application::new().with_assets(icons::Assets).run(move |cx: &mut App| {
        theme::init_fonts(&cx.text_system().all_font_names());
        text_field::bind_keys(cx);
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("alt-f4", Quit, None)]);
        // Pane toggles (shown in their tooltips via `ui::shortcut`). Off macOS they take Shift as
        // well, so Ctrl+B and Ctrl+E still reach the remote terminal.
        let (editor, files) = if cfg!(target_os = "macos") {
            ("cmd-e", "cmd-b")
        } else {
            ("ctrl-shift-e", "ctrl-shift-b")
        };
        cx.bind_keys([
            KeyBinding::new(editor, menus::ToggleEditor, Some("Workspace")),
            KeyBinding::new(files, menus::ToggleFiles, Some("Workspace")),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1480.), px(880.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("RemoteClaudeDesk".into()),
                    appears_transparent: true,
                    // Centered in the title bar (theme::TITLE_BAR_HEIGHT).
                    traffic_light_position: Some(point(px(14.), px(11.))),
                }),
                window_min_size: Some(size(px(900.), px(560.))),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Workspace::new(handle.clone(), window, cx)),
        )
        .expect("open window");
        cx.activate(true);
    });
    drop(runtime);
}
