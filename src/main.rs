mod create;
#[cfg(feature = "demo")]
mod demo;
mod files;
mod navigator;
mod sync;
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
use navigator::Page;
use sync::Status;
use workspace::{Kind, Workspace};

const WINDOW_TITLE: &str = if cfg!(feature = "demo") {
    "Arc · 演示模式"
} else {
    "Arc"
};

struct MainApp {
    workspace: Workspace,
    home_scroll: ScrollHandle,
    page: Page,
    collapsed: bool,
    search: Entity<InputState>,
    filter: FileFilter,
}

impl MainApp {
    fn new(workspace: Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(feature = "demo")]
        demo::subscribe(cx);
        let page = Page::Projects;
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(page.search_hint(&workspace).unwrap_or_default())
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
            page,
            collapsed: false,
            search,
            filter: FileFilter::All,
        }
    }

    fn title(&self, page: Page) -> SharedString {
        match page {
            Page::Entry(_, index) => self.workspace.entries[index].name.clone().into(),
            _ => page.label().into(),
        }
    }

    fn toolbar(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let parent = self.page.section();
        let breadcrumb = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .text_lg()
            .when(parent != self.page, |row| {
                row.child(
                    base::Button::new("back")
                        .accessibility_label(format!("返回{}", parent.label()))
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|btn| btn.text_color(theme.foreground))
                        .child(parent.label())
                        .on_click(parent.open(cx)),
                )
                .child(div().text_color(theme.muted_foreground).child("/"))
            })
            .child(
                div()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title(self.page)),
            );

        let search_width = if !self.collapsed && window.viewport_size().width < px(1020.) {
            194.
        } else {
            280.
        };
        let task = match self.page {
            Page::Entry(Kind::Project, index) => self.workspace.task_for(index),
            Page::Tasks => self.workspace.task.as_ref(),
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
            .when_some(self.page.search_hint(&self.workspace), |row, hint| {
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
            .when_some(self.page.home_kind(), |row, kind| {
                row.child(self.create_button(kind, cx))
            })
            .when_some(task, |row, task| row.child(task.actions(cx)))
    }

    fn entry(&self, index: usize, cx: &Context<Self>) -> impl IntoElement {
        let entry = &self.workspace.entries[index];
        let title = &entry.name;
        let destination = Page::Entry(entry.kind, index);
        let theme = cx.theme();
        let icon = match entry.kind {
            Kind::Project => IconName::Folder,
            Kind::Library => IconName::Database,
        };
        let files = self
            .workspace
            .files
            .iter()
            .filter(|file| file.belongs_to(entry.kind, index));
        let count = files.clone().count();
        let task = match entry.kind {
            Kind::Project => self.workspace.task_for(index),
            Kind::Library => None,
        };
        let description = if let Some(task) = task {
            task.description()
        } else {
            let mut text = format!("{count} 个文件");
            if !entry.description.is_empty() {
                text.push_str(&format!("  ·  {}", entry.description));
            }
            if entry.kind == Kind::Library
                && let Some(project) = self.workspace.linked_project(index)
            {
                text.push_str(&format!(
                    "  ·  关联项目  {}",
                    self.workspace.entries[project].name
                ));
            }
            text
        };
        let completed = count > 0
            && task.is_none()
            && files.into_iter().all(|file| file.status == Status::Done);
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
                    .child(Icon::new(icon).size_6()),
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
            .when(completed, |button| button.child(Status::Done.badge(cx)))
            .child(
                Icon::new(IconName::ChevronRight)
                    .size_4()
                    .text_color(theme.muted_foreground),
            )
            .on_click(destination.open(cx))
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
            let icon = match kind {
                Kind::Project => IconName::Folder,
                Kind::Library => IconName::Database,
            };
            let label = kind.home().label();
            let message = if query.is_empty() {
                format!("还没有{label}，点击右上角「{}」开始。", kind.create_label())
            } else {
                format!("没有匹配的{label}")
            };
            body.child(empty_state(icon, message, cx))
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
        match self.page {
            Page::Projects => self.home(body, Kind::Project, &query, cx),
            Page::Libraries => self.home(body, Kind::Library, &query, cx),
            Page::Entry(kind, index) => {
                let entry = &self.workspace.entries[index];
                let body = body.when(!entry.description.is_empty(), |body| {
                    body.child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(entry.description.clone()),
                    )
                });
                let body = match kind {
                    Kind::Project => {
                        body.when_some(self.workspace.task_for(index), |body, task| {
                            body.child(task.summary(cx))
                                .child(task.progress(&entry.name, cx))
                        })
                    }
                    Kind::Library => body,
                };
                let body = if self.has_matching_files("") {
                    body.child(self.file_list(&query, cx))
                } else {
                    let icon = if kind == Kind::Project {
                        IconName::Folder
                    } else {
                        IconName::Database
                    };
                    body.child(empty_state(
                        icon,
                        format!("这个{}还没有文件", kind.home().label()),
                        cx,
                    ))
                };
                if kind == Kind::Library
                    && let Some(project) = self.workspace.linked_project(index)
                {
                    return body.child(
                        v_flex()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("关联项目"),
                            )
                            .child(self.entry(project, cx)),
                    );
                }
                body
            }
            Page::Tasks => {
                let body = body.when_some(self.workspace.task.as_ref(), |body, task| {
                    body.child(task.progress(&self.workspace.entries[task.project].name, cx))
                });
                if self.workspace.task.is_some() || self.has_matching_files("") {
                    body.child(self.file_list(&query, cx))
                } else {
                    body.child(empty_state(IconName::RefreshCw, "暂无同步任务", cx))
                }
            }
            Page::History if self.has_matching_files("") => body.child(self.file_list(&query, cx)),
            Page::History => body.child(empty_state(IconName::Clock, "暂无同步记录", cx)),
            Page::Settings => body.child(self.settings(cx)),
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
                            .id(format!("page-{:?}", self.page))
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .when(self.page.home_kind().is_some(), |view| {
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
