use super::{MainApp, Route, panel};
use crate::sync::{Binding, Choice, Origin};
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
        if let Ok(schedule) = binding.schedule.with_minutes(&input.read(cx).value())
            && self.workspace.set_schedule(index, schedule)
        {
            self.interval_editor = None;
        }
        cx.notify();
    }

    fn schedule_controls(&self, index: usize, binding: &Binding, cx: &Context<Self>) -> Div {
        let schedule = binding.schedule;
        let row = h_flex()
            .gap_2()
            .child(
                Switch::new(("auto-sync", index))
                    .small()
                    .label("定期检查云端更新")
                    .checked(schedule.enabled)
                    .on_change(cx.listener(move |app, enabled: &bool, _, cx| {
                        let mut schedule = schedule;
                        schedule.enabled = *enabled;
                        if app.workspace.set_schedule(index, schedule)
                            && !*enabled
                            && app
                                .interval_editor
                                .as_ref()
                                .is_some_and(|(i, _)| *i == index)
                        {
                            app.interval_editor = None;
                        }
                        cx.notify();
                    })),
            )
            .child(div().flex_1());
        let mut controls = v_flex().gap_1();
        let show_interval = schedule.enabled;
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
        let label = match running {
            true if binding.detaching() => "正在解绑…",
            true if binding.stopping() => "正在停止…",
            true => "正在检查…",
            false if binding.detaching() => "等待解绑",
            false if binding.paused => "继续同步",
            false if binding.error.is_some() => "重试",
            false => "立即检查",
        };
        let entry = &self.workspace.entries[index];
        let tasks = self.route == Route::Tasks;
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
                            .disabled(running || binding.detaching())
                            .on_click(cx.listener(move |app, _, _, cx| app.sync_entry(index, cx))),
                    ),
            )
            .child(self.sync_actions(index,binding,cx))
            .when_some(binding.progress.as_ref(), |panel, progress| {
                let message = if binding.detaching() {
                    "正在解除绑定…".into()
                } else if progress.total == 0 {
                    "正在检查同步盘…".into()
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
            .when(binding.paused && !running && !binding.detaching(),|panel|panel.child("自动任务已暂停，点击「继续同步」恢复。"))
            .when(!binding.paused && !binding.detaching(), |panel| panel.child(
                div().text_xs().text_color(cx.theme().muted_foreground)
                    .child("同步盘 · 保存后自动上传，删除会双向同步。关闭定期检查后，启动时仍会检查云端，也可点击「立即检查」。")
            ))
            .child(self.schedule_controls(index, binding, cx))
            .when(binding.shell_unavailable(), |panel| panel.child(
                div().text_xs().text_color(cx.theme().muted_foreground)
                    .child("资源管理器同步状态图标不可用。可在此查看同步状态。")
            ))
            .when_some(binding.error.clone(), |panel, error| {
                let error = if binding.paused {error} else if binding.will_retry() {
                    format!("{error}（稍后自动重试）")
                } else if binding.schedule.enabled && binding.issues().is_empty() {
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
        for (number, (key, description, options)) in binding.issues().into_iter().enumerate() {
            let mut buttons = h_flex().flex_wrap().gap_2();
            for (choice, label) in options {
                let key = key.clone();
                let id = match choice {
                    Choice::Both => "both",
                    Choice::Local => "local",
                    Choice::Cloud => "cloud",
                    Choice::Recover => "recover",
                    Choice::Download => "cloud-copy",
                };
                buttons = buttons.child(
                    Button::new((id, number))
                        .small()
                        .outline()
                        .label(label)
                        .on_click(cx.listener(move |app, _, window, cx| {
                            app.confirm_resolution(index, key.clone(), choice, label, window, cx);
                        })),
                );
            }
            actions = actions.child(
                v_flex()
                    .gap_1()
                    .child(div().text_color(cx.theme().danger).child(key))
                    .child(div().text_xs().child(description))
                    .child(buttons),
            );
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
                        .on_click(cx.listener(move |app, _, _, cx| app.review_sync(index, cx))),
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

    fn confirm_resolution(
        &self,
        index: usize,
        key: String,
        choice: Choice,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if choice == Choice::Download {
            let Some(export) = self.workspace.conflict_export(index, &key) else {
                return;
            };
            #[cfg(not(feature = "sandbox"))]
            let dir = dirs::download_dir().unwrap_or_else(std::env::temp_dir);
            #[cfg(not(feature = "sandbox"))]
            let dialog = cx.prompt_for_new_path(
                &dir,
                std::path::Path::new(&key)
                    .file_name()
                    .and_then(|n| n.to_str()),
            );
            cx.spawn_in(window, async move |app, cx| {
                #[cfg(not(feature = "sandbox"))]
                let Ok(Ok(Some(path))) = dialog.await else {
                    return;
                };
                #[cfg(feature = "sandbox")]
                let path = crate::sandbox::export_path();
                #[cfg(feature = "sandbox")]
                let saved = format!("云端文件已另存到 {}", path.display());
                #[cfg(not(feature = "sandbox"))]
                let saved = String::from("云端文件已另存，未改变冲突状态");
                let result = cx
                    .background_executor()
                    .spawn(async move { export.save(&path) })
                    .await;
                _ = app.update_in(cx, |_, window, cx| {
                    let message = result.err().map_or(saved, |e| e.message().to_owned());
                    window.open_alert_dialog(cx, move |dialog, _, _| {
                        dialog.centered().title(message.clone())
                    });
                });
            })
            .detach();
            return;
        }
        let Some(binding) = &self.workspace.entries[index].binding else {
            return;
        };
        let id = binding.drive_id;
        let Some(selected) = binding.resolution(&key, choice) else {
            return;
        };
        let owner = cx.weak_entity();
        let note = match choice {
            Choice::Download => return,
            Choice::Both => "先将本地内容另存为同目录的普通文件，再将原路径更新为云端内容。",
            Choice::Local => {
                "用当前本地状态替换云端状态，包括删除。Arc 不保留旧内容。手工合并请先保存合并结果，再重新检查。"
            }
            Choice::Cloud => "采用当前云端状态，包括删除。本地不同的工作文件将移入回收站。",
            Choice::Recover => {
                "仅当原设备的任务已经停止、确认没有在途写请求时继续。将按实际内容补记提交，或在原文件未变时撤销未完成的操作。"
            }
        };
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            let selected = selected.clone();
            dialog
                .centered()
                .confirm()
                .title(format!("{label}？"))
                .child(key.clone())
                .child(note)
                .on_ok(move |_, _, cx| {
                    _ = owner.update(cx, |app, cx| {
                        if let Some(index) = app.workspace.binding_index(id)
                            && let Some(b) = app
                                .workspace
                                .entries
                                .get_mut(index)
                                .and_then(|e| e.binding.as_mut())
                            && b.choose(selected.clone())
                        {
                            app.sync_entry(index, cx)
                        }
                    });
                    true
                })
        });
    }
    fn review_sync(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.workspace.entries[index]
            .binding
            .as_mut()
            .is_some_and(Binding::approve_deletes)
        {
            self.sync_entry(index, cx)
        }
    }

    fn edit_excludes(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &self.workspace.entries[index].binding else {
            return;
        };
        let id = b.drive_id;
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
                        let Some(index) = app.workspace.binding_index(id) else { return Ok(()) };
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
        let entry = &self.workspace.entries[index];
        let Some(binding) = &entry.binding else {
            return;
        };
        let id = binding.drive_id;
        let title = format!("解除「{}」的同步绑定？", entry.name);
        let note = format!(
            "解绑后将从{}列表中移除「{}」。云端文件和本地完整文件会保留。仅在线的文件将移除本地占位，不会下载。",
            entry.kind.label(),
            entry.name
        );
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            dialog
                .centered()
                .confirm()
                .title(title.clone())
                .child(note.clone())
                .on_ok(move |_, window, cx| {
                    _ = owner.update(cx, |app, cx| app.detach_entry(id, window, cx));
                    true
                })
        });
    }

    fn detach_entry(&mut self, id: uuid::Uuid, window: &Window, cx: &mut Context<Self>) {
        let Some(index) = self.workspace.binding_index(id) else {
            return;
        };
        let job = self.workspace.begin_detach(index);
        cx.notify();
        let Some(job) = job else { return };
        cx.spawn_in(window, async move |app, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job.run(|_, _, _| {}) })
                .await;
            _ = app.update_in(cx, |app, window, cx| {
                let Some(index) = app.workspace.binding_index(id) else {
                    return;
                };
                let kind = app.workspace.entries[index].kind;
                if app.workspace.finish_sync(index, result) {
                    if let Some((i, _)) = &mut app.interval_editor {
                        if *i == index {
                            app.interval_editor = None;
                        } else if *i > index {
                            *i -= 1;
                        }
                    }
                    let route = app.route.after_removal(index, kind);
                    if matches!(route, Route::EntryDetail(_)) {
                        app.route = route;
                    } else {
                        app.navigate(route, window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
