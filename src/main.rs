mod cloud;
mod create;
#[cfg(feature = "demo")]
mod demo;
mod files;
mod navigator;
mod tasks;
mod workspace;

use files::FileFilter;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Icon, Theme, ThemeMode, TitleBar, h_flex,
        input::{Input, InputEvent, InputState},
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};
use tasks::Status;
use workspace::{Kind, Route, Workspace};

const WINDOW_TITLE: &str = if cfg!(feature = "demo") {
    "Arc · 演示模式"
} else {
    "Arc"
};

impl Kind {
    fn icon(self) -> IconName {
        match self {
            Self::Project => IconName::Folder,
            Self::Library => IconName::Database,
        }
    }
}

struct MainApp {
    workspace: Workspace,
    home_scroll: ScrollHandle,
    route: Route,
    collapsed: bool,
    search: Entity<InputState>,
    filter: FileFilter,
}

impl MainApp {
    fn new(mut workspace: Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::check_storage_on_startup(&mut workspace, cx);
        #[cfg(feature = "demo")]
        demo::subscribe(cx);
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

    fn title(&self, route: Route) -> SharedString {
        match route {
            Route::EntryDetail(index) => self.workspace.entries[index].name.clone().into(),
            _ => self.workspace.label(route).into(),
        }
    }

    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let parent = self.workspace.top_level_route(self.route);
        let breadcrumb = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .text_lg()
            .when(parent != self.route, |row| {
                let label = self.workspace.label(parent);
                row.child(
                    base::Button::new("back")
                        .accessibility_label(format!("返回{label}"))
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|btn| btn.text_color(theme.foreground))
                        .child(label)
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

    fn entry(&self, index: usize, cx: &Context<Self>) -> impl IntoElement {
        let entry = &self.workspace.entries[index];
        let title = &entry.name;
        let destination = Route::EntryDetail(index);
        let theme = cx.theme();
        let count = entry.files.len();
        let task = self.workspace.task_for(index);
        let description = if let Some(task) = task {
            task.description()
        } else {
            let mut text = format!("{count} 个文件");
            if !entry.description.is_empty() {
                text.push_str(&format!("  ·  {}", entry.description));
            }
            text
        };
        let completed = entry
            .binding
            .as_ref()
            .is_none_or(|b| !b.running && b.initial.is_none() && b.error.is_none())
            && count > 0
            && task.is_none()
            && entry.files.iter().all(|file| file.status == Status::Done);
        base::Button::new(("entry", index))
            .accessibility_label(format!("打开{title}"))
            .w_full()
            .justify_start()
            .p_5()
            .gap_4()
            .line_height(relative(1.5))
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius_lg)
            .cursor_pointer()
            .hover(|s| {
                s.bg(theme.muted.opacity(0.4))
                    .border_color(theme.muted_foreground.opacity(0.45))
            })
            .child(
                h_flex()
                    .size_11()
                    .justify_center()
                    .rounded(theme.radius_lg)
                    .bg(theme.blue.opacity(0.09))
                    .text_color(theme.blue)
                    .child(Icon::new(entry.kind.icon()).size_6()),
            )
            .child(
                v_flex()
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(description),
                    ),
            )
            .when_some(task, |button, task| button.child(task.preview(cx)))
            .when_some(entry.binding.as_ref(), |button, binding| {
                if binding.running {
                    button.child(Status::Syncing.badge(cx))
                } else if binding.error.is_some() || binding.initial.is_some() {
                    button.child(Status::Paused.badge(cx))
                } else {
                    button
                }
            })
            .when(completed, |button| button.child(Status::Done.badge(cx)))
            .child(
                Icon::new(IconName::ChevronRight)
                    .size_4()
                    .text_color(theme.muted_foreground),
            )
            .on_click(cx.listener(move |app, _, window, cx| app.navigate(destination, window, cx)))
    }

    fn home(&self, body: Div, kind: Kind, query: &str, cx: &Context<Self>) -> Div {
        let entries = self
            .workspace
            .entries
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, entry)| entry.kind == kind && entry.name.to_lowercase().contains(query))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let body = body
            .when(self.workspace.load_failed, |body| {
                body.child(
                    div()
                        .text_color(cx.theme().danger)
                        .child("无法读取本地工作区，请检查工作区文件。"),
                )
            })
            .when(!entries.is_empty(), |body| {
                body.child(
                    v_flex()
                        .gap_3()
                        .children(entries.iter().map(|&index| self.entry(index, cx))),
                )
            });
        if self.has_matching_files(query) {
            return body.child(self.file_list(query, cx));
        }
        body.when(entries.is_empty() && !self.workspace.load_failed, |body| {
            let label = kind.label();
            let message = if query.is_empty() {
                format!("还没有{label}，点击右上角「{}」开始。", kind.create_label())
            } else {
                format!("没有匹配的{label}")
            };
            body.child(empty_state(kind.icon(), message, cx))
        })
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

fn empty_state(icon: IconName, message: impl Into<SharedString>, cx: &App) -> Div {
    panel(cx)
        .items_center()
        .py_12()
        .gap_3()
        .text_color(cx.theme().muted_foreground)
        .child(Icon::new(icon).size_8())
        .child(message.into())
}

fn panel(cx: &App) -> Div {
    v_flex()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
        .bg(cx.theme().background)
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

fn main() {
    application().with_assets(assets::AllAssets).run(|cx| {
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
        open_window(options, cx, |window, cx| {
            window.set_window_title(WINDOW_TITLE);
            cx.new(|cx| MainApp::new(Workspace::local(), window, cx))
        })
        .detach_and_log_err(cx);
    });
}
