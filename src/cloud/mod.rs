pub mod credentials;
mod form;
mod s3;
mod storage;

pub use storage::{ConnectionStatus, Storage};

use crate::MainApp;
use gpui_kit::*;

impl MainApp {
    pub fn check_storage_on_startup(
        workspace: &mut crate::workspace::Workspace,
        cx: &mut Context<Self>,
    ) {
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
