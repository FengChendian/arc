use super::panel;
use crate::sync::{Binding, ExclusionReport, SyncError};
use gpui_kit::{
    assets::IconName,
    component::{ActiveTheme, Disableable, Icon, Sizable, button::Button, h_flex, v_flex},
    prelude::FluentBuilder,
    *,
};
use std::path::PathBuf;

pub(super) struct Exclusions {
    root: PathBuf,
    #[cfg(target_os = "macos")]
    domain: String,
    drive_id: uuid::Uuid,
    repo: Option<uuid::Uuid>,
    result: Option<Result<ExclusionReport, SyncError>>,
}

impl Exclusions {
    pub fn new(binding: &Binding, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            root: binding.local.clone(),
            #[cfg(target_os = "macos")]
            domain: binding.domain_name(),
            drive_id: binding.drive_id,
            repo: binding.repo_id(),
            result: None,
        };
        page.refresh(cx);
        page
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.result = None;
        let root = self.root.clone();
        let id = self.drive_id;
        let repo = self.repo;
        let scan = cx
            .background_executor()
            .spawn(async move { ExclusionReport::scan(&root, id, repo) });
        cx.spawn(async move |page, cx| {
            let result = scan.await;
            _ = page.update(cx, |page, cx| {
                page.result = Some(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for Exclusions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let loading = self.result.is_none();
        #[cfg(target_os = "macos")]
        let location = self.domain.clone();
        #[cfg(not(target_os = "macos"))]
        let location = self
            .root
            .display()
            .to_string()
            .trim_start_matches(r"\\?\")
            .to_owned();
        let body = v_flex().gap_5().child(
            h_flex()
                .gap_3()
                .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                .child(div().flex_1().min_w_0().truncate().child(location))
                .child(
                    Button::new("refresh-exclusions")
                        .small()
                        .outline()
                        .icon(IconName::RefreshCw)
                        .label("刷新")
                        .loading(loading)
                        .disabled(loading)
                        .on_click(cx.listener(|page, _, _, cx| page.refresh(cx))),
                ),
        );
        let report = match &self.result {
            None => return body.child(div().text_color(muted).child("正在读取排除统计…")),
            Some(Err(e)) => return body.child(div().text_color(theme.danger).child(e.message())),
            Some(Ok(report)) => report,
        };
        let total = report.types.values().sum::<usize>();
        let heading = |title: String| {
            div()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title)
        };
        let mut types = report.types.iter().collect::<Vec<_>>();
        types.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        let summary = panel(cx)
            .overflow_hidden()
            .child(
                h_flex()
                    .p_4()
                    .justify_between()
                    .child(heading(format!("{} 种文件类型", types.len())))
                    .child(div().text_color(muted).child(if cfg!(target_os = "macos") {
                        format!("上次同步排除 {total} 个云端文件")
                    } else {
                        format!("本地共排除 {total} 个文件")
                    })),
            )
            .when(types.is_empty(), |table| {
                table.child(div().px_4().pb_4().text_color(muted).child(
                    if report.sources.is_empty() {
                        "未找到 .ignore 文件"
                    } else {
                        "当前规则没有排除文件"
                    },
                ))
            })
            .children(types.into_iter().map(|(kind, count)| {
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(Icon::new(IconName::FileText).size_4().text_color(muted))
                    .child(div().flex_1().truncate().child(kind.clone()))
                    .child(format!("{count} 个文件"))
            }));
        body.child(summary)
            .when(report.skipped > 0, |body| body.child(div().text_color(muted)
                .child(format!("已跳过 {} 个链接或无法识别的占位项", report.skipped))))
            .child(v_flex().gap_2()
                .child(heading("跨设备排除规则".into()))
                .child(div().text_color(muted).child(if cfg!(target_os = "macos") {
                    "在同步盘或子目录新建 UTF-8 编码的 .ignore，每行一条规则。同步完成后点击刷新查看统计。"
                } else {
                    "在同步目录或子目录新建 UTF-8 编码的 .ignore，每行一条规则。修改后点击刷新查看统计，下次同步生效。"
                }))
                .child(div().text_color(muted).child("例如 *.log 排除日志，!keep.log 保留例外，build/ 排除整个目录。规则文件会随项目或库同步到其他设备。")))
            .children(report.sources.iter().map(|(source, lines)| {
                panel(cx).p_4().gap_2()
                    .child(div().font_weight(FontWeight::MEDIUM).child(source.clone()))
                    .when(lines.is_empty(), |row| row.child(div().text_color(muted).child("暂无规则")))
                    .children(lines.iter().map(|rule| {
                        let include = rule.starts_with('!');
                        h_flex().gap_3()
                            .child(div().text_xs().text_color(if include {theme.blue} else {muted})
                                .child(if include {"保留"} else {"排除"}))
                            .child(div().flex_1().min_w_0().child(rule.clone()))
                    }))
            }))
    }
}
