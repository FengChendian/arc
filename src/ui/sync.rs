use super::{MainApp, panel};
use crate::{
    cloud::ConnectionStatus,
    sync::{Binding, Origin},
    workspace::Workspace,
};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon,
        button::{Button, ButtonVariants},
        h_flex, v_flex,
    },
    prelude::FluentBuilder,
    *,
};

impl MainApp {
    pub fn sync_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(binding) = &self.workspace.entries[index].binding else {
            return;
        };
        if binding.running {
            return;
        }
        let profile = self.workspace.profile(binding.storage_id).cloned();
        let binding = self.workspace.entries[index].binding.as_mut().unwrap();
        let Some(profile) = profile else {
            binding.error = Some("关联的云端存储不可用".into());
            cx.notify();
            return;
        };
        binding.running = true;
        binding.error = None;
        let mut job = binding.clone();
        let task = cx.background_executor().spawn(async move {
            job.sync(&profile);
            job
        });
        cx.spawn(async move |app, cx| {
            let result = task.await;
            _ = app.update(cx, |app, cx| {
                let entry = &mut app.workspace.entries[index];
                entry.files = result.files();
                entry.binding = Some(result);
                if app.workspace.save().is_err() {
                    app.workspace.entries[index].binding.as_mut().unwrap().error =
                        Some("同步记录保存失败，请检查磁盘空间和写入权限".into());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn sync_panel(&self, index: usize, binding: &Binding, cx: &Context<Self>) -> Div {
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
        let label = match (binding.running, binding.initial) {
            (true, Some(Origin::Cloud)) => "正在拉取…",
            (true, Some(Origin::Local)) => "正在上传…",
            (true, None) => "正在同步…",
            (false, Some(_)) => "继续同步",
            _ => "立即同步",
        };
        panel(cx)
            .p_4()
            .gap_2()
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
                        Button::new("sync-now")
                            .primary()
                            .label(label)
                            .loading(binding.running)
                            .disabled(binding.running)
                            .on_click(cx.listener(move |app, _, _, cx| app.sync_entry(index, cx))),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("新增和修改会双向同步。对于已同步的文件，本地删除会同时删除云端副本，云端删除会将本地副本移入回收站。若另一端已修改，同步将停止。"),
            )
            .when_some(binding.error.clone(), |panel, error| {
                panel.child(div().text_color(cx.theme().danger).child(error))
            })
    }

    pub fn check_storage_on_startup(workspace: &mut Workspace, cx: &mut Context<Self>) {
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
}
