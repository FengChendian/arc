use crate::{MainApp, panel};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Colorize, Disableable, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        progress::Progress,
        spinner::Spinner,
    },
    prelude::FluentBuilder,
    *,
};

pub enum SyncCommand {
    Pause,
    Start,
}

impl EventEmitter<SyncCommand> for MainApp {}

pub struct SyncTask {
    pub project: usize,
    pub synced: usize,
    pub total: usize,
    pub paused: bool,
    pub can_start: bool,
    pub total_size: SharedString,
    pub speed: SharedString,
    pub peak_speed: SharedString,
    pub conflicts: usize,
    pub remaining_seconds: Option<usize>,
    pub action_hint: SharedString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Syncing,
    Paused,
    Done,
}

impl Status {
    pub fn badge(self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let (label, color) = match self {
            Self::Syncing => ("同步中", theme.blue),
            Self::Paused => ("已暂停", theme.muted_foreground),
            Self::Done => ("已完成", theme.green),
        };
        let ink = if theme.is_dark() {
            color
        } else {
            color.darken(0.2)
        };
        h_flex()
            .gap_1p5()
            .rounded_full()
            .px_2()
            .py_0p5()
            .text_xs()
            .bg(color.opacity(0.1))
            .text_color(ink)
            .when(self == Self::Syncing, |row| {
                row.child(Spinner::new().xsmall().color(ink))
            })
            .when(self == Self::Paused, |row| {
                row.child(Icon::new(IconName::Pause).size_3())
            })
            .child(label)
    }
}

impl SyncTask {
    pub fn status(&self) -> Status {
        if self.synced >= self.total {
            Status::Done
        } else if self.paused {
            Status::Paused
        } else {
            Status::Syncing
        }
    }

    pub fn running(&self) -> bool {
        self.status() == Status::Syncing
    }

    fn percent(&self) -> usize {
        if self.total == 0 {
            return 0;
        }
        ((self.synced.min(self.total) as u128 * 100) / self.total as u128) as usize
    }

    pub fn description(&self) -> String {
        format!("{} 个文件  ·  {}", self.total, self.total_size)
    }

    pub fn preview(&self, cx: &App) -> impl IntoElement {
        h_flex()
            .gap_3()
            .child(
                div().w_24().child(
                    Progress::new("preview-progress")
                        .small()
                        .accessibility_label("项目同步进度")
                        .value(self.percent() as f32)
                        .color(cx.theme().primary),
                ),
            )
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{}%", self.percent())),
            )
            .child(self.status().badge(cx))
    }

    pub fn summary(&self, cx: &App) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let metric = |label, value: String, hint: String| {
            panel(cx)
                .id(label)
                .test_support()
                .flex_1()
                .min_w_0()
                .p_4()
                .gap_1()
                .child(div().text_color(muted).child(label))
                .child(div().text_2xl().font_weight(FontWeight::BOLD).child(value))
                .child(div().text_color(muted).child(hint))
        };
        let speed = if self.running() {
            self.speed.as_ref()
        } else {
            "0 MB/s"
        };
        let conflict_hint = if self.conflicts == 0 {
            "无冲突项"
        } else {
            "待处理"
        };

        h_flex()
            .gap_4()
            .child(metric(
                "已同步文件",
                format!("{} / {}", self.synced, self.total),
                format!("总计 {}", self.total_size),
            ))
            .child(metric(
                "同步速率",
                speed.into(),
                format!("峰值 {}", self.peak_speed),
            ))
            .child(metric(
                "文件冲突",
                self.conflicts.to_string(),
                conflict_hint.into(),
            ))
    }

    pub fn progress(&self, project_name: &str, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let percent = self.percent();
        let details = match (self.status(), self.remaining_seconds) {
            (Status::Done, _) => format!("全部 {} 个文件已同步", self.total),
            (Status::Syncing, Some(seconds)) => format!(
                "已同步 {} / {} 个文件  ·  预计剩余 {seconds} 秒",
                self.synced, self.total
            ),
            _ => format!("已同步 {} / {} 个文件", self.synced, self.total),
        };
        panel(cx)
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::FolderSync).size_5())
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(project_name.to_owned()),
                    )
                    .child(self.status().badge(cx)),
            )
            .child(
                Progress::new("sync-progress")
                    .accessibility_label("项目同步进度")
                    .value(percent as f32)
                    .color(theme.primary),
            )
            .child(
                h_flex()
                    .justify_between()
                    .text_color(theme.muted_foreground)
                    .child(details)
                    .child(format!("{percent}%")),
            )
    }

    pub fn actions(&self, cx: &Context<MainApp>) -> impl IntoElement {
        let done = self.status() == Status::Done;
        let (label, icon) = if self.paused {
            ("继续", IconName::Play)
        } else {
            ("暂停", IconName::Pause)
        };
        let paused = self.paused;
        h_flex()
            .gap_2()
            .when(!done, |row| {
                row.child(
                    Button::new("pause")
                        .outline()
                        .icon(Icon::new(icon))
                        .label(label)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(if paused {
                                SyncCommand::Start
                            } else {
                                SyncCommand::Pause
                            });
                        })),
                )
            })
            .child(
                Button::new("sync-now")
                    .primary()
                    .icon(Icon::new(IconName::RefreshCw))
                    .label(if done { "重新同步" } else { "立即同步" })
                    .tooltip(self.action_hint.clone())
                    .disabled(!self.can_start)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SyncCommand::Start))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Status, SyncTask};

    #[test]
    fn progress_handles_empty_paused_and_completed_tasks() {
        let mut task = SyncTask {
            project: 0,
            total: 0,
            synced: 0,
            paused: false,
            can_start: true,
            total_size: "".into(),
            speed: "".into(),
            peak_speed: "".into(),
            conflicts: 0,
            remaining_seconds: None,
            action_hint: "".into(),
        };
        assert_eq!(task.percent(), 0);
        task.total = 3;
        task.synced = 2;
        assert_eq!(task.percent(), 66);
        assert!(task.running());
        task.paused = true;
        assert_eq!(task.status(), Status::Paused);
        task.synced = 3;
        assert_eq!(task.status(), Status::Done);
        assert_eq!(task.percent(), 100);
    }
}
