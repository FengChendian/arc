use super::{MainApp, Route, panel};
use crate::sync::{Binding, ConflictInfo, Origin};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        h_flex,
        input::{Input, InputEvent, InputState},
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};

impl ConflictInfo<'_> {
    fn action_label(&self, source: Origin) -> Option<&'static str> {
        match source {
            Origin::Local if self.allow_local => Some(if self.cloud_exists {
                "用本地覆盖云端"
            } else {
                "恢复云端副本"
            }),
            Origin::Cloud if self.allow_cloud => Some(if self.local_exists {
                "用云端覆盖本地"
            } else {
                "恢复本地副本"
            }),
            _ => None,
        }
    }
}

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
            (true, _) if binding.detaching() => "正在解绑…",
            (true, _) if binding.stopping() => "正在停止…",
            (false, _) if binding.paused => "继续同步",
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
            .child(self.sync_actions(index,binding,cx))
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
                .when_some(binding.transfer_stats(),|panel,(done,total,bps,seconds)|{
                    panel.child(div().text_xs().child(format!("当前文件 {:.2} / {:.2} MiB  ·  {:.2} MiB/s  ·  预计剩余 {seconds} 秒",done as f64/1048576.,total as f64/1048576.,bps as f64/1048576.)))
                })
            })
            .when(binding.paused && !running,|panel|panel.child("自动任务已暂停，点击「继续同步」恢复。"))
            .when(binding.is_drive() && !binding.paused, |panel| panel.child(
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
                let error = if binding.paused {error} else if binding.will_retry() {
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

impl MainApp {
    fn sync_actions(&self, index: usize, binding: &Binding, cx: &Context<Self>) -> Div {
        if binding.progress.is_some() {
            let mut row = h_flex().gap_2();
            if !binding.detaching() {
                for (cancel, id, label) in [
                    (false, "pause-job", "暂停"),
                    (true, "cancel-job", "取消本次"),
                ] {
                    row = row.child(
                        Button::new((id, index))
                            .small()
                            .outline()
                            .label(label)
                            .disabled(binding.stopping())
                            .on_click(cx.listener(move |app, _, _, cx| {
                                if let Some(b) = &app.workspace.entries[index].binding {
                                    b.stop(cancel)
                                }
                                cx.notify();
                            })),
                    );
                }
                row = row.child(
                    div()
                        .text_xs()
                        .child("暂停保留断点，取消会放弃当前分片任务。已完成的操作会保留。"),
                );
            }
            return row;
        }
        let mut actions = v_flex().gap_2();
        if let Some(conflict) = binding.conflict() {
            let key = conflict.key;
            let mut row = h_flex().gap_2();
            for (side, id) in [(Origin::Local, "keep-local"), (Origin::Cloud, "keep-cloud")] {
                if let Some(label) = conflict.action_label(side) {
                    row = row.child(
                        Button::new((id, index))
                            .small()
                            .outline()
                            .label(label)
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.review_sync(index, Some(side), cx)
                            })),
                    );
                }
            }
            actions = actions
                .child(div().child(format!("冲突文件 · {key}")))
                .child(row)
        }
        if let Some(deletes) = binding.deletion_list() {
            let count = deletes.len();
            let list = v_flex()
                .id(("delete-list", index))
                .max_h(px(160.))
                .overflow_y_scroll()
                .children(deletes.iter().map(|(key, side, _)| {
                    let location = if *side == Origin::Cloud {
                        "云端"
                    } else {
                        "本地"
                    };
                    div()
                        .flex_shrink_0()
                        .child(format!("删除{location} · {key}"))
                }));
            actions = actions.child(list).child(
                h_flex().child(
                    Button::new(("approve-deletes", index))
                        .small()
                        .outline()
                        .label(format!("确认删除以上 {count} 项"))
                        .on_click(
                            cx.listener(move |app, _, _, cx| app.review_sync(index, None, cx)),
                        ),
                ),
            );
        }
        actions.child(
            h_flex()
                .gap_2()
                .child(
                    Button::new(("exclusions", index))
                        .small()
                        .ghost()
                        .label("排除规则")
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.edit_excludes(index, window, cx)
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .child(binding.excludes.clone()),
                )
                .child(
                    Button::new(("detach", index))
                        .small()
                        .ghost()
                        .label("解除绑定")
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.confirm_detach(index, window, cx)
                        })),
                ),
        )
    }

    fn review_sync(&mut self, index: usize, side: Option<Origin>, cx: &mut Context<Self>) {
        if self.workspace.entries[index]
            .binding
            .as_mut()
            .is_some_and(|b| b.approve(side))
        {
            self.sync_entry(index, cx)
        }
    }

    fn edit_excludes(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &self.workspace.entries[index].binding else {
            return;
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(b.excludes.clone())
                .placeholder("*.tmp; target; logs/**")
        });
        let owner = cx.weak_entity();
        let message = std::rc::Rc::new(std::cell::Cell::new(None::<&'static str>));
        window.open_alert_dialog(cx,move |dialog,_,_|{
            let owner=owner.clone();
            let field=input.clone();
            let error=message.clone();
            dialog.centered().confirm().title("排除规则")
                .child("用分号分隔。文件名或目录名匹配所有层级，路径从项目根目录开始。排除项保留两端现有内容，下次同步生效。")
                .child(Input::new(&input).aria_label("排除规则"))
                .when_some(message.get(),|dialog,text|dialog.child(text))
                .on_ok(move |_,window,cx|{
                    let text=field.read(cx).value().trim().to_owned();
                    let result=owner.update(cx,|app,cx|{
                        let saved=app.workspace.set_excludes(index,text);
                        cx.notify();saved
                    });
                    if let Ok(Err(e))=result{
                        error.set(Some(e.message()));window.refresh();false
                    }else{true}
                })
        });
    }
    fn confirm_detach(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        let title = format!("解除「{}」的同步绑定？", self.workspace.entries[index].name);
        window.open_alert_dialog(cx,move |dialog,_,_|{
            let owner=owner.clone();
            dialog.centered().confirm().title(title.clone())
                .child("保留项目和两端文件，停止后续同步。同步盘会先下载所有占位文件再注销，请确保有足够的本地空间。")
                .on_ok(move |_,_,cx|{
                    _=owner.update(cx,|app,cx|{
                        let job=app.workspace.begin_detach(index);
                        app.run_job(index,job,cx);
                    });
                    true
                })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{ConflictInfo, Origin};

    #[test]
    fn conflict_labels_distinguish_overwrite_from_restore() {
        for (source, other, overwrite, restore) in [
            (
                Origin::Cloud,
                Origin::Local,
                "用云端覆盖本地",
                "恢复本地副本",
            ),
            (
                Origin::Local,
                Origin::Cloud,
                "用本地覆盖云端",
                "恢复云端副本",
            ),
        ] {
            let mut conflict = ConflictInfo {
                key: "a",
                local_exists: true,
                cloud_exists: true,
                allow_local: source == Origin::Local,
                allow_cloud: source == Origin::Cloud,
            };
            assert_eq!(conflict.action_label(other), None);
            assert_eq!(conflict.action_label(source), Some(overwrite));
            conflict.local_exists = source == Origin::Local;
            conflict.cloud_exists = source == Origin::Cloud;
            assert_eq!(conflict.action_label(source), Some(restore));
        }
    }
}
