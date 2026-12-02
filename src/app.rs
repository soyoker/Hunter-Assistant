use crate::{
    datatable_view::{AnimalStateHandle, DataTableView},
    settings_panel::SettingsView,
    sidebar::SidebarView,
    statusbar::{StatusBarLeft, StatusBarRight},
    titlebar::AppTitleBar,
    toolbar::Toolbar,
};
use gpui_kit::{
    component::{
        ActiveTheme,
        resizable::{h_resizable, resizable_panel},
    },
    *,
};
use std::time::Duration;

pub struct AppView {
    settings: Entity<SettingsView>,
    details: AnimalStateHandle,
    table: Entity<DataTableView>,
    _details_subscription: Subscription,
    /// 持有刷新任务；drop 时自动取消
    _refresh_task: Task<()>,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let details = AnimalStateHandle::new(cx);
        let settings = cx.new(|cx| SettingsView::new(details.clone(), window, cx));
        let table = cx.new(|cx| DataTableView::new(details.clone(), window, cx));
        let details_subscription = cx.observe(details.entity(), |this: &mut AppView, _, cx| {
            this.table.update(cx, |table, cx| table.refresh(cx));
            cx.notify();
        });

        // 定时刷新循环。关键点：`controller::refresh()` 里有大量同步阻塞的管道 RPC
        // （星级补全、建/撤标记、回收、RESET，用 read_line 死等游戏线程回包）。
        // 若直接放在 cx.spawn 里，它就跑在主线程，游戏线程一忙就占住主线程，
        // 表现为取消标记时界面几乎点不动。所以采集放到 background_spawn，
        // 只在把结果写回 UI 时回到主线程。
        let refresh_task = cx.spawn(async move |this, cx| loop {
            cx.background_spawn(async {
                crate::controller::refresh();
            })
            .await;
            let _ = this.update(cx, |this, cx| this.details.reload(cx));
            let interval = crate::collector::read_interval_ms();
            cx.background_executor()
                .timer(Duration::from_millis(interval as u64))
                .await;
        });

        Self {
            settings,
            details,
            table,
            _details_subscription: details_subscription,
            _refresh_task: refresh_task,
        }
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .child(AppTitleBar::new(self.settings.clone()))
            .child(
                div().flex_1().min_h(px(0.)).child(
                    h_resizable("main-layout")
                        .child(
                            resizable_panel()
                                .size(px(200.))
                                .size_range(px(180.)..px(240.))
                                .fixed()
                                .child(
                                    div()
                                        .size_full()
                                        .flex()
                                        .flex_col()
                                        .child(div().flex_1().min_h(px(0.)).child(SidebarView::new(self.details.clone())))
                                        .child(StatusBarLeft),
                                ),
                        )
                        .child(
                            resizable_panel().child(
                                div()
                                    .size_full()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .px_3()
                                            .pt_2()
                                            .pb_2()
                                            .child(Toolbar::new(self.details.clone())),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_h(px(0.))
                                            .px_3()
                                            .mb_3()
                                            .child(self.table.clone()),
                                    )
                                    .child(StatusBarRight::new(self.details.clone())),
                            ),
                        ),
                ),
            )
    }
}
