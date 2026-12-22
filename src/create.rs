use crate::{MainApp, workspace::Kind};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Icon, WindowExt,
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

struct CreateForm {
    owner: WeakEntity<MainApp>,
    kind: Kind,
    name: Entity<InputState>,
    description: Entity<InputState>,
    error: Option<&'static str>,
}

impl CreateForm {
    fn new(
        owner: WeakEntity<MainApp>,
        kind: Kind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (example, hint) = match kind {
            Kind::Project => ("例如「毕业设计」", "简要说明项目目标"),
            Kind::Library => ("例如「研究文献」", "描述这个库要收集的资料"),
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(example));
        let description = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        cx.subscribe(&name, |form, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && form.error.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        Self {
            owner,
            kind,
            name,
            description,
            error: None,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let name = self.name.read(cx).value();
        let note = self.description.read(cx).value();
        let result = self.owner.update(cx, |app, cx| {
            app.workspace.create(self.kind, &name, &note)?;
            app.home_scroll.set_offset(Point::default());
            app.filter = crate::files::FileFilter::All;
            app.search
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            Ok(())
        });
        if let Ok(Err(error)) = result {
            self.error = Some(error);
            self.name.focus_handle(cx).focus(window, cx);
            cx.notify();
            return false;
        }
        true
    }
}

impl Render for CreateForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let name_label = SharedString::from(format!("{}名称", self.kind.label()));
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(name_label.clone()),
                    )
                    .child(
                        Input::new(&self.name)
                            .id("new-name")
                            .aria_label(name_label)
                            .prefix(
                                Icon::new(self.kind.icon())
                                    .size_4()
                                    .text_color(theme.muted_foreground),
                            )
                            .when(self.error.is_some(), |input| {
                                input.border_color(theme.danger)
                            }),
                    )
                    .when_some(self.error, |field, error| {
                        field.child(
                            div()
                                .id("form-error")
                                .test_support()
                                .role(Role::Alert)
                                .aria_label(error)
                                .text_sm()
                                .text_color(theme.danger)
                                .child(error),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().font_weight(FontWeight::MEDIUM).child("说明"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("选填"),
                            ),
                    )
                    .child(
                        Input::new(&self.description)
                            .id("new-description")
                            .aria_label("说明"),
                    ),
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
            .on_click(cx.listener(move |_, _, window, cx| {
                let owner = cx.weak_entity();
                let form = cx.new(|cx| CreateForm::new(owner, kind, window, cx));
                let initial_focus = Cell::new(true);
                window.open_dialog(cx, move |dialog, window, cx| {
                    if initial_focus.replace(false) {
                        form.read(cx).name.focus_handle(cx).focus(window, cx);
                    }
                    let confirm = form.clone();
                    let submit = form.clone();
                    dialog
                        .centered()
                        .w(px(440.))
                        .overlay_closable(false)
                        .title(kind.create_label())
                        .child(form.clone())
                        .on_ok(move |_, window, cx| {
                            confirm.update(cx, |form, cx| form.submit(window, cx))
                        })
                        .footer(
                            DialogFooter::new()
                                .child(
                                    Button::new("cancel-create")
                                        .outline()
                                        .min_w(px(72.))
                                        .label("取消")
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    Button::new("confirm-create")
                                        .primary()
                                        .min_w(px(72.))
                                        .label("创建")
                                        .on_click(move |_, window, cx| {
                                            if submit.update(cx, |form, cx| form.submit(window, cx))
                                            {
                                                window.close_dialog(cx);
                                            }
                                        }),
                                ),
                        )
                });
            }))
    }
}
