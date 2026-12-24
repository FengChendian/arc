use super::{MainApp, Route};
use crate::{
    cloud::Storage,
    sync::{self, Binding, Origin, SyncSchedule},
    workspace::Kind,
};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, WindowExt,
        button::{Button, ButtonVariants},
        dialog::DialogFooter,
        h_flex,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu, PopupMenuItem},
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};
use std::path::PathBuf;

struct CreateForm {
    owner: WeakEntity<MainApp>,
    kind: Kind,
    origin: Origin,
    drive: bool,
    drive_check: bool,
    drive_interval: Entity<InputState>,
    auto_sync: bool,
    interval: Entity<InputState>,
    profiles: Vec<Storage>,
    selected: usize,
    folders: Vec<String>,
    folder: Option<String>,
    loading: bool,
    listing_id: u64,
    listing_error: Option<&'static str>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    local: Entity<InputState>,
    prefix: Entity<InputState>,
    excludes: Entity<InputState>,
    busy: bool,
    error: Option<&'static str>,
}

impl CreateForm {
    fn new(
        owner: WeakEntity<MainApp>,
        kind: Kind,
        profiles: Vec<Storage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |hint| {
            let field = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            cx.subscribe(&field, |form, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && form.error.take().is_some() {
                    cx.notify();
                }
            })
            .detach();
            field
        };
        let mut form = Self {
            owner,
            kind,
            profiles,
            origin: Origin::Cloud,
            drive: false,
            drive_check: SyncSchedule::NEW.enabled,
            drive_interval: input("1–1440"),
            auto_sync: SyncSchedule::NEW.enabled,
            selected: 0,
            folders: vec![],
            folder: None,
            loading: false,
            listing_id: 0,
            listing_error: None,
            busy: false,
            error: None,
            name: input(match kind {
                Kind::Project => "例如「毕业设计」",
                Kind::Library => "例如「研究文献」",
            }),
            description: input("选填"),
            local: input("选择或输入本地文件夹路径"),
            excludes: input("选填，如 *.tmp; target; logs/**"),
            prefix: input("留空时使用上方名称"),
            interval: input("1–1440"),
        };
        for interval in [&form.interval, &form.drive_interval] {
            interval.update(cx, |state, cx| {
                state.set_value(SyncSchedule::NEW.interval_minutes.to_string(), window, cx)
            });
        }
        form.load_folders(cx);
        form
    }

    fn schedule_fields(&self) -> (bool, &Entity<InputState>) {
        if self.drive {
            (self.drive_check, &self.drive_interval)
        } else {
            (self.auto_sync, &self.interval)
        }
    }

    fn load_folders(&mut self, cx: &mut Context<Self>) {
        self.listing_id += 1;
        self.loading = false;
        self.folder = None;
        self.folders.clear();
        self.listing_error = None;
        self.error = None;
        let Some(profile) = self.profiles.get(self.selected).cloned() else {
            return;
        };
        if self.origin == Origin::Local {
            return;
        }
        self.loading = true;
        let listing_id = self.listing_id;
        let task = cx
            .background_executor()
            .spawn(async move { sync::directories(&profile) });
        cx.spawn(async move |form, cx| {
            let result = task.await;
            _ = form.update(cx, |form, cx| {
                if form.listing_id != listing_id {
                    return;
                }
                form.loading = false;
                match result {
                    Ok(names) => form.folders = names,
                    Err(err) => form.listing_error = Some(err.message()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择文件夹".into()),
        });
        cx.spawn_in(window, async move |form, cx| {
            let result = paths.await;
            _ = form.update_in(cx, |form, window, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            form.local.update(cx, |input, cx| {
                                input.set_value(path.to_string_lossy().into_owned(), window, cx)
                            });
                            if form.origin == Origin::Local
                                && form.name.read(cx).value().is_empty()
                                && let Some(name) = path.file_name()
                            {
                                form.name.update(cx, |input, cx| {
                                    input.set_value(name.to_string_lossy().into_owned(), window, cx)
                                });
                            }
                        }
                    }
                    Ok(Ok(None)) => (),
                    _ => form.error = Some("无法打开文件夹选择器，请直接输入路径"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if let Err(error) = self.start(window, cx) {
            self.error = Some(error);
            cx.notify();
        }
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let profile = self
            .profiles
            .get(self.selected)
            .cloned()
            .ok_or("请先添加云端存储")?;
        let name = self.name.read(cx).value().trim().to_owned();
        let description = self.description.read(cx).value();
        let local = PathBuf::from(self.local.read(cx).value().trim());
        let origin = self.origin;
        let app = self.owner.upgrade().ok_or("工作区已关闭")?;
        let workspace = &app.read(cx).workspace;
        workspace.validate_name(self.kind, &name)?;
        let drive = self.drive;
        let (enabled, interval) = self.schedule_fields();
        let schedule = SyncSchedule::from_input(enabled, &interval.read(cx).value())?;
        let directory = match origin {
            Origin::Cloud => self.folder.clone().ok_or("请选择已有云端目录")?,
            Origin::Local => {
                let custom = self.prefix.read(cx).value();
                if custom.trim().is_empty() {
                    name.clone()
                } else {
                    custom.trim().to_owned()
                }
            }
        };
        let excludes = self.excludes.read(cx).value().trim().to_owned();
        Binding::validate_excludes(&excludes).map_err(sync::SyncError::message)?;
        workspace.validate_directory(&profile, &directory)?;
        let reserved = workspace.reserved_paths();
        self.error = None;
        self.busy = true;
        cx.notify();
        window.refresh();
        let task = cx.background_executor().spawn(async move {
            let binding = Binding::prepare_filtered(
                &profile, origin, &directory, &local, &reserved, excludes,
            )?;
            let binding = if drive {
                binding.into_drive()?
            } else {
                binding
            };
            Ok::<_, sync::SyncError>(binding.with_schedule(schedule))
        });
        cx.spawn_in(window, async move |form, cx| {
            let result = task.await;
            _ = form.update_in(cx, |form, window, cx| {
                form.busy = false;
                let saved = result.map_err(|e| e.message()).and_then(|binding| {
                    app.update(cx, |app, cx| {
                        app.workspace
                            .add_entry(form.kind, &name, &description, Some(binding))?;
                        let index = app.workspace.entries.len() - 1;
                        app.navigate(Route::EntryDetail(index), window, cx);
                        app.sync_entry(index, cx);
                        Ok(())
                    })
                });
                match saved {
                    Ok(()) => window.close_dialog(cx),
                    Err(err) => form.error = Some(err),
                }
                window.refresh();
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    fn picker(&self, storage: bool, cx: &Context<Self>) -> impl IntoElement {
        let (id, items, current, hint) = if storage {
            (
                "new-storage",
                self.profiles
                    .iter()
                    .map(|p| format!("{}  ·  {}", p.name, p.bucket))
                    .collect::<Vec<_>>(),
                Some(self.selected),
                "选择云端存储",
            )
        } else {
            let hint = if self.loading {
                "正在读取云端目录…"
            } else if self.folders.is_empty() {
                "暂无可选目录"
            } else {
                "选择已有的一级目录"
            };
            (
                "new-directory",
                self.folders.clone(),
                self.folders
                    .iter()
                    .position(|f| Some(f) == self.folder.as_ref()),
                hint,
            )
        };
        let form = cx.weak_entity();
        let text = current
            .and_then(|i| items.get(i))
            .cloned()
            .unwrap_or_else(|| hint.into());
        let disabled = self.busy || items.is_empty() || (!storage && self.loading);
        Button::new(id)
            .outline()
            .w_full()
            .disabled(disabled)
            .accessibility_label(text.clone())
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(Icon::new(IconName::ChevronDown).size_4())
            .dropdown_menu(move |mut menu, _, _| {
                menu = menu.min_w(px(280.)).max_h(px(220.)).scrollable(true);
                for (i, label) in items.iter().enumerate() {
                    let form = form.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label.clone())
                            .checked(current == Some(i))
                            .on_click(move |_, window, cx| {
                                _ = form.update(cx, |form, cx| {
                                    if form.busy || (!storage && form.loading) {
                                        return;
                                    }
                                    if storage {
                                        if form.selected != i {
                                            form.selected = i;
                                            form.load_folders(cx);
                                        }
                                    } else if let Some(folder) = form.folders.get(i).cloned() {
                                        let name = form.name.read(cx).value();
                                        if name.is_empty()
                                            || form.folder.as_deref() == Some(name.as_ref())
                                        {
                                            form.name.update(cx, |input, cx| {
                                                input.set_value(folder.clone(), window, cx)
                                            });
                                        }
                                        form.folder = Some(folder);
                                        form.error = None;
                                    }
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            })
    }
}

impl Render for CreateForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cloud = self.origin == Origin::Cloud;
        let busy = self.busy;
        let field = |label: SharedString| {
            v_flex()
                .flex_shrink_0()
                .min_w_0()
                .gap_1()
                .child(div().font_weight(FontWeight::MEDIUM).child(label))
        };
        let mode = |origin, drive, id, icon, label| {
            Button::new(id)
                .flex_1()
                .icon(Icon::new(icon))
                .label(label)
                .when(self.origin == origin && self.drive == drive, |b| {
                    b.primary()
                })
                .disabled(busy)
                .on_click(cx.listener(move |form, _, window, cx| {
                    if form.origin != origin || form.drive != drive {
                        form.drive = drive;
                        form.origin = origin;
                        form.local
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        form.load_folders(cx);
                        window.refresh();
                        cx.notify();
                    }
                }))
        };
        let name_label = SharedString::from(format!("{}名称", self.kind.label()));
        let local_label = if self.drive {
            "同步盘位置（本机 NTFS 空文件夹）"
        } else if cloud {
            "本地目标目录（空文件夹）"
        } else {
            "本地源目录"
        };
        let first_sync = if cloud {
            "首次仅拉取所选目录。"
        } else {
            "首次上传源目录内所有文件（含隐藏文件，排除 .arcsync 和自定义规则匹配项）。"
        };
        let (enabled, interval) = self.schedule_fields();
        let hint = if self.drive {
            "Arc 运行时按需下载，保存后自动上传，删除会双向同步。关闭定期检查后，启动时仍会检查云端，也可手动检查。".to_owned()
        } else {
            format!(
                "{first_sync}后续同步时，本地删除会删除云端副本，云端删除会将本地文件移入回收站。"
            )
        };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(mode(
                        Origin::Cloud,
                        false,
                        "from-cloud",
                        IconName::CloudDownload,
                        "从云端拉取",
                    ))
                    .child(mode(
                        Origin::Local,
                        false,
                        "from-local",
                        IconName::CloudUpload,
                        "从本地上传",
                    ))
                    .when(cfg!(windows), |row| {
                        row.child(mode(
                            Origin::Cloud,
                            true,
                            "sync-drive",
                            IconName::Cloud,
                            "同步盘",
                        ))
                    }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        field(name_label.clone()).flex_1().child(
                            Input::new(&self.name)
                                .id("new-name")
                                .aria_label(name_label)
                                .disabled(busy),
                        ),
                    )
                    .child(
                        field("说明".into()).flex_1().child(
                            Input::new(&self.description)
                                .id("new-description")
                                .aria_label("说明")
                                .disabled(busy),
                        ),
                    ),
            )
            .child(field("云端存储 · Bucket".into()).child(self.picker(true, cx)))
            .map(|body| {
                if cloud {
                    body.child(
                        field("已有云端目录".into()).child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().min_w_0().child(self.picker(false, cx)))
                                .child(
                                    Button::new("refresh-folders")
                                        .outline()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .tooltip("刷新云端目录")
                                        .accessibility_label("刷新云端目录")
                                        .disabled(busy || self.loading)
                                        .loading(self.loading)
                                        .on_click(cx.listener(|form, _, _, cx| {
                                            form.load_folders(cx);
                                            cx.notify();
                                        })),
                                ),
                        ),
                    )
                } else {
                    body.child(
                        field("新建云端目录".into()).child(
                            Input::new(&self.prefix)
                                .id("new-prefix")
                                .aria_label("新建云端目录")
                                .disabled(busy),
                        ),
                    )
                }
            })
            .child(
                field(local_label.into()).child(
                    h_flex()
                        .gap_2()
                        .child(
                            Input::new(&self.local)
                                .id("new-local")
                                .aria_label(local_label)
                                .flex_1()
                                .min_w_0()
                                .disabled(busy),
                        )
                        .child(
                            Button::new("choose-folder")
                                .outline()
                                .label("浏览…")
                                .disabled(busy)
                                .on_click(
                                    cx.listener(|form, _, window, cx| form.browse(window, cx)),
                                ),
                        ),
                ),
            )
            .child(
                field("排除规则（用分号分隔）".into()).child(
                    Input::new(&self.excludes)
                        .id("new-excludes")
                        .aria_label("排除规则")
                        .disabled(busy),
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Switch::new("new-auto-sync")
                            .label(if self.drive {
                                "定期检查云端更新"
                            } else {
                                "自动同步"
                            })
                            .checked(enabled)
                            .disabled(busy)
                            .on_change(cx.listener(|form, enabled: &bool, _, cx| {
                                if form.drive {
                                    form.drive_check = *enabled;
                                } else {
                                    form.auto_sync = *enabled;
                                }
                                form.error = None;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child("检查间隔")
                    .child(
                        Input::new(interval)
                            .id("new-sync-interval")
                            .aria_label("检查间隔（分钟）")
                            .w_20()
                            .disabled(busy || !enabled),
                    )
                    .child("分钟"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(hint),
            )
            .when_some(self.error.or(self.listing_error), |body, error| {
                body.child(
                    div()
                        .id("form-error")
                        .test_support()
                        .role(Role::Alert)
                        .aria_label(error)
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error),
                )
            })
    }
}

impl MainApp {
    pub fn create_button(&self, kind: Kind, cx: &Context<Self>) -> Button {
        Button::new("create-entry")
            .primary()
            .min_w(px(100.))
            .icon(Icon::new(IconName::Plus))
            .label(kind.create_label())
            .on_click(cx.listener(move |app, _, window, cx| {
                let profiles: Vec<_> = app
                    .workspace
                    .storage
                    .iter()
                    .filter(|s| !s.demo && s.id().is_some())
                    .cloned()
                    .collect();
                let owner = cx.weak_entity();
                if profiles.is_empty() {
                    window.open_dialog(cx, move |dialog, _, _| {
                        let owner = owner.clone();
                        dialog
                            .centered()
                            .title(kind.create_label())
                            .child("请先添加云端存储并指定 Bucket，或为已有配置补填密钥。")
                            .footer(
                                DialogFooter::new().child(
                                    Button::new("add-first-storage")
                                        .primary()
                                        .label("添加云端存储")
                                        .on_click(move |_, window, cx| {
                                            window.close_dialog(cx);
                                            _ = owner.update(cx, |app, cx| {
                                                app.storage_dialog(None, window, cx)
                                            });
                                        }),
                                ),
                            )
                    });
                    return;
                }
                let form = cx.new(|cx| CreateForm::new(owner, kind, profiles, window, cx));
                window.open_dialog(cx, move |dialog, _, cx| {
                    let busy = form.read(cx).busy;
                    let action = match form.read(cx).origin {
                        Origin::Cloud if form.read(cx).drive => "创建同步盘",
                        Origin::Cloud => "拉取到本地",
                        Origin::Local => "创建并上传",
                    };
                    let confirm = form.clone();
                    let submit = form.clone();
                    let cancel = form.clone();
                    dialog
                        .centered()
                        .w(px(520.))
                        .overlay_closable(false)
                        .close_button(!busy)
                        .keyboard(!busy)
                        .title(kind.create_label())
                        .child(form.clone())
                        .on_cancel(move |_, _, cx| !cancel.read(cx).busy)
                        .on_ok(move |_, window, cx| {
                            confirm.update(cx, |form, cx| form.submit(window, cx));
                            false
                        })
                        .footer(
                            DialogFooter::new()
                                .child(
                                    Button::new("cancel-create")
                                        .outline()
                                        .disabled(busy)
                                        .label("取消")
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("confirm-create")
                                        .primary()
                                        .disabled(busy)
                                        .loading(busy)
                                        .label(if busy { "正在验证…" } else { action })
                                        .on_click(move |_, window, cx| {
                                            submit.update(cx, |form, cx| form.submit(window, cx))
                                        }),
                                ),
                        )
                });
            }))
    }
}
