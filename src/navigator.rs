use crate::{MainApp, workspace::Kind};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Collapsible, Icon, h_flex,
        sidebar::{
            Sidebar, SidebarGroup, SidebarItem, SidebarMenu, SidebarMenuItem, SidebarToggleButton,
        },
    },
    prelude::FluentBuilder,
    *,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Projects,
    Libraries,
    Entry(Kind, usize),
    Tasks,
    History,
    Settings,
}

impl Page {
    pub fn label(self) -> &'static str {
        match self {
            Self::Projects => "项目",
            Self::Libraries => "库",
            Self::Entry(kind, _) => kind.home().label(),
            Self::Tasks => "同步任务",
            Self::History => "历史记录",
            Self::Settings => "设置",
        }
    }

    pub fn section(self) -> Self {
        match self {
            Self::Entry(kind, _) => kind.home(),
            _ => self,
        }
    }

    pub fn home_kind(self) -> Option<Kind> {
        match self {
            Self::Projects => Some(Kind::Project),
            Self::Libraries => Some(Kind::Library),
            _ => None,
        }
    }

    pub fn search_hint(self, workspace: &crate::workspace::Workspace) -> Option<&'static str> {
        match self {
            Self::Projects if workspace.files.iter().any(|f| f.visible(self, "")) => {
                Some("搜索项目或文件…")
            }
            Self::Libraries if workspace.files.iter().any(|f| f.visible(self, "")) => {
                Some("搜索库或文件…")
            }
            Self::Projects => Some("搜索项目…"),
            Self::Libraries => Some("搜索库…"),
            Self::Settings => None,
            _ => workspace
                .files
                .iter()
                .any(|f| f.visible(self, ""))
                .then_some("搜索文件…"),
        }
    }

    pub fn open(
        self,
        cx: &Context<MainApp>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        cx.listener(move |app, _, window, cx| {
            if app.page != self {
                app.page = self;
                app.home_scroll.set_offset(Point::default());
                app.filter = crate::files::FileFilter::All;
                app.search.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                    if let Some(hint) = self.search_hint(&app.workspace) {
                        state.set_placeholder(hint, window, cx);
                    }
                });
                cx.notify();
            }
        })
    }
}

fn count_badge(count: usize, cx: &App) -> Div {
    div()
        .bg(cx.theme().foreground.opacity(0.06))
        .text_color(cx.theme().muted_foreground)
        .rounded(cx.theme().radius)
        .text_xs()
        .px_1p5()
        .child(count.to_string())
}

impl MainApp {
    pub fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let item = |page: Page, icon: IconName| {
            SidebarMenuItem::new(page.label())
                .icon(Icon::new(icon).size_4())
                .min_h(px(34.))
                .active(self.page.section() == page)
                .on_click(page.open(cx))
        };

        // Extend the rules through the sidebar's built-in padding.
        let inset = if self.collapsed { px(8.) } else { px(12.) };
        let header = h_flex()
            .flex_1()
            .mx(-inset)
            .px(inset)
            .h(px(64.) - inset)
            .pb(inset)
            .border_b_1()
            .border_color(cx.theme().sidebar_border)
            .gap_2()
            .when(!self.collapsed, |row| {
                row.pl_5()
                    .child(
                        Icon::new(IconName::RefreshCw)
                            .size_6()
                            .text_color(cx.theme().blue),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Arc"),
                    )
            })
            .when(self.collapsed, |row| row.justify_center())
            .child(
                SidebarToggleButton::new()
                    .collapsed(self.collapsed)
                    .accessibility_label(if self.collapsed {
                        "展开侧栏"
                    } else {
                        "折叠侧栏"
                    })
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.collapsed = !app.collapsed;
                        cx.notify();
                    })),
            );

        let projects = self.workspace.count(Kind::Project);
        let libraries = self.workspace.count(Kind::Library);
        // Reserve the same trailing column even when the counts have different lengths.
        let digits = projects.max(libraries).to_string().len();
        let suffix_column = move || {
            h_flex()
                .w(rems(0.75 + 0.5 * digits as f32))
                .justify_center()
        };
        let tasks = item(Page::Tasks, IconName::RefreshCw);
        let tasks = tasks.when(
            self.workspace
                .task
                .as_ref()
                .is_some_and(|task| task.running()),
            |item| {
                item.suffix(move |_, cx| {
                    suffix_column().child(div().size_2().rounded_full().bg(cx.theme().blue))
                })
            },
        );
        let menu = SidebarMenu::new()
            .gap_1()
            .child(
                item(Page::Projects, IconName::Folder)
                    .suffix(move |_, cx| suffix_column().child(count_badge(projects, cx))),
            )
            .child(
                item(Page::Libraries, IconName::Database)
                    .suffix(move |_, cx| suffix_column().child(count_badge(libraries, cx))),
            )
            .child(tasks)
            .child(item(Page::History, IconName::Clock));

        let settings = SidebarMenu::new()
            .child(item(Page::Settings, IconName::Settings))
            .collapsed(self.collapsed);
        let footer = div()
            .flex_1()
            .min_w_0()
            .mx(-inset)
            .px(inset)
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().sidebar_border)
            .child(settings.render("settings", window, cx));

        Sidebar::new("navigator")
            .w(px(240.))
            .collapsed(self.collapsed)
            .header(header)
            .child(SidebarGroup::new("工作区").child(menu))
            .footer(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Page};

    #[test]
    fn details_keep_their_parent_navigation() {
        assert_eq!(Page::Entry(Kind::Project, 0).section(), Page::Projects);
        assert_eq!(Page::Entry(Kind::Library, 1).section(), Page::Libraries);
        assert_eq!(Page::Tasks.section(), Page::Tasks);
    }
}
