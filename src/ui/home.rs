use super::{MainApp, Route, empty_state};
use crate::{sync::Status, workspace::Kind};
use gpui_kit::{
    assets::IconName,
    component::{ActiveTheme, Icon, h_flex, v_flex},
    prelude::FluentBuilder,
    *,
};

impl MainApp {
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

    pub fn home(&self, body: Div, kind: Kind, query: &str, cx: &Context<Self>) -> Div {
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
}
