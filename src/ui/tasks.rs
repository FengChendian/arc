use super::{MainApp, panel};
use crate::sync::{Status, SyncCommand, SyncTask};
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

impl EventEmitter<SyncCommand> for MainApp {}

impl Status {
    pub(super) fn badge(self, cx: &App) -> impl IntoElement {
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
    fn total_size(&self) -> String {
        format!("{:.1} GB", self.total_bytes as f64 / 1e9)
    }

    pub(super) fn description(&self) -> String {
        format!("{} 个文件  ·  {}", self.total, self.total_size())
    }

    pub(super) fn preview(&self, cx: &App) -> impl IntoElement {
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

    pub(super) fn summary(&self, cx: &App) -> impl IntoElement {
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
            format!("{:.1} MB/s", self.bytes_per_second as f64 / 1e6)
        } else {
            "0 MB/s".to_owned()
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
                format!("总计 {}", self.total_size()),
            ))
            .child(metric(
                "同步速率",
                speed,
                format!("峰值 {:.1} MB/s", self.peak_bytes_per_second as f64 / 1e6),
            ))
            .child(metric(
                "文件冲突",
                self.conflicts.to_string(),
                conflict_hint.into(),
            ))
    }

    pub(super) fn progress(&self, project_name: &str, cx: &App) -> impl IntoElement {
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

    pub(super) fn actions(&self, cx: &Context<MainApp>) -> impl IntoElement {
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
                    .tooltip("演示同步进度，不会修改文件")
                    .disabled(!self.can_start)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SyncCommand::Start))),
            )
    }
}

#[cfg(feature = "demo")]
pub fn subscribe(cx: &mut Context<MainApp>) {
    use crate::demo::{STEP_MS, update};
    use std::time::Duration;
    let mut timer: Option<Task<()>> = None;
    cx.subscribe_self(move |app, command: &SyncCommand, cx| {
        // Dropping the old task stops its timer on pause or restart.
        drop(timer.take());
        if update(&mut app.workspace, Some(command)) {
            timer = Some(cx.spawn(async move |app, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(STEP_MS as u64))
                        .await;
                    let running = app.update(cx, |app, cx| {
                        let running = update(&mut app.workspace, None);
                        cx.notify();
                        running
                    });
                    if !matches!(running, Ok(true)) {
                        break;
                    }
                }
            }));
        }
        cx.notify();
    })
    .detach();
}
