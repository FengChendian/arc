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
#[cfg(any(not(target_os = "macos"), feature = "sandbox"))]
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartMode {
    FromCloud,
    ToNewFolder,
    ToExistingFolder,
}

impl StartMode {
    fn directory(
        self,
        selected: Option<&str>,
        custom: &str,
        name: &str,
    ) -> Result<(Origin, String), &'static str> {
        match self {
            Self::FromCloud => Ok((
                Origin::Cloud,
                selected.ok_or("请选择已有云端文件夹")?.into(),
            )),
            Self::ToExistingFolder => {
                Ok((Origin::Local, selected.ok_or("请选择云端空文件夹")?.into()))
            }
            Self::ToNewFolder => {
                let custom = custom.trim();
                Ok((
                    Origin::Local,
                    if custom.is_empty() { name } else { custom }.into(),
                ))
            }
        }
    }
}

struct CreateForm {
    owner: WeakEntity<MainApp>,
    kind: Kind,
    drive_check: bool,
    interval: Entity<InputState>,
    profiles: Vec<Storage>,
    selected: usize,
    folders: Vec<String>,
    folder: Option<String>,
    mode: StartMode,
    new_folder: Entity<InputState>,
    loading: bool,
    listing_id: u64,
    listing_error: Option<&'static str>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    local: Entity<InputState>,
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
            drive_check: SyncSchedule::NEW.enabled,
            selected: 0,
            folders: vec![],
            folder: None,
            mode: StartMode::FromCloud,
            new_folder: input(match kind {
                Kind::Project => "选填，留空按项目名称自动创建",
                Kind::Library => "选填，留空按库名称自动创建",
            }),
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
            local: input(if cfg!(feature = "sandbox") {
                "点击右侧按钮生成独立目录"
            } else {
                "选择或输入本地文件夹路径"
            }),
            interval: input("1–1440"),
        };
        form.interval.update(cx, |state, cx| {
            state.set_value(SyncSchedule::NEW.interval_minutes.to_string(), window, cx)
        });
        form.load_folders(cx);
        form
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

    #[cfg(feature = "sandbox")]
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match crate::sandbox::new_folder(cfg!(windows) && self.mode != StartMode::FromCloud) {
            Ok(path) => self.local.update(cx, |input, cx| {
                input.set_value(path.to_string_lossy().into_owned(), window, cx)
            }),
            Err(_) => self.error = Some("无法创建隔离测试目录"),
        }
        cx.notify();
    }

    #[cfg(not(feature = "sandbox"))]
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
        #[cfg(any(not(target_os = "macos"), feature = "sandbox"))]
        let local = PathBuf::from(self.local.read(cx).value().trim());
        let app = self.owner.upgrade().ok_or("工作区已关闭")?;
        let workspace = &app.read(cx).workspace;
        workspace.validate_name(self.kind, &name)?;
        let schedule = SyncSchedule::from_input(self.drive_check, &self.interval.read(cx).value())?;
        let (source, directory) = self.mode.directory(
            self.folder.as_deref(),
            &self.new_folder.read(cx).value(),
            &name,
        )?;
        workspace.validate_directory(&profile, &directory)?;
        let reserved = workspace.reserved_paths();
        self.error = None;
        self.busy = true;
        cx.notify();
        window.refresh();
        let task = cx.background_executor().spawn(async move {
            #[cfg(all(target_os = "macos", not(feature = "sandbox")))]
            let binding = Binding::prepare_finder(&profile, &directory, &reserved, source)?;
            #[cfg(any(not(target_os = "macos"), feature = "sandbox"))]
            let binding = Binding::prepare_from(&profile, &directory, &local, &reserved, source)?;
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

    fn set_mode(&mut self, mode: StartMode, cx: &mut Context<Self>) {
        if self.busy || self.mode == mode {
            return;
        }
        self.mode = mode;
        self.folder = None;
        self.error = None;
        cx.notify();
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
        let busy = self.busy;
        let field = |label: SharedString| {
            v_flex()
                .flex_shrink_0()
                .min_w_0()
                .gap_1()
                .child(div().font_weight(FontWeight::MEDIUM).child(label))
        };
        let name_label = SharedString::from(format!("{}名称", self.kind.label()));
        let upload = self.mode != StartMode::FromCloud;
        let create = self.mode == StartMode::ToNewFolder;
        let folder_label = match self.mode {
            StartMode::FromCloud => "已有云端文件夹",
            StartMode::ToExistingFolder => "已有云端空文件夹",
            StartMode::ToNewFolder => "新建云端文件夹（选填）",
        };
        let local_label = if cfg!(all(target_os = "macos", feature = "sandbox")) {
            "隔离测试目录"
        } else if upload {
            "本地源文件夹（本机 NTFS，可包含文件）"
        } else {
            "同步盘位置（本机 NTFS 空文件夹，可含 .ignore）"
        };
        #[cfg(any(not(target_os = "macos"), feature = "sandbox"))]
        let hint = if cfg!(all(target_os = "macos", feature = "sandbox")) {
            "仅使用临时目录和内存模拟存储，不会在 Finder 注册同步盘。退出后数据将清空。"
        } else if cfg!(feature = "sandbox") {
            "仅使用临时目录和内存模拟存储。上传测试目录自带示例文件，下载测试目录为空。退出后数据将清空。"
        } else if upload {
            "云端一级文件夹必须为空。原路径保存当前文件，.arcsync 只存元数据。修改和删除双向同步，请只通过 Arc 写入。"
        } else {
            "云端文件按需下载。首次接入普通目录会读取文件建立哈希索引。发生冲突时保留两端内容，等待你选择。"
        };
        #[cfg(all(target_os = "macos", not(feature = "sandbox")))]
        let hint = if upload {
            "将在 Finder 中创建空同步盘。创建成功后，将本地文件拖入同步盘即可上传。"
        } else {
            "位置由 Finder 管理，打开文件时按需下载。首次接入未建立索引的目录会读取正文计算摘要。"
        };
        let direction = |id: &'static str, label: &'static str, mode: StartMode, active: bool| {
            Button::new(id)
                .flex_1()
                .label(label)
                .when(active, |b| b.primary())
                .when(!active, |b| b.outline())
                .disabled(busy)
                .on_click(cx.listener(move |form, _, _, cx| {
                    if !active {
                        form.set_mode(mode, cx);
                    }
                }))
        };
        let (toggle_label, toggle_mode) = if create {
            ("选择已有", StartMode::ToExistingFolder)
        } else {
            ("新建文件夹", StartMode::ToNewFolder)
        };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().font_weight(FontWeight::MEDIUM).child(
                        if cfg!(target_os = "macos") {
                            "Finder 同步盘"
                        } else {
                            "首次同步方向"
                        },
                    ))
                    .child(direction(
                        "from-cloud",
                        if cfg!(target_os = "macos") {
                            "接入已有目录"
                        } else {
                            "云端 → 本地"
                        },
                        StartMode::FromCloud,
                        !upload,
                    ))
                    .child(direction(
                        "from-local",
                        if cfg!(target_os = "macos") {
                            "创建空盘"
                        } else {
                            "本地 → 云端"
                        },
                        StartMode::ToNewFolder,
                        upload,
                    )),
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
            .child(
                field(folder_label.into()).child(
                    h_flex()
                        .gap_2()
                        .when(create, |row| {
                            row.child(
                                Input::new(&self.new_folder)
                                    .id("new-cloud-folder")
                                    .aria_label(folder_label)
                                    .flex_1()
                                    .min_w_0()
                                    .disabled(busy),
                            )
                        })
                        .when(!create, |row| {
                            row.child(div().flex_1().min_w_0().child(self.picker(false, cx)))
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
                                )
                        })
                        .when(upload, |row| {
                            row.child(
                                Button::new("toggle-cloud-folder")
                                    .outline()
                                    .label(toggle_label)
                                    .disabled(busy)
                                    .on_click(cx.listener(move |form, _, _, cx| {
                                        form.set_mode(toggle_mode, cx);
                                    })),
                            )
                        }),
                ),
            )
            .when(cfg!(any(not(target_os = "macos"), feature = "sandbox")), |form| {
                form.child(
                    field(local_label.into()).child(
                        h_flex()
                            .gap_2()
                            .child(
                                Input::new(&self.local)
                                    .id("new-local")
                                    .aria_label(local_label)
                                    .flex_1()
                                    .min_w_0()
                                    .disabled(busy || cfg!(feature = "sandbox")),
                            )
                            .child(
                                Button::new("choose-folder")
                                    .outline()
                                    .label(if cfg!(feature = "sandbox") {
                                        "创建测试目录"
                                    } else {
                                        "浏览…"
                                    })
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|form, _, window, cx| form.browse(window, cx)),
                                    ),
                            ),
                    ),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "目录中的 .ignore 会同步到其他设备。每行一条排除规则，例如 *.tmp 或 build/。",
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Switch::new("new-auto-sync")
                            .label("定期检查云端更新")
                            .checked(self.drive_check)
                            .disabled(busy)
                            .on_change(cx.listener(|form, enabled: &bool, _, cx| {
                                form.drive_check = *enabled;
                                form.error = None;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child("检查间隔")
                    .child(
                        Input::new(&self.interval)
                            .id("new-sync-interval")
                            .aria_label("检查间隔（分钟）")
                            .w_20()
                            .disabled(busy || !self.drive_check),
                    )
                    .child("分钟"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(hint),
            )
            .when_some(
                self.error
                    .or(if create { None } else { self.listing_error }),
                |body, error| {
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
                },
            )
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
                                        .label(if busy {
                                            "正在验证…"
                                        } else {
                                            "创建同步盘"
                                        })
                                        .on_click(move |_, window, cx| {
                                            submit.update(cx, |form, cx| form.submit(window, cx))
                                        }),
                                ),
                        )
                });
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{Origin, StartMode};

    #[test]
    fn only_new_cloud_folders_default_to_the_entry_name() {
        let existing = Some("selected");
        for mode in [StartMode::FromCloud, StartMode::ToExistingFolder] {
            assert!(mode.directory(None, "custom", "project").is_err());
            let (source, name) = mode.directory(existing, "custom", "project").unwrap();
            assert_eq!(name, "selected");
            assert_eq!(source == Origin::Cloud, mode == StartMode::FromCloud);
        }
        for (input, expected) in [("  ", "project"), (" custom ", "custom")] {
            let (source, name) = StartMode::ToNewFolder
                .directory(existing, input, "project")
                .unwrap();
            assert!(source == Origin::Local);
            assert_eq!(name, expected);
        }
    }
}
