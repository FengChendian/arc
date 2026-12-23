mod components;
mod create;
mod files;
mod home;
mod navigator;
mod route;
mod storage;
mod sync;
mod tasks;
mod toolbar;

use crate::{
    WINDOW_TITLE,
    workspace::{Kind, Workspace},
};
use components::{empty_state, panel};
use files::FileFilter;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Theme, ThemeMode, TitleBar, h_flex,
        input::{InputEvent, InputState},
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};
use route::Route;

pub struct MainApp {
    workspace: Workspace,
    home_scroll: ScrollHandle,
    route: Route,
    collapsed: bool,
    search: Entity<InputState>,
    filter: FileFilter,
}

impl MainApp {
    pub fn new(mut workspace: Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::check_storage_on_startup(&mut workspace, cx);
        #[cfg(feature = "demo")]
        tasks::subscribe(cx);
        let route = Route::Home(Kind::Project);
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(workspace.search_hint(route).unwrap_or_default())
        });
        cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();

        Self {
            workspace,
            home_scroll: ScrollHandle::new(),
            route,
            collapsed: false,
            search,
            filter: FileFilter::All,
        }
    }

    fn navigate(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if self.route == route {
            return;
        }

        self.route = route;
        self.home_scroll.set_offset(Point::default());
        self.filter = FileFilter::All;
        self.search.update(cx, |state, cx| {
            state.set_value("", window, cx);
            if let Some(hint) = self.workspace.search_hint(route) {
                state.set_placeholder(hint, window, cx);
            }
        });
        cx.notify();
    }

    fn settings(&self, cx: &App) -> impl IntoElement {
        panel(cx).p_5().child(
            h_flex().justify_between().child("深色模式").child(
                Switch::new("dark-mode")
                    .accessibility_label("深色模式")
                    .checked(cx.theme().is_dark())
                    .on_change(|checked, window, cx| {
                        let mode = if *checked {
                            ThemeMode::Dark
                        } else {
                            ThemeMode::Light
                        };
                        Theme::change(mode, Some(window), cx);
                    }),
            ),
        )
    }

    fn content(&self, cx: &Context<Self>) -> Div {
        let body = v_flex().p_6().gap_6().flex_shrink_0();
        let query = self.search.read(cx).value().trim().to_lowercase();
        match self.route {
            Route::Home(kind) => self.home(body, kind, &query, cx),
            Route::EntryDetail(index) => {
                let entry = &self.workspace.entries[index];
                let kind = entry.kind;
                let body = body.when_some(entry.binding.as_ref(), |body, binding| {
                    body.child(self.sync_panel(index, binding, cx))
                });
                let body = body.when(!entry.description.is_empty(), |body| {
                    body.child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(entry.description.clone()),
                    )
                });
                let body = body.when_some(self.workspace.task_for(index), |body, task| {
                    body.child(task.summary(cx))
                        .child(task.progress(&entry.name, cx))
                });
                if self.has_matching_files("") {
                    body.child(self.file_list(&query, cx))
                } else if entry
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.running || b.error.is_some() || b.initial.is_some())
                {
                    body
                } else {
                    body.child(empty_state(
                        kind.icon(),
                        format!("这个{}还没有文件", kind.label()),
                        cx,
                    ))
                }
            }
            Route::Tasks => {
                let body = body.when_some(self.workspace.task.as_ref(), |body, task| {
                    body.child(task.progress(&self.workspace.entries[task.project].name, cx))
                });
                if self.workspace.task.is_some() || self.has_matching_files("") {
                    body.child(self.file_list(&query, cx))
                } else {
                    body.child(empty_state(IconName::RefreshCw, "暂无同步任务", cx))
                }
            }
            Route::History if self.has_matching_files("") => body.child(self.file_list(&query, cx)),
            Route::History => body.child(empty_state(IconName::Clock, "暂无同步记录", cx)),
            Route::Settings => body.child(self.settings(cx)),
        }
    }
}

impl Render for MainApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let workspace = h_flex()
            .flex_1()
            .min_h_0()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_sm()
            .child(self.sidebar(window, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.toolbar(window, cx))
                    .child(
                        div()
                            .id(format!("page-{:?}", self.route))
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .when(matches!(self.route, Route::Home(_)), |view| {
                                view.track_scroll(&self.home_scroll)
                            })
                            .child(self.content(cx)),
                    ),
            );
        v_flex()
            .size_full()
            .when(cfg!(target_os = "windows"), |root| {
                root.child(
                    TitleBar::new()
                        .bg(cx.theme().title_bar)
                        .child(div().text_sm().child(WINDOW_TITLE)),
                )
            })
            .child(workspace)
    }
}
