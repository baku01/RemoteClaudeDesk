//! RemoteClaudeDesk: access another computer by its ID, with that computer's user approving
//! each connection, and let Claude (running here, through the Claude Code CLI or the Anthropic
//! API) work on it.

// Release builds on Windows are GUI apps: no console window behind them.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod editor;
mod highlight;
mod home;
mod icons;
mod markdown;
mod menus;
mod platform_icon;
mod selectable_text;
mod sessions;
mod terminal_view;
mod text_field;
mod theme;
mod thread;
mod transfers;
mod tree;
mod ui;
mod workspace;

use gpui::{
    actions, point, prelude::*, px, size, App, Application, Bounds, KeyBinding, Menu, MenuItem, SystemMenuType, TitlebarOptions,
    WindowBounds, WindowOptions,
};

use crate::workspace::{OpenTerminal, Workspace};

actions!(remote_claude_desk, [Quit]);

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    Application::new().with_assets(icons::Assets).run(move |cx: &mut App| {
        platform_icon::init();
        theme::init_fonts(&cx.text_system().all_font_names());
        text_field::bind_keys(cx);
        selectable_text::bind_keys(cx);
        editor::bind_keys(cx);

        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("alt-f4", Quit, None)]);
        let (editor_key, files_key, term_key) = if cfg!(target_os = "macos") {
            ("cmd-e", "cmd-b", "cmd-j")
        } else {
            ("ctrl-shift-e", "ctrl-shift-b", "ctrl-shift-j")
        };
        cx.bind_keys([
            KeyBinding::new(editor_key, menus::ToggleEditor, Some("Workspace")),
            KeyBinding::new(files_key, menus::ToggleFiles, Some("Workspace")),
            KeyBinding::new(term_key, OpenTerminal, Some("Workspace")),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_menus(vec![
            Menu {
                name: "RemoteClaudeDesk".into(),
                items: vec![
                    MenuItem::os_submenu("Serviços", SystemMenuType::Services),
                    MenuItem::separator(),
                    MenuItem::action("Sair do RemoteClaudeDesk", Quit),
                ],
            },
            Menu {
                name: "Editar".into(),
                items: vec![
                    MenuItem::action("Desfazer", text_field::Undo),
                    MenuItem::action("Refazer", text_field::Redo),
                    MenuItem::separator(),
                    MenuItem::action("Recortar", text_field::Cut),
                    MenuItem::action("Copiar", text_field::Copy),
                    MenuItem::action("Colar", text_field::Paste),
                    MenuItem::action("Selecionar Tudo", text_field::SelectAll),
                ],
            },
            Menu {
                name: "Visualizar".into(),
                items: vec![
                    MenuItem::action("Alternar Editor", menus::ToggleEditor),
                    MenuItem::action("Alternar Arquivos", menus::ToggleFiles),
                    MenuItem::action("Abrir Terminal Remoto", OpenTerminal),
                    MenuItem::separator(),
                    MenuItem::action("Buscar no Arquivo", editor::EditorFind),
                ],
            },
        ]);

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
                    traffic_light_position: Some(point(px(14.), px(12.))),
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
