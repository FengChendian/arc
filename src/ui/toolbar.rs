use super::{MainApp, Route};
use gpui_kit::{
    assets::IconName,
    component::{ActiveTheme, Icon, h_flex, input::Input},
    prelude::FluentBuilder,
    *,
};

impl MainApp {
    fn title(&self, route: Route) -> SharedString {
        match route {
            Route::EntryDetail(index) => self.workspace.entries[index].name.clone().into(),
            _ => self.workspace.label(route).into(),
        }
    }

    pub fn toolbar(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let parent = match self.route {
            Route::Exclusions(index) => Route::EntryDetail(index),
            _ => self.workspace.top_level_route(self.route),
        };
        let breadcrumb = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .text_lg()
            .when(parent != self.route, |row| {
                let label = self.title(parent);
                row.child(
                    base::Button::new("back")
                        .accessibility_label(format!("返回{label}"))
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|btn| btn.text_color(theme.foreground))
                        .min_w_0()
                        .max_w(px(220.))
                        .child(div().truncate().child(label))
                        .on_click(
                            cx.listener(move |app, _, window, cx| app.navigate(parent, window, cx)),
                        ),
                )
                .child(div().text_color(theme.muted_foreground).child("/"))
            })
            .child(
                div()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title(self.route)),
            );

        let search_width = if !self.collapsed && window.viewport_size().width < px(1020.) {
            194.
        } else {
            280.
        };
        let task = match self.route {
            Route::EntryDetail(index) => self.workspace.task_for(index),
            Route::Tasks => self.workspace.task.as_ref(),
            _ => None,
        };
        h_flex()
            .h(px(64.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .px_6()
            .gap_2()
            .child(breadcrumb)
            .when_some(self.workspace.search_hint(self.route), |row, hint| {
                row.child(
                    Input::new(&self.search)
                        .id("search")
                        .aria_label(hint)
                        .prefix(
                            Icon::new(IconName::Search)
                                .size_4()
                                .text_color(theme.muted_foreground),
                        )
                        .cleanable(true)
                        .w(px(search_width)),
                )
            })
            .map(|row| match self.route {
                Route::Home(kind) => row.child(self.create_button(kind, cx)),
                _ => row,
            })
            .when_some(task, |row, task| row.child(task.actions(cx)))
    }
}
