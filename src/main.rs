#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(all(target_os = "macos", not(feature = "sandbox")))]
mod apple;
mod cloud;
#[cfg(feature = "demo")]
mod demo;
#[path = "demo/task.rs"]
mod demo_task;
#[cfg(feature = "sandbox")]
mod sandbox;
mod sync;
mod ui;
mod workspace;

use gpui_kit::{component::TitleBar, *};
use ui::MainApp;

const WINDOW_TITLE: &str = if cfg!(feature = "sandbox") {
    "Arc · 隔离测试（退出后清空）"
} else if cfg!(feature = "demo") {
    "Arc · 演示模式"
} else {
    "Arc"
};

fn main() -> std::io::Result<()> {
    #[cfg(feature = "sandbox")]
    let Some(workspace) = sandbox::start()? else {
        return Ok(());
    };
    #[cfg(not(feature = "sandbox"))]
    let workspace = workspace::Workspace::local()?;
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
