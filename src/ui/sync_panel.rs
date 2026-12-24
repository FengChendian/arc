use super::{MainApp, Route, panel};
use crate::sync::{Binding, Origin};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        input::{Input, InputEvent, InputState},
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};

impl MainApp {
    fn edit_interval(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let schedule = self.workspace.entries[index]
            .binding
            .as_ref()
            .unwrap()
            .schedule;
        let input = cx.new(|cx| {
            InputState::new(window, cx).default_value(schedule.interval_minutes.to_string())
        });
        cx.subscribe(&input, |app, input, event: &InputEvent, cx| {
            if let Some((index, current)) = &app.interval_editor
                && *current == input
            {
                match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => app.save_interval(*index, cx),
                    _ => {}
                }
            }
        })
        .detach();
        input.focus_handle(cx).focus(window, cx);
        input.update(cx, |state, cx| state.select_all(window, cx));
        self.interval_editor = Some((index, input));
        cx.notify();
    }

    fn save_interval(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some((_, input)) = self.interval_editor.as_ref().filter(|(i, _)| *i == index) else {
            return;
        };
        let binding = self.workspace.entries[index].binding.as_ref().unwrap();
        let drive = binding.is_drive();
        if let Ok(schedule) = binding.schedule.with_minutes(&input.read(cx).value())
            && self.workspace.set_schedule(index, schedule)
        {
            self.interval_editor = None;
            if !drive {
                self.sync_due(cx);
            }
        }
        cx.notify();
    }

    fn schedule_controls(&self, index: usize, binding: &Binding, cx: &Context<Self>) -> Div {
        let schedule = binding.schedule;
        let drive = binding.is_drive();
        let row = h_flex()
            .gap_2()
            .child(
                Switch::new(("auto-sync", index))
                    .small()
                    .label(if drive {
                        "定期检查云端更新"
                    } else {
                        "自动同步"
                    })
                    .checked(schedule.enabled)
                    .on_change(cx.listener(move |app, enabled: &bool, _, cx| {
                        let mut schedule = schedule;
                        schedule.enabled = *enabled;
                        if app.workspace.set_schedule(index, schedule) {
                            if !drive {
                                app.sync_due(cx);
                            } else if !*enabled
                                && app
                                    .interval_editor
                                    .as_ref()
                                    .is_some_and(|(i, _)| *i == index)
                            {
                                app.interval_editor = None;
                            }
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1());
        let mut controls = v_flex().gap_1();
        let show_interval = !drive || schedule.enabled;
        let row = row.when(show_interval, |row| {
            row.child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("检查间隔"),
            )
        });
        if !show_interval {
            controls = controls.child(row);
        } else if let Some((_, input)) = self.interval_editor.as_ref().filter(|(i, _)| *i == index)
        {
            let error = schedule.with_minutes(&input.read(cx).value()).err();
            controls = controls
                .child(
                    row.child(
                        Input::new(input)
                            .id(("sync-interval", index))
                            .aria_label("检查间隔（分钟）")
                            .small()
                            .w_20(),
                    )
                    .child("分钟")
                    .child(
                        Button::new(("cancel-interval", index))
                            .small()
                            .ghost()
                            .label("取消")
                            .on_click(cx.listener(|app, _, _, cx| {
                                app.interval_editor = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("save-interval", index))
                            .small()
                            .primary()
                            .label("保存")
                            .disabled(error.is_some())
                            .on_click(
                                cx.listener(move |app, _, _, cx| app.save_interval(index, cx)),
                            ),
                    ),
                )
                .when_some(error, |controls, message| {
                    controls.child(div().text_sm().text_color(cx.theme().danger).child(message))
                });
        } else {
            controls = controls.child(
                row.child(format!("{} 分钟", schedule.interval_minutes))
                    .child(
                        Button::new(("edit-interval", index))
                            .small()
                            .outline()
                            .label("修改")
                            .accessibility_label("修改检查间隔")
                            .on_click(cx.listener(move |app, _, window, cx| {
                                app.edit_interval(index, window, cx)
                            })),
                    ),
            );
        }
        controls.when_some(binding.settings_error, |controls, error| {
            controls.child(div().text_color(cx.theme().danger).child(error))
        })
    }

    pub(super) fn sync_panel(&self, index: usize, binding: &Binding, cx: &Context<Self>) -> Div {
        let title = self
            .workspace
            .profile(binding.storage_id)
            .map(|p| format!("{}  ·  {}/{}", p.name, p.bucket, binding.prefix))
            .unwrap_or_else(|| "关联的云端存储不可用".into());
        let path = binding.local.display().to_string();
        #[cfg(windows)]
        let path = path
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .unwrap_or_else(|| path.trim_start_matches(r"\\?\").to_owned());
        let running = binding.progress.is_some();
        let label = match (running, binding.initial) {
            (true, _) if binding.is_drive() => "正在检查…",
            (false, _) if binding.is_drive() && binding.error.is_none() => "立即检查",
            (true, Some(Origin::Cloud)) => "正在拉取…",
            (true, Some(Origin::Local)) => "正在上传…",
            (true, None) => "正在同步…",
            (false, _) if binding.error.is_some() => "重试",
            (false, Some(_)) => "继续同步",
            _ => "立即同步",
        };
        let entry = &self.workspace.entries[index];
        let tasks = self.route == Route::Tasks;
        let hint = "新增和修改会双向同步。对于已同步的文件，本地删除会同时删除云端副本，云端删除会将本地副本移入回收站。若另一端已修改，同步将停止。";
        panel(cx)
            .p_4()
            .gap_2()
            .when(tasks, |panel| {
                panel.child(
                    h_flex()
                        .gap_2()
                        .child(Icon::new(entry.kind.icon()).size_4())
                        .child(
                            base::Button::new(("open-task", index))
                                .flex_1()
                                .min_w_0()
                                .justify_start()
                                .cursor_pointer()
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(format!("{} · {}", entry.kind.label(), entry.name)),
                                )
                                .on_click(cx.listener(move |app, _, window, cx| {
                                    app.navigate(Route::EntryDetail(index), window, cx)
                                })),
                        )
                        .child(binding.status().badge(cx)),
                )
            })
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Icon::new(IconName::Cloud)
                            .size_5()
                            .text_color(cx.theme().blue),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(path),
                            ),
                    )
                    .child(
                        Button::new(("sync-now", index))
                            .primary()
                            .label(label)
                            .loading(running)
                            .disabled(running)
                            .on_click(cx.listener(move |app, _, _, cx| app.sync_entry(index, cx))),
                    ),
            )
            .when_some(binding.progress.as_ref(), |panel, progress| {
                let message = if binding.is_drive() && progress.total == 0 {
                    "正在检查同步盘…".into()
                } else if progress.total == 0 {
                    "正在扫描本地和云端目录…".into()
                } else {
                    format!(
                        "已处理 {} / {}  ·  {}",
                        progress.processed, progress.total, progress.path
                    )
                };
                panel.child(div().truncate().text_color(cx.theme().blue).child(message))
            })
            .when(binding.is_drive(), |panel| panel.child(
                div().text_xs().text_color(cx.theme().muted_foreground)
                    .child("同步盘 · 保存后自动上传，删除会双向同步。关闭定期检查后，启动时仍会检查云端，也可点击「立即检查」。")
            ))
            .child(self.schedule_controls(index, binding, cx))
            .when(!tasks && !binding.is_drive(), |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(hint),
                )
            })
            .when_some(binding.error.clone(), |panel, error| {
                let error = if binding.will_retry() {
                    format!("{error}（稍后自动重试）")
                } else if binding.schedule.enabled {
                    format!("{error}（自动同步已暂停，请处理后重试）")
                } else {
                    error
                };
                panel.child(div().text_color(cx.theme().danger).child(error))
            })
    }
}
