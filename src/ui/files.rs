use super::{MainApp, Route, panel};
use crate::{
    sync::{Status, SyncFile},
    workspace::Kind,
};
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

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

impl SyncFile {
    fn details(&self, _demo: bool) -> (IconName, String, &'static str) {
        #[cfg(feature = "demo")]
        if _demo {
            use crate::demo::{FIGURE, MAIN_FILE, REFERENCES};
            let (icon, updated) = match self.path.as_str() {
                MAIN_FILE => (IconName::FileCode, "刚刚"),
                FIGURE => (IconName::FileImage, "2 分钟前"),
                REFERENCES => (IconName::BookOpen, "5 分钟前"),
                _ => (IconName::FileText, "刚刚"),
            };
            let size = if self.size.is_multiple_of(1024) {
                file_size(self.size)
            } else {
                format!("{:.1} KB", self.size as f64 / 1024.)
            };
            return (icon, size, updated);
        }
        (IconName::FileText, file_size(self.size), "已同步")
    }

    fn matches_query(&self, query: &str) -> bool {
        query.is_empty() || self.path.to_lowercase().contains(query)
    }

    fn row(&self, entry_index: usize, demo: bool, first: bool, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let path = SharedString::from(self.path.clone());
        let (icon, size, updated) = self.details(demo);
        let time = match self.status {
            Status::Pending => "等待开始",
            Status::Syncing => "正在同步",
            Status::Paused => "已暂停",
            Status::Failed => "同步失败",
            Status::Done => updated,
        };
        h_flex()
            .px_4()
            .gap_2()
            .id((path.clone(), entry_index))
            .test_support()
            .role(Role::Row)
            .aria_label(path.clone())
            .h(px(47.))
            .when(!first, |row| row.border_t_1())
            .border_color(theme.border)
            .hover(|row| row.bg(theme.muted.opacity(0.45)))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Icon::new(icon).size_4().text_color(theme.muted_foreground))
                    .child(div().truncate().child(path)),
            )
            .child(h_flex().w_24().child(self.status.badge(cx)))
            .child(
                div()
                    .w_20()
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(size),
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
            .files_for(self.route)
            .any(|(_, file)| file.matches_query(query))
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
            .files_for(self.route)
            .filter(|(_, file)| file.matches_query(query) && self.filter.includes(file.status))
            .collect();
        let top_level = self.workspace.top_level_route(self.route);
        let title = match self.route {
            Route::Home(Kind::Library) => "最近更新",
            Route::EntryDetail(_) if top_level == Route::Home(Kind::Library) => "库文件",
            Route::Tasks => "当前同步文件",
            Route::History => "已同步文件",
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
            .when(top_level == Route::Home(Kind::Project), |row| {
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
                    let message = match self.route {
                        Route::Tasks if query.is_empty() => "当前没有待同步文件",
                        Route::Home(Kind::Project) if self.filter == FileFilter::All => {
                            "没有匹配的项目或文件"
                        }
                        Route::Home(Kind::Library) => "没有匹配的库或文件",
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
                .children(files.into_iter().enumerate().map(|(i, (index, file))| {
                    file.row(index, self.workspace.is_demo_entry(index), i == 0, cx)
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{FileFilter, Status, SyncFile, file_size};

    #[test]
    fn file_sizes_round_up_to_whole_kilobytes() {
        assert_eq!(file_size(0), "0 B");
        assert_eq!(file_size(1023), "1023 B");
        assert_eq!(file_size(1024), "1 KB");
        assert_eq!(file_size(1025), "2 KB");
    }

    #[test]
    fn paused_files_remain_pending() {
        for status in [
            Status::Pending,
            Status::Syncing,
            Status::Paused,
            Status::Done,
        ] {
            assert!(FileFilter::All.includes(status));
            assert_eq!(FileFilter::Pending.includes(status), status != Status::Done);
            assert_eq!(FileFilter::Done.includes(status), status == Status::Done);
        }
    }

    #[test]
    fn matches_lowercase_query_against_path() {
        let file = SyncFile {
            path: "notes/Plan.md".into(),
            size: 1024,
            status: Status::Paused,
        };
        assert!(file.matches_query("plan"));
        assert!(file.matches_query(""));
        assert!(!file.matches_query("other"));
    }
}
