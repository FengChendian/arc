use gpui_kit::{
    assets::IconName,
    component::{ActiveTheme, Icon, v_flex},
    *,
};

pub fn empty_state(icon: IconName, message: impl Into<SharedString>, cx: &App) -> Div {
    panel(cx)
        .items_center()
        .py_12()
        .gap_3()
        .text_color(cx.theme().muted_foreground)
        .child(Icon::new(icon).size_8())
        .child(message.into())
}

pub fn panel(cx: &App) -> Div {
    v_flex()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
        .bg(cx.theme().background)
}
