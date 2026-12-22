use crate::{MainApp, navigator::Page, panel, sync::Status, workspace::Kind};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        menu::{DropdownMenu, PopupMenuItem},
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};

pub struct SyncFile {
    pub owner: (Kind, usize),
    pub path: SharedString,
    pub icon: IconName,
    pub size: SharedString,
    pub status: Status,
    pub updated: SharedString,
}

impl SyncFile {
    pub fn belongs_to(&self, kind: Kind, index: usize) -> bool {
        self.owner == (kind, index)
    }

    pub fn visible(&self, page: Page, query: &str) -> bool {
        let included = match page {
            Page::Projects => self.owner.0 == Kind::Project,
            Page::Libraries => self.owner.0 == Kind::Library,
            Page::Entry(kind, index) => self.belongs_to(kind, index),
            Page::Tasks => self.status != Status::Done,
            Page::History => self.status == Status::Done,
            Page::Settings => false,
        };
        included && self.path.to_lowercase().contains(query)
    }

    fn row(&self, first: bool, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let time = match self.status {
            Status::Syncing => "正在同步".into(),
            Status::Paused => "已暂停".into(),
            Status::Done => self.updated.clone(),
        };
        h_flex()
            .px_4()
            .gap_2()
            .id((self.path.clone(), self.owner.1))
            .test_support()
            .role(Role::Row)
            .aria_label(self.path.clone())
            .h(px(47.))
            .when(!first, |row| row.border_t_1())
            .border_color(theme.border)
            .hover(|row| row.bg(theme.muted.opacity(0.45)))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        Icon::new(self.icon)
                            .size_4()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().truncate().child(self.path.clone())),
            )
            .child(h_flex().w_24().child(self.status.badge(cx)))
            .child(
                div()
                    .w_20()
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(self.size.clone()),
            )
            .child(
                div()
                    .w(px(112.))
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(time),
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFilter {
    All,
    Pending,
    Done,
}

impl FileFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部文件",
            Self::Pending => "未完成",
            Self::Done => "已完成",
        }
    }

    fn includes(self, status: Status) -> bool {
        match self {
            Self::All => true,
            Self::Pending => status != Status::Done,
            Self::Done => status == Status::Done,
        }
    }
}

impl MainApp {
    pub fn has_matching_files(&self, query: &str) -> bool {
        self.workspace
            .files
            .iter()
            .any(|file| file.visible(self.page, query))
    }

    fn filter_button(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = self.filter;
        let app = cx.weak_entity();
        Button::new("filter")
            .ghost()
            .small()
            .icon(Icon::new(IconName::ListFilter))
            .accessibility_label("按同步状态筛选")
            .tooltip("按同步状态筛选")
            .when(current != FileFilter::All, |btn| btn.label(current.label()))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for filter in [FileFilter::All, FileFilter::Pending, FileFilter::Done] {
                    let app = app.clone();
                    menu = menu.item(
                        PopupMenuItem::new(filter.label())
                            .checked(current == filter)
                            .on_click(move |_, _, cx| {
                                let _ = app.update(cx, |app, cx| {
                                    app.filter = filter;
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            })
    }

    pub fn file_list(&self, query: &str, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let files: Vec<_> = self
            .workspace
            .files
            .iter()
            .filter(|file| file.visible(self.page, query) && self.filter.includes(file.status))
            .collect();
        let title = match self.page {
            Page::Libraries => "最近更新",
            Page::Entry(Kind::Library, _) => "库文件",
            Page::Tasks => "当前同步文件",
            Page::History => "已同步文件",
            _ => "最近同步文件",
        };
        let header = h_flex()
            .gap_3()
            .h_8()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title)
                    .flex_1(),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} 个文件", files.len())),
            )
            .when(self.page.section() == Page::Projects, |row| {
                row.child(self.filter_button(cx))
            });

        v_flex().gap_3().child(header).child(
            panel(cx)
                .id("file-table")
                .test_support()
                .role(Role::Table)
                .aria_label(title)
                .overflow_hidden()
                .when(files.is_empty(), |table| {
                    let message = match self.page {
                        Page::Tasks if query.is_empty() => "当前没有待同步文件",
                        Page::Projects if self.filter == FileFilter::All => "没有匹配的项目或文件",
                        Page::Libraries => "没有匹配的库或文件",
                        _ => "没有匹配的文件",
                    };
                    table.child(
                        div()
                            .py_8()
                            .text_center()
                            .text_color(theme.muted_foreground)
                            .child(message),
                    )
                })
                .children(
                    files
                        .into_iter()
                        .enumerate()
                        .map(|(i, file)| file.row(i == 0, cx)),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{FileFilter, IconName, Kind, Page, Status, SyncFile};

    #[test]
    fn paused_files_remain_pending() {
        for status in [Status::Syncing, Status::Paused, Status::Done] {
            assert!(FileFilter::All.includes(status));
            assert_eq!(FileFilter::Pending.includes(status), status != Status::Done);
            assert_eq!(FileFilter::Done.includes(status), status == Status::Done);
        }
    }

    #[test]
    fn search_respects_page_and_sync_status() {
        let mut file = SyncFile {
            owner: (Kind::Project, 2),
            path: "notes/Plan.md".into(),
            icon: IconName::FileText,
            size: "1 KB".into(),
            status: Status::Paused,
            updated: "".into(),
        };
        assert!(file.visible(Page::Projects, "plan"));
        assert!(file.visible(Page::Entry(Kind::Project, 2), ".md"));
        assert!(!file.visible(Page::Entry(Kind::Project, 5), ""));
        assert!(!file.visible(Page::Libraries, ""));
        assert!(file.visible(Page::Tasks, "notes"));
        assert!(!file.visible(Page::History, ""));
        assert!(file.visible(Page::Projects, ""));
        assert!(!file.belongs_to(Kind::Library, 2));
        file.owner = (Kind::Library, 1);
        assert!(file.visible(Page::Libraries, ""));
        assert!(!file.visible(Page::Projects, ""));
        assert!(!file.belongs_to(Kind::Project, 1));
        file.status = Status::Done;
        assert!(file.visible(Page::Entry(Kind::Library, 1), ""));
        assert!(!file.visible(Page::Entry(Kind::Library, 3), ""));
        assert!(!file.visible(Page::Tasks, ""));
        assert!(file.visible(Page::History, "plan"));
    }
}
