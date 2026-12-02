use crate::datatable_view::AnimalStateHandle;
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable,
        button::{Button, ButtonVariants},
    },
    *,
};

#[derive(IntoElement)]
pub struct Toolbar {
    details: AnimalStateHandle,
}

impl Toolbar {
    pub fn new(details: AnimalStateHandle) -> Self {
        Self { details }
    }
}

impl RenderOnce for Toolbar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let checked_count = self.details.checked_count(cx);
        let status = if checked_count == 0 {
            "未选择".to_string()
        } else {
            format!("已选择{}项目", checked_count)
        };
        let mark_label = if checked_count > 0 && self.details.all_checked_are_marked(cx) {
            "取消标记"
        } else {
            "批量标记"
        };

        let mark_details = self.details.clone();
        let clear_details = self.details.clone();

        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(px(8.))
            .px_4()
            .py_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::ListChecks).small())
                    .child("操作")
                    .child(
                        div()
                            .ml_2()
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(cx.theme().muted)
                            .text_color(cx.theme().muted_foreground)
                            .text_xs()
                            .child(status),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("batch-mark")
                            .label(mark_label)
                            .ghost()
                            .disabled(checked_count == 0)
                            .on_click(move |_, _, cx| {
                                let marked = !mark_details.all_checked_are_marked(cx);
                                mark_details.mark_checked(marked, cx);
                            }),
                    )
                    .child(
                        Button::new("clear-checked")
                            .label("取消勾选")
                            .ghost()
                            .disabled(checked_count == 0)
                            .on_click(move |_, _, cx| clear_details.clear_checked(cx)),
                    ),
            )
    }
}
