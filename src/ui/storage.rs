use super::MainApp;
use crate::{
    cloud::{self, ConnectionStatus, Storage},
    workspace::Workspace,
};
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        dialog::DialogFooter,
        h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};
use std::cell::Cell;

impl ConnectionStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Disconnected => "未连接",
            Self::Connecting => "连接中",
            Self::Connected => "已连接",
            Self::Failed(_) => "连接失败",
        }
    }

    pub(super) fn color(&self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Self::Disconnected => theme.muted_foreground.opacity(0.5),
            Self::Connecting => theme.blue,
            Self::Connected => theme.green,
            Self::Failed(_) => theme.danger,
        }
    }
}

struct StorageForm {
    owner: WeakEntity<MainApp>,
    index: Option<usize>,
    fields: [Entity<InputState>; 6],
    status: ConnectionStatus,
    demo: bool,
    error: Option<&'static str>,
}

impl StorageForm {
    fn new(
        owner: WeakEntity<MainApp>,
        index: Option<usize>,
        profile: Storage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // A saved profile can be reopened while its previous probe is still running.
        if !profile.demo
            && profile.status == ConnectionStatus::Connecting
            && let (Some(app), Some(i)) = (owner.upgrade(), index)
        {
            let mut waiting = true;
            cx.observe_in(&app, window, move |form, app, window, cx| {
                if waiting
                    && let Some(saved) = app.read(cx).workspace.storage.get(i)
                    && saved.status != ConnectionStatus::Connecting
                {
                    waiting = false;
                    // A startup probe also restores the masked input values.
                    *form = Self::new(form.owner.clone(), Some(i), saved.clone(), window, cx);
                    cx.notify();
                }
            })
            .detach();
        }
        let mut inputs = [
            (profile.name, "阿里云 OSS"),
            (profile.endpoint, "https://oss-cn-hangzhou.aliyuncs.com"),
            (profile.bucket, "arc-backup"),
            (profile.region, "cn-hangzhou"),
            (profile.access_key_id, "输入 Access Key ID"),
            (profile.access_key_secret, "输入 Access Key Secret"),
        ]
        .into_iter();
        let fields = std::array::from_fn(|i| {
            let (value, hint) = inputs.next().unwrap();
            let field = cx.new(|cx| InputState::new(window, cx).placeholder(hint).masked(i == 5));
            if !value.is_empty() {
                field.update(cx, |input, cx| input.set_value(value, window, cx));
            }
            cx.subscribe(&field, move |form, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    form.error = None;
                    if i != 0 {
                        form.status = ConnectionStatus::Disconnected;
                    }
                    cx.notify();
                }
            })
            .detach();
            field
        });
        Self {
            owner,
            index,
            fields,
            status: profile.status,
            demo: profile.demo,
            error: None,
        }
    }

    fn draft(&self, cx: &App) -> Result<Storage, &'static str> {
        let [name, endpoint, bucket, region, id, secret] = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().trim().to_owned());
        let mut storage = Storage::parse([name, endpoint, bucket, region])?;
        #[cfg(feature = "sandbox")]
        if storage.endpoint != crate::sandbox::ENDPOINT {
            return Err("隔离测试仅支持内置模拟服务地址");
        }
        if id.is_empty() || secret.is_empty() {
            return Err("请填写 Access Key ID 和 Access Key Secret");
        }
        storage.access_key_id = id;
        storage.access_key_secret = secret;
        storage.status = self.status.clone();
        Ok(storage)
    }

    fn test_connection(&mut self, cx: &mut Context<Self>) {
        if self.demo || self.status == ConnectionStatus::Connecting {
            return;
        }
        let mut draft = match self.draft(cx) {
            Ok(value) => value,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.status = ConnectionStatus::Connecting;
        cx.notify();
        let owner = self.owner.clone();
        let id = self.index.and_then(|i| {
            owner
                .upgrade()?
                .read(cx)
                .workspace
                .storage
                .get(i)?
                .credential_id
        });
        // Only publish probes for the saved configuration. Edits stay local until Save.
        let publish = move |draft: &Storage, status: &ConnectionStatus, cx: &mut App| {
            if let Some(id) = id {
                _ = owner.update(cx, |app, cx| {
                    if let Some(saved) = app
                        .workspace
                        .storage
                        .iter_mut()
                        .find(|s| s.credential_id == Some(id))
                        && saved.same_connection(draft)
                    {
                        saved.status = status.clone();
                        cx.notify();
                    }
                });
            }
        };
        publish(&draft, &self.status, cx);
        let probe = cx.background_executor().spawn(async move {
            draft.status = cloud::probe(&draft);
            draft
        });
        cx.spawn(async move |form, cx| {
            let result = probe.await;
            cx.update(|cx| publish(&result, &result.status, cx));
            _ = form.update(cx, |form, cx| {
                if form
                    .draft(cx)
                    .is_ok_and(|draft| draft.same_connection(&result))
                {
                    form.status = result.status;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn submit(&mut self, remove: bool, cx: &mut Context<Self>) -> bool {
        if self.demo {
            return true;
        }
        if self.status == ConnectionStatus::Connecting {
            return false;
        }
        let value = if remove {
            Ok(None)
        } else {
            self.draft(cx).map(Some)
        };
        let result = value.and_then(|value| {
            self.owner
                .update(cx, |app, cx| {
                    app.workspace.update_storage(self.index, value)?;
                    cx.notify();
                    Ok(())
                })
                .unwrap_or(Err("工作区已关闭"))
        });
        self.error = result.err();
        cx.notify();
        result.is_ok()
    }
}

impl Render for StorageForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.status.clone();
        let busy = !self.demo && status == ConnectionStatus::Connecting;
        let description = match &status {
            ConnectionStatus::Failed(reason) => format!("连接失败 · {reason}"),
            other => other.label().to_owned(),
        };
        let field = |i: usize, label: &'static str| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().font_weight(FontWeight::MEDIUM).child(label))
                .child(
                    Input::new(&self.fields[i])
                        .id(format!("storage-{i}"))
                        .aria_label(label)
                        .when(i == 5, |input| input.mask_toggle())
                        .disabled(
                            self.demo
                                || busy
                                || (cfg!(feature = "sandbox") && matches!(i, 1 | 4 | 5)),
                        ),
                )
        };
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(if cfg!(feature = "sandbox") {
                        format!("进程内模拟存储 · {description}")
                    } else {
                        format!("S3 兼容存储 · {description}")
                    }),
            )
            .when(self.demo, |view| {
                let states = [
                    ConnectionStatus::Disconnected,
                    ConnectionStatus::Connecting,
                    ConnectionStatus::Connected,
                    ConnectionStatus::Failed("模拟请求超时".into()),
                ];
                view.child(
                    h_flex()
                        .gap_1()
                        .child("模拟状态")
                        .children(states.into_iter().map(|state| {
                            let button = Button::new(state.label()).small().label(state.label());
                            button
                                .when(state == status, |b| b.primary())
                                .on_click(cx.listener(move |form, _, _, cx| {
                                    form.status = state.clone();
                                    if let Some(index) = form.index {
                                        _ = form.owner.update(cx, |app, cx| {
                                            app.workspace.storage[index].status = state.clone();
                                            cx.notify();
                                        });
                                        cx.notify();
                                    }
                                }))
                        })),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(field(0, "显示名称"))
                    .child(field(1, "服务地址 Endpoint")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(field(2, "存储桶 Bucket"))
                    .child(field(3, "区域 Region")),
            )
            .when(!self.demo, |view| {
                view.child(
                    h_flex()
                        .gap_2()
                        .child(field(4, "Access Key ID"))
                        .child(field(5, "Access Key Secret")),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("凭据保存在系统凭据管理器中，启动时自动测试连接。"),
                        )
                        .child(
                            Button::new("test-storage")
                                .outline()
                                .loading(busy)
                                .disabled(busy)
                                .label(if busy { "测试中…" } else { "测试连接" })
                                .on_click(cx.listener(|form, _, _, cx| form.test_connection(cx))),
                        ),
                )
            })
            .when_some(self.error, |view, error| {
                view.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
    }
}

impl MainApp {
    pub(super) fn check_storage_on_startup(workspace: &mut Workspace, cx: &mut Context<Self>) {
        for storage in workspace.storage.iter_mut().filter(|s| !s.demo) {
            let Some(id) = storage.credential_id else {
                storage.status = ConnectionStatus::Failed("请补填访问密钥并保存".into());
                continue;
            };
            storage.status = ConnectionStatus::Connecting;
            let mut profile = storage.clone();
            let task = cx.background_executor().spawn(async move {
                profile.restore_and_probe();
                profile
            });
            cx.spawn(async move |app, cx| {
                let result = task.await;
                _ = app.update(cx, |app, cx| {
                    // Removal can shift indices, and edits replace the credential ID.
                    if let Some(saved) = app.workspace.storage.iter_mut().find(|s| {
                        s.credential_id == Some(id)
                            && s.name == result.name
                            && s.status == ConnectionStatus::Connecting
                    }) {
                        *saved = result;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub fn storage_dialog(
        &self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = index
            .map(|i| self.workspace.storage[i].clone())
            .unwrap_or_else(|| {
                #[cfg(feature = "sandbox")]
                return crate::sandbox::profile();
                #[cfg(not(feature = "sandbox"))]
                Storage::default()
            });
        let demo = profile.demo;
        let owner = cx.weak_entity();
        let form = cx.new(|cx| StorageForm::new(owner, index, profile, window, cx));
        let focus = Cell::new(!demo);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus.replace(false) {
                form.read(cx).fields[0].focus_handle(cx).focus(window, cx);
            }
            let confirm = form.clone();
            let action = |remove| {
                let form = form.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    if form.update(cx, |form, cx| form.submit(remove, cx)) {
                        window.close_dialog(cx);
                    }
                }
            };
            dialog
                .centered()
                .w(px(580.))
                .overlay_closable(false)
                .title(if demo {
                    "阿里云 OSS"
                } else if index.is_some() {
                    "编辑云端存储"
                } else {
                    "添加云端存储"
                })
                .child(form.clone())
                .on_ok(move |_, _, cx| confirm.update(cx, |form, cx| form.submit(false, cx)))
                .footer(
                    DialogFooter::new()
                        .when(index.is_some() && !demo, |footer| {
                            footer.child(
                                Button::new("remove-storage")
                                    .ghost()
                                    .label("移除本地配置")
                                    .on_click(action(true)),
                            )
                        })
                        .when(!demo, |footer| {
                            footer.child(
                                Button::new("cancel-storage")
                                    .outline()
                                    .label("取消")
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                        })
                        .child(
                            Button::new("save-storage")
                                .primary()
                                .label(if demo {
                                    "关闭"
                                } else if index.is_some() {
                                    "保存"
                                } else {
                                    "添加"
                                })
                                .on_click(action(false)),
                        ),
                )
        });
    }
}
