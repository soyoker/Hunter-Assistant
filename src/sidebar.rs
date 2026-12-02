use crate::datatable_view::AnimalStateHandle;
use gpui_kit::{
    component::sidebar::{Sidebar, SidebarCollapsible, SidebarMenu, SidebarMenuItem},
    *,
};
use serde_json::Value;

/// 左侧物种列表：顶部「全部动物」，下面每个已加载物种 + 计数。
/// 使用 gpui-component 原生 Sidebar（自带主题、选中态、滚动）。
#[derive(IntoElement)]
pub struct SidebarView {
    details: AnimalStateHandle,
}

impl SidebarView {
    pub fn new(details: AnimalStateHandle) -> Self {
        Self { details }
    }
}

fn all_animals_label() -> String {
    let zh = matches!(sys_locale::get_locale(), Some(locale) if locale.starts_with("zh"));
    let mut label = if zh { "全部动物".to_string() } else { "All animals".to_string() };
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
    if let Some(value) = paths
        .into_iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    {
        if let Some(s) = value.get("all_animals").and_then(Value::as_str) {
            label = s.to_string();
        }
    }
    label
}

impl RenderOnce for SidebarView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let species = self.details.species_list(cx);
        let all_count = self.details.loaded_count(cx);
        let current = self.details.species_filter(cx);

        let mut items: Vec<SidebarMenuItem> = Vec::with_capacity(species.len() + 1);
        {
            let details = self.details.clone();
            items.push(
                SidebarMenuItem::new(all_animals_label())

                    .active(current.is_none())
                    .suffix(move |_, _| div().text_xs().child(all_count.to_string()))
                    .on_click(move |_, _, cx| details.set_species_filter(None, cx)),
            );
        }
        for (ix, item) in species.into_iter().enumerate() {
            let count = item.count.to_string();
            let details = self.details.clone();
            items.push(
                SidebarMenuItem::new(item.name.to_string())
                    .active(current == Some(ix))
                    .suffix(move |_, _| div().text_xs().child(count.clone()))
                    .on_click(move |_, _, cx| details.set_species_filter(Some(ix), cx)),
            );
        }

        Sidebar::new("species-sidebar")
            .collapsible(SidebarCollapsible::None)
            .w_full()
            .child(SidebarMenu::new().children(items))
    }
}
