use crate::datatable_view::AnimalStateHandle;
use gpui_kit::{
    Hsla, SharedString,
    component::{
        ActiveTheme, IndexPath, StyledExt, Theme, ThemeMode,
        checkbox::Checkbox,
        combobox::{Combobox, ComboboxEvent, ComboboxState},
        h_flex,
        searchable_list::SearchableVec,
        slider::{Slider, SliderEvent, SliderState},
        v_flex,
    },
    *,
};
use serde_json::Value;

type ComboState = Entity<ComboboxState<SearchableVec<SharedString>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Zh,
    En,
}

#[derive(Clone)]
struct Strings {
    settings: String,
    general: String,
    filter: String,
    theme: String,
    theme_system: String,
    theme_light: String,
    theme_dark: String,
    language: String,
    language_zh: String,
    language_en: String,
    gender: String,
    gender_male: String,
    gender_female: String,
    age: String,
    age_young: String,
    age_adult: String,
    age_old: String,
    radius: String,
    fitness: String,
    interval: String,
}

fn system_language() -> Language {
    match sys_locale::get_locale() {
        Some(locale) if locale.to_lowercase().starts_with("zh") => Language::Zh,
        _ => Language::En,
    }
}

fn load_strings(language: Language) -> Strings {
    let file = match language {
        Language::Zh => "zh-CN.json",
        Language::En => "en-US.json",
    };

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

    let get = |key: &str, zh: &str, en: &str| -> String {
        json.as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| match language {
                Language::Zh => zh.to_string(),
                Language::En => en.to_string(),
            })
    };

    Strings {
        settings: get("settings", "设置", "Settings"),
        general: get("general", "通用设置", "General"),
        filter: get("filter", "过滤设置", "Filter"),
        theme: get("theme", "主题", "Theme"),
        theme_system: get("theme_system", "跟随系统", "Follow system"),
        theme_light: get("theme_light", "浅色", "Light"),
        theme_dark: get("theme_dark", "深色", "Dark"),
        language: get("language", "语言", "Language"),
        language_zh: get("language_zh", "中文", "Chinese"),
        language_en: get("language_en", "英文", "English"),
        gender: get("gender", "性别", "Gender"),
        gender_male: get("gender_male", "雄性", "Male"),
        gender_female: get("gender_female", "雌性", "Female"),
        age: get("age", "成长期", "Age"),
        age_young: get("age_young", "幼年", "Young"),
        age_adult: get("age_adult", "成年", "Adult"),
        age_old: get("age_old", "老年", "Old"),
        radius: get("radius", "显示半径", "Display radius"),
        fitness: get("fitness", "健康值", "Fitness"),
        interval: get("interval", "采集间隔", "Capture interval"),
    }
}

fn shared(values: &[String]) -> Vec<SharedString> {
    values.iter().cloned().map(SharedString::from).collect()
}

fn theme_options(strings: &Strings) -> Vec<SharedString> {
    shared(&[
        strings.theme_system.clone(),
        strings.theme_light.clone(),
        strings.theme_dark.clone(),
    ])
}

fn language_options(strings: &Strings) -> Vec<SharedString> {
    shared(&[strings.language_zh.clone(), strings.language_en.clone()])
}

fn age_options(strings: &Strings) -> Vec<SharedString> {
    shared(&[
        strings.age_young.clone(),
        strings.age_adult.clone(),
        strings.age_old.clone(),
    ])
}

fn update_items(state: &ComboState, items: Vec<SharedString>, window: &mut Window, cx: &mut App) {
    let selected: Vec<IndexPath> = state
        .read(cx)
        .selection()
        .iter()
        .map(|(index, _)| *index)
        .collect();

    state.update(cx, |state, cx| {
        state.set_items(SearchableVec::new(items), window, cx);
        state.set_selected_indices(selected, window, cx);
    });
}

pub struct SettingsView {
    details: AnimalStateHandle,
    language: Language,
    strings: Strings,
    theme: ComboState,
    language_combo: ComboState,
    age: ComboState,
    male: bool,
    female: bool,
    radius: Entity<SliderState>,
    radius_value: f32,
    fitness: Entity<SliderState>,
    fitness_range: (f32, f32),
    interval: Entity<SliderState>,
    interval_ms: u32,
}

impl SettingsView {
    pub fn new(details: AnimalStateHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let language = system_language();
        let strings = load_strings(language);
        let language_index = match language {
            Language::Zh => 0,
            Language::En => 1,
        };

        let theme = cx.new(|cx| {
            ComboboxState::new(
                SearchableVec::new(theme_options(&strings)),
                vec![IndexPath::new(0)],
                window,
                cx,
            )
            .searchable(true)
        });
        let language_combo = cx.new(|cx| {
            ComboboxState::new(
                SearchableVec::new(language_options(&strings)),
                vec![IndexPath::new(language_index)],
                window,
                cx,
            )
            .searchable(true)
        });
        let age = cx.new(|cx| {
            ComboboxState::new(
                SearchableVec::new(age_options(&strings)),
                vec![IndexPath::new(0), IndexPath::new(1), IndexPath::new(2)],
                window,
                cx,
            )
            .searchable(true)
            .multiple(true)
        });

        let radius = cx.new(|_| {
            SliderState::new()
                .min(400.)
                .max(800.)
                .step(50.)
                .default_value(400.)
        });
        let fitness = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .step(5.)
                .max(100.)
                .default_value((0_f32, 50_f32))
        });
        // 采集间隔：外部只读采集的周期。
        let interval_ms = crate::collector::read_interval_ms();
        let interval = cx.new(|_| {
            SliderState::new()
                .min(100.)
                .max(5000.)
                .default_value(interval_ms as f32)
        });

        cx.subscribe_in(&theme, window, |this, _, event, window, cx| {
            let values = match event {
                ComboboxEvent::Change(values) | ComboboxEvent::Confirm(values) => values,
            };
            let options = theme_options(&this.strings);
            let Some(value) = values.first() else {
                return;
            };

            if value == options.first().unwrap() {
                Theme::sync_system_appearance(Some(window), cx);
            } else if value == options.get(1).unwrap() {
                Theme::change(ThemeMode::Light, Some(window), cx);
            } else if value == options.get(2).unwrap() {
                Theme::change(ThemeMode::Dark, Some(window), cx);
            }
        })
        .detach();

        cx.subscribe_in(&language_combo, window, |this, _, event, window, cx| {
            let values = match event {
                ComboboxEvent::Change(values) | ComboboxEvent::Confirm(values) => values,
            };
            let options = language_options(&this.strings);
            let Some(value) = values.first() else {
                return;
            };

            let next = if value == options.first().unwrap() {
                Language::Zh
            } else if value == options.get(1).unwrap() {
                Language::En
            } else {
                return;
            };
            if next == this.language {
                return;
            }

            this.language = next;
            this.strings = load_strings(next);
            update_items(&this.theme, theme_options(&this.strings), window, cx);
            update_items(&this.language_combo, language_options(&this.strings), window, cx);
            update_items(&this.age, age_options(&this.strings), window, cx);
            cx.notify();
        })
        .detach();

        cx.subscribe_in(&age, window, |this, _, event, _, cx| {
            let values = match event {
                ComboboxEvent::Change(values) | ComboboxEvent::Confirm(values) => values,
            };
            let options = age_options(&this.strings);
            let stages = options
                .iter()
                .enumerate()
                .filter(|(_, option)| values.contains(*option))
                .map(|(index, _)| index)
                .collect();

            this.details.set_stage_filter(stages, cx);
            cx.notify();
        })
        .detach();

        cx.subscribe_in(&radius, window, |this, _, event: &SliderEvent, _, cx| {
            let value = match event {
                SliderEvent::Change(value) | SliderEvent::Release(value) => value,
            };
            this.radius_value = value.end();
            this.details.set_radius_filter(value.end() as u32, cx);
            cx.notify();
        })
        .detach();

        cx.subscribe_in(&fitness, window, |this, _, event: &SliderEvent, _, cx| {
            let value = match event {
                SliderEvent::Change(value) | SliderEvent::Release(value) => value,
            };
            let min = value.start().max(0.);
            let max = value.end().min(100.);
            let max = if max >= 98. { 100. } else { max };

            this.fitness_range = (min, max);
            this.details
                .set_fitness_filter(min as u32, max as u32, cx);
            cx.notify();
        })
        .detach();

        cx.subscribe_in(&interval, window, |this, _, event: &SliderEvent, _, cx| {
            let value = match event {
                SliderEvent::Change(value) | SliderEvent::Release(value) => value,
            };
            let ms = value.end().round() as u32;
            this.interval_ms = ms;
            crate::collector::write_interval_ms(ms);
            cx.notify();
        })
        .detach();

        Theme::sync_system_appearance(Some(window), cx);

        Self {
            details,
            language,
            strings,
            theme,
            language_combo,
            age,
            male: true,
            female: false,
            radius,
            radius_value: 400.,
            fitness,
            fitness_range: (0., 50.),
            interval,
            interval_ms,
        }
    }

    pub fn title(&self) -> String {
        self.strings.settings.clone()
    }
}

const LABEL_WIDTH: f32 = 76.;
const VALUE_TEXT_WIDTH: f32 = 72.;
const VALUE_CONTROL_WIDTH: f32 = 200.;
const ROW_HEIGHT: f32 = 48.;
const ROW_PADDING: f32 = 16.;

fn divider(border: Hsla) -> impl IntoElement {
    div()
        .w_full()
        .px(px(ROW_PADDING))
        .child(div().w_full().h(px(1.)).bg(border))
}

fn row(label: impl IntoElement, value: impl IntoElement) -> impl IntoElement {
    h_flex()
        .w_full()
        .h(px(ROW_HEIGHT))
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .px(px(ROW_PADDING))
        .text_sm()
        .child(div().w(px(LABEL_WIDTH)).flex_shrink_0().child(label))
        .child(
            div()
                .w(px(VALUE_CONTROL_WIDTH))
                .flex_shrink_0()
                .flex()
                .justify_end()
                .child(value),
        )
}

fn slider_row(
    label: impl IntoElement,
    state: &Entity<SliderState>,
    value: impl IntoElement,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .h(px(ROW_HEIGHT))
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .px(px(ROW_PADDING))
        .text_sm()
        .child(div().w(px(LABEL_WIDTH)).flex_shrink_0().child(label))
        .child(
            div()
                .w(px(VALUE_CONTROL_WIDTH))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .child(Slider::new(state).horizontal()),
                )
                .child(
                    div()
                        .w(px(VALUE_TEXT_WIDTH))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .text_right()
                        .child(value),
                ),
        )
}

fn section(title: String, content: impl IntoElement, cx: &App) -> impl IntoElement {
    v_flex()
        .w_full()
        .gap(px(8.))
        .child(div().text_sm().font_medium().child(title))
        .child(
            div()
                .w_full()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(px(8.))
                .child(content),
        )
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let strings = &self.strings;
        let border = cx.theme().border;

        v_flex()
            .w_full()
            .gap(px(24.))
            .py(px(4.))
            .child(section(
                strings.general.clone(),
                v_flex()
                    .w_full()
                    .child(row(
                        strings.theme.clone(),
                        Combobox::new(&self.theme).appearance(true),
                    ))
                    .child(divider(border))
                    .child(row(
                        strings.language.clone(),
                        Combobox::new(&self.language_combo).appearance(true),
                    ))
                    .child(divider(border))
                    .child(slider_row(
                        strings.interval.clone(),
                        &self.interval,
                        format!("{} ms", self.interval_ms),
                    )),
                cx,
            ))
            .child(section(
                strings.filter.clone(),
                v_flex()
                    .w_full()
                    .child(row(
                        strings.gender.clone(),
                        h_flex()
                            .gap(px(12.))
                            .child(
                                Checkbox::new("gender-male")
                                    .label(strings.gender_male.clone())
                                    .checked(self.male)
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        this.male = *checked;
                                        this.details.set_gender_filter(this.male, this.female, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("gender-female")
                                    .label(strings.gender_female.clone())
                                    .checked(self.female)
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        this.female = *checked;
                                        this.details.set_gender_filter(this.male, this.female, cx);
                                        cx.notify();
                                    })),
                            ),
                    ))
                    .child(divider(border))
                    .child(row(
                        strings.age.clone(),
                        Combobox::new(&self.age)
                            .appearance(true)
                            .placeholder(""),
                    ))
                    .child(divider(border))
                    .child(slider_row(
                        strings.radius.clone(),
                        &self.radius,
                        format!("0–{} m", self.radius_value as i32),
                    ))
                    .child(divider(border))
                    .child(slider_row(
                        strings.fitness.clone(),
                        &self.fitness,
                        format!(
                            "{}–{}%",
                            self.fitness_range.0 as i32, self.fitness_range.1 as i32
                        ),
                    )),
                cx,
            ))
    }
}
