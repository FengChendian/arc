use crate::{
    MainApp,
    workspace::{Kind, Route},
};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Collapsible, Icon, h_flex,
        sidebar::{
            Sidebar, SidebarGroup, SidebarItem, SidebarMenu, SidebarMenuItem, SidebarToggleButton,
        },
    },
    prelude::FluentBuilder,
    *,
};
use std::sync::{Arc, LazyLock};

fn app_icon(dark: bool) -> Arc<Image> {
    fn load(format: ImageFormat, bytes: &[u8]) -> Arc<Image> {
        Arc::new(Image::from_bytes(format, bytes.to_vec()))
    }

    static DARK: LazyLock<Arc<Image>> =
        LazyLock::new(|| load(ImageFormat::Ico, include_bytes!("../assets/icon.ico")));
    static LIGHT: LazyLock<Arc<Image>> =
        LazyLock::new(|| load(ImageFormat::Svg, include_bytes!("../assets/icon-light.svg")));
    Arc::clone(if dark { &DARK } else { &LIGHT })
}

fn count_badge(count: usize, cx: &App) -> Div {
    div()
        .bg(cx.theme().foreground.opacity(0.06))
        .text_color(cx.theme().muted_foreground)
        .rounded(cx.theme().radius)
        .text_xs()
        .px_1p5()
        .child(count.to_string())
}

impl MainApp {
    pub fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let active = self.workspace.top_level_route(self.route);
        let item = |route: Route, icon: IconName| {
            SidebarMenuItem::new(self.workspace.label(route))
                .icon(Icon::new(icon).size_4())
                .min_h(px(34.))
                .active(active == route)
                .on_click(cx.listener(move |app, _, window, cx| app.navigate(route, window, cx)))
        };

        // Extend the rules through the sidebar's built-in padding.
        let inset = if self.collapsed { px(8.) } else { px(12.) };
        let header = h_flex()
            .flex_1()
            .mx(-inset)
            .px(inset)
            .h(px(64.) - inset)
            .pb(inset)
            .border_b_1()
            .border_color(cx.theme().sidebar_border)
            .gap_2()
            .when(!self.collapsed, |row| {
                row.pl_5()
                    .child(img(app_icon(cx.theme().is_dark())).size_7().flex_shrink_0())
                    .child(
                        div()
                            .flex_1()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Arc"),
                    )
            })
            .when(self.collapsed, |row| row.justify_center())
            .child(
                SidebarToggleButton::new()
                    .collapsed(self.collapsed)
                    .accessibility_label(if self.collapsed {
                        "展开侧栏"
                    } else {
                        "折叠侧栏"
                    })
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.collapsed = !app.collapsed;
                        cx.notify();
                    })),
            );

        let projects = self.workspace.count(Kind::Project);
        let libraries = self.workspace.count(Kind::Library);
        // Reserve the same trailing column even when the counts have different lengths.
        let digits = projects.max(libraries).to_string().len();
        let suffix_column = move || {
            h_flex()
                .w(rems(0.75 + 0.5 * digits as f32))
                .justify_center()
        };
        let home = |kind: Kind, count| {
            item(Route::Home(kind), kind.icon())
                .suffix(move |_, cx| suffix_column().child(count_badge(count, cx)))
        };
        let tasks = item(Route::Tasks, IconName::RefreshCw);
        let tasks = tasks.when(
            self.workspace
                .task
                .as_ref()
                .is_some_and(|task| task.running()),
            |item| {
                item.suffix(move |_, cx| {
                    suffix_column().child(div().size_2().rounded_full().bg(cx.theme().blue))
                })
            },
        );
        let menu = SidebarMenu::new()
            .gap_1()
            .child(home(Kind::Project, projects))
            .child(home(Kind::Library, libraries))
            .child(tasks)
            .child(item(Route::History, IconName::Clock));

        let settings = SidebarMenu::new()
            .child(item(Route::Settings, IconName::Settings))
            .collapsed(self.collapsed);
        let footer = div()
            .flex_1()
            .min_w_0()
            .mx(-inset)
            .px(inset)
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().sidebar_border)
            .child(settings.render("settings", window, cx));

        Sidebar::new("navigator")
            .w(px(240.))
            .collapsed(self.collapsed)
            .header(header)
            .child(SidebarGroup::new("工作区").child(menu))
            .footer(footer)
    }
}
