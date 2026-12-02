use crate::{collector, datatable_view::AnimalStateHandle};
use gpui_kit::{
    component::{ActiveTheme, h_flex},
    *,
};
use serde_json::Value;

/// 状态栏拆成两块，分别放在左右 panel 底部，拼成视觉上的一条：
/// - StatusBarLeft：连接指示灯，留在窗口最左下角
/// - StatusBarRight：三段统计，从 datatable 左边缘开始
/// 均为无状态 RenderOnce，跟随父视图重绘实时取值。

#[derive(IntoElement)]
pub struct StatusBarLeft;

#[derive(IntoElement)]
pub struct StatusBarRight {
    details: AnimalStateHandle,
}

impl StatusBarRight {
    pub fn new(details: AnimalStateHandle) -> Self {
        Self { details }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Zh,
    En,
}

fn system_lang() -> Lang {
    match sys_locale::get_locale() {
        Some(locale) if locale.starts_with("zh") => Lang::Zh,
        _ => Lang::En,
    }
}

/// 加载文案：0=游戏未连接 1=游戏已连接 2=已加载 3=符合 4=已标记。
fn load_labels() -> [String; 5] {
    let zh = system_lang() == Lang::Zh;
    let mut labels = [
        if zh { "游戏未连接".to_string() } else { "Game not connected".to_string() },
        if zh { "游戏已连接".to_string() } else { "Game connected".to_string() },
        if zh { "已加载".to_string() } else { "Loaded".to_string() },
        if zh { "符合".to_string() } else { "Matched".to_string() },
        if zh { "已标记".to_string() } else { "Marked".to_string() },
    ];
    let file = if zh { "zh-CN.json" } else { "en-US.json" };
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("language").join(file));
        }
    }
    if let Ok(dir) = std::env::current_dir() {
        paths.push(dir.join("language").join(file));
    }
    let json = paths
        .into_iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(value) = json {
        let get = |key: &str| -> Option<String> {
            value.get(key).and_then(Value::as_str).map(str::to_string)
        };
        if let Some(s) = get("game_not_connected") { labels[0] = s; }
        if let Some(s) = get("game_connected") { labels[1] = s; }
        if let Some(s) = get("status_loaded") { labels[2] = s; }
        if let Some(s) = get("status_matched") { labels[3] = s; }
        if let Some(s) = get("status_marked") { labels[4] = s; }
    }
    labels
}

impl RenderOnce for StatusBarLeft {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let border = cx.theme().border;
        let connected = collector::connected();
        let labels = load_labels();
        let (light_color, conn_label) = if connected {
            (cx.theme().green, labels[1].clone())
        } else {
            (cx.theme().red, labels[0].clone())
        };

        div()
            .w_full()
            .h(px(24.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px(px(10.))
            .border_t_1()
            .border_color(border)
            .bg(cx.theme().background)
            .text_xs()
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(8.))
                            .h(px(8.))
                            .rounded_full()
                            .bg(light_color),
                    )
                    .child(div().child(conn_label)),
            )
    }
}

impl RenderOnce for StatusBarRight {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let border = cx.theme().border;
        let labels = load_labels();
        let loaded = self.details.loaded_count(cx);
        let matched = self.details.matched_count(cx);
        let marked = self.details.marked_count(cx);

        div()
            .w_full()
            .h(px(24.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px_3() // 与 datatable 的 .px_3() 左对齐
            .border_t_1()
            .border_color(border)
            .bg(cx.theme().background)
            .text_xs()
            .child(
                h_flex()
                    .items_center()
                    .gap(px(20.))
                    .child(format!("{} {} 只", labels[2], loaded))
                    .child(format!("{} {} 只", labels[3], matched))
                    .child(format!("{} {} 只", labels[4], marked)),
            )
    }
}
