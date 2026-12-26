#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cloud;
#[cfg(feature = "demo")]
mod demo;
#[path = "demo/task.rs"]
mod demo_task;
mod sync;
mod ui;
mod workspace;

use gpui_kit::{component::TitleBar, *};
use ui::MainApp;
use workspace::Workspace;

const WINDOW_TITLE: &str = if cfg!(feature = "demo") {
    "Arc · 演示模式"
} else {
    "Arc"
};

fn main() -> std::io::Result<()> {
    let workspace = Workspace::local()?;
    application().with_assets(assets::AllAssets).run(move |cx| {
        init(cx);
        let bounds = Bounds::centered(None, size(px(1200.), px(700.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(880.), px(520.))),
            ..if cfg!(target_os = "windows") {
                TitleBar::window_options()
            } else {
                WindowOptions::default()
            }
        };
        open_window(options, cx, move |window, cx| {
            window.set_window_title(WINDOW_TITLE);
            cx.new(|cx| MainApp::new(workspace, window, cx))
        })
        .detach_and_log_err(cx);
    });
    Ok(())
}
