use crate::settings_panel::SettingsView;
use gpui_kit::{
    Entity,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable, TitleBar,
        button::{Button, ButtonVariants},
        sheet::Sheet,
        WindowExt,
    },
    *,
};

#[derive(IntoElement)]
pub struct AppTitleBar {
    settings: Entity<SettingsView>,
}

impl AppTitleBar {
    pub fn new(settings: Entity<SettingsView>) -> Self {
        Self { settings }
    }
}

impl RenderOnce for AppTitleBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let settings = self.settings;

        TitleBar::new()
            .child(
                div()
                    .id("app-icon")
                    .pr(px(8.))
                    .text_color(cx.theme().foreground)
                    .child(Icon::new(IconName::PawPrint).small()),
            )
            .child(
                Button::new("app-settings")
                    .icon(IconName::Settings)
                    .ghost()
                    .compact()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        let settings = settings.clone();
                        window.open_sheet(cx, move |sheet: Sheet, _, cx| {
                            let title = settings.read(cx).title();
                            sheet
                                .title(title)
                                .size(px(388.))
                                .on_close(|_, window, cx| window.close_sheet(cx))
                                .child(settings.clone())
                        });
                    }),
            )
    }
}
