use crate::{animalfilter::AnimalFilter, data::{self, Animal}};
use gpui_kit::{
    component::{
        ActiveTheme, Sizable,
        checkbox::Checkbox,
        menu::{PopupMenu, PopupMenuItem},
        progress::Progress,
        table::{Column, ColumnSort, DataTable, TableDelegate, TableState},
    },
    *,
};

#[derive(Clone, Copy)]
enum SortKey {
    Fitness,
    Stage,
    Trophies,
    Distance,
    Marked,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SortValue {
    Fitness(u32),
    Stage(u8),
    Trophies(u8),
    Distance(u32),
    Marked(bool),
}

pub struct AnimalState {
    all: Vec<Animal>,
    order: Vec<usize>,
    species: Vec<data::Species>,
    filter: AnimalFilter,
    sort: Option<(SortKey, ColumnSort)>,
}

impl AnimalState {
    fn new() -> Self {
        let species = data::species();

        let mut state = Self {
            all: data::animals(),
            order: Vec::new(),
            species,
            filter: AnimalFilter::default(),
            // 默认按距离升序（近的在前）
            sort: Some((SortKey::Distance, ColumnSort::Ascending)),
        };
        state.rebuild();
        state
    }

    /// 从游戏重新读数据；按稳定 id 保留用户勾选状态。
    /// 已标记状态以采集结果为准（标记由游戏侧的 marker 决定），不在此保留。
    fn reload(&mut self) {
        use std::collections::HashMap;
        let checked: HashMap<i64, bool> =
            self.all.iter().map(|a| (a.id, a.checked)).collect();

        let mut all = data::animals();
        for a in &mut all {
            if let Some(&flag) = checked.get(&a.id) {
                a.checked = flag;
            }
        }
        self.species = data::species();
        self.all = all;
        self.rebuild();
    }

    fn checked_ids(&self) -> Vec<i64> {
        self.all
            .iter()
            .filter(|a| a.checked)
            .map(|a| a.id)
            .collect()
    }

    fn len(&self) -> usize {
        self.order.len()
    }

    fn animal(&self, row_ix: usize) -> Animal {
        self.all[self.order[row_ix]]
    }

    fn species_name(&self, row_ix: usize) -> SharedString {
        SharedString::from(self.species[self.animal(row_ix).species].name.clone())
    }

    fn checked_count(&self) -> usize {
        self.all.iter().filter(|animal| animal.checked).count()
    }

    fn visible_checked_count(&self) -> usize {
        self.order
            .iter()
            .filter(|&&index| self.all[index].checked)
            .count()
    }

    fn all_checked_are_marked(&self) -> bool {
        let checked: Vec<_> = self.all.iter().filter(|animal| animal.checked).collect();
        !checked.is_empty() && checked.iter().all(|animal| animal.marked)
    }

    fn toggle_checked(&mut self, row_ix: usize) {
        if let Some(&index) = self.order.get(row_ix) {
            self.all[index].checked = !self.all[index].checked;
        }
    }

    fn set_all_checked(&mut self, checked: bool) {
        for &index in &self.order {
            self.all[index].checked = checked;
        }
    }

    fn mark_checked(&mut self, marked: bool) {
        for animal in &mut self.all {
            if animal.checked {
                animal.marked = marked;
            }
        }
    }

    fn clear_checked(&mut self) {
        for animal in &mut self.all {
            animal.checked = false;
        }
    }

    fn is_marked(&self, row_ix: usize) -> bool {
        self.animal(row_ix).marked
    }

    fn set_row_marked(&mut self, row_ix: usize, marked: bool) {
        if let Some(&index) = self.order.get(row_ix) {
            self.all[index].marked = marked;
        }
    }

    fn sort(&mut self, key: SortKey, sort: ColumnSort) {
        self.sort = match sort {
            ColumnSort::Default => None,
            sort => Some((key, sort)),
        };
        self.rebuild();
    }

    fn set_gender_filter(&mut self, male: bool, female: bool) {
        self.filter.male = male;
        self.filter.female = female;
        self.rebuild();
    }

    fn set_stage_filter(&mut self, stages: Vec<usize>) {
        self.filter.stages = [false; 3];
        for stage in stages {
            if let Some(selected) = self.filter.stages.get_mut(stage) {
                *selected = true;
            }
        }
        if !self.filter.stages.iter().any(|selected| *selected) {
            self.filter.stages = [true; 3];
        }
        self.rebuild();
    }

    fn set_fitness_filter(&mut self, min: u32, max: u32) {
        self.filter.fitness_min = min.min(100);
        self.filter.fitness_max = max.min(100);
        self.rebuild();
    }

    fn set_radius_filter(&mut self, radius_m: u32) {
        self.filter.radius_m = radius_m;
        self.rebuild();
    }

    fn set_species_filter(&mut self, species: Option<usize>) {
        self.filter.species = species;
        self.rebuild();
    }

    fn matches(&self, animal: &Animal) -> bool {
        // 物种筛选（侧边栏点击）
        if let Some(species) = self.filter.species {
            if animal.species != species {
                return false;
            }
        }
        // 显示半径：只显示距离内的动物
        if animal.distance > self.filter.radius_m {
            return false;
        }
        if (animal.fitness as u32) < self.filter.fitness_min
            || (animal.fitness as u32) > self.filter.fitness_max
        {
            return false;
        }

        if self.filter.male || self.filter.female {
            let gender_matches = (self.filter.male && animal.gender == data::Gender::Male)
                || (self.filter.female && animal.gender == data::Gender::Female);
            if !gender_matches {
                return false;
            }
        }

        if self.filter.stages.iter().any(|selected| *selected)
            && !self.filter.stages[Self::stage_index(animal.stage)]
        {
            return false;
        }

        true
    }

    fn rebuild(&mut self) {
        let mut order: Vec<usize> = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, animal)| self.matches(animal))
            .map(|(index, _)| index)
            .collect();

        if let Some((key, sort)) = self.sort {
            match sort {
                ColumnSort::Ascending => {
                    order.sort_by_key(|&index| Self::sort_value(&self.all[index], key));
                }
                ColumnSort::Descending => {
                    order.sort_by_key(|&index| {
                        std::cmp::Reverse(Self::sort_value(&self.all[index], key))
                    });
                }
                ColumnSort::Default => {}
            }
        }

        self.order = order;
    }

    fn sort_value(animal: &Animal, key: SortKey) -> SortValue {
        match key {
            SortKey::Fitness => SortValue::Fitness((animal.fitness * 10.0) as u32),
            SortKey::Stage => SortValue::Stage(animal.stage as u8),
            SortKey::Trophies => SortValue::Trophies(animal.trophies),
            SortKey::Distance => SortValue::Distance(animal.distance),
            SortKey::Marked => SortValue::Marked(animal.marked),
        }
    }

    fn stage_index(stage: data::Stage) -> usize {
        match stage {
            data::Stage::Young => 0,
            data::Stage::Adult => 1,
            data::Stage::Old => 2,
        }
    }
}

#[derive(Clone)]
pub struct AnimalStateHandle {
    entity: Entity<AnimalState>,
}

impl AnimalStateHandle {
    pub fn new(cx: &mut App) -> Self {
        Self {
            entity: cx.new(|_| AnimalState::new()),
        }
    }

    pub fn entity(&self) -> &Entity<AnimalState> {
        &self.entity
    }

    /// 重新读共享内存并通知界面刷新。
    pub fn reload(&self, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.reload();
            cx.notify();
        });
    }

    pub fn checked_count(&self, cx: &App) -> usize {
        self.entity.read(cx).checked_count()
    }

    pub fn visible_checked_count(&self, cx: &App) -> usize {
        self.entity.read(cx).visible_checked_count()
    }

    pub fn total_count(&self, cx: &App) -> usize {
        self.entity.read(cx).len()
    }

    /// 已加载的动物总数（过滤前，状态栏中间用）。
    pub fn loaded_count(&self, cx: &App) -> usize {
        self.entity.read(cx).all.len()
    }

    /// 过滤后符合当前筛选条件的动物数（状态栏中间用）。
    pub fn matched_count(&self, cx: &App) -> usize {
        self.entity.read(cx).order.len()
    }

    /// 所有已加载物种及每种植物的数量（侧边栏用）。
    pub fn species_list(&self, cx: &App) -> Vec<data::Species> {
        self.entity.read(cx).species.clone()
    }

    pub fn all_checked_are_marked(&self, cx: &App) -> bool {
        self.entity.read(cx).all_checked_are_marked()
    }

    pub fn toggle_checked(&self, row_ix: usize, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.toggle_checked(row_ix);
            cx.notify();
        });
    }

    pub fn set_all_checked(&self, checked: bool, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_all_checked(checked);
            cx.notify();
        });
    }

    /// 批量标记 / 取消标记：把勾选的动物交给采集线程，由执行器在游戏里建/撤标记。
    pub fn mark_checked(&self, marked: bool, cx: &mut App) {
        let ids = self.entity.read(cx).checked_ids();
        crate::controller::set_marked(&ids, marked);
        self.entity.update(cx, |state, cx| {
            state.mark_checked(marked);
            cx.notify();
        });
    }

    /// 已标记的动物数（状态栏用）。
    pub fn marked_count(&self, cx: &App) -> usize {
        self.entity.read(cx).all.iter().filter(|a| a.marked).count()
    }

    pub fn clear_checked(&self, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.clear_checked();
            cx.notify();
        });
    }

    pub fn set_gender_filter(&self, male: bool, female: bool, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_gender_filter(male, female);
            cx.notify();
        });
    }

    pub fn set_stage_filter(&self, stages: Vec<usize>, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_stage_filter(stages);
            cx.notify();
        });
    }

    pub fn set_fitness_filter(&self, min: u32, max: u32, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_fitness_filter(min, max);
            cx.notify();
        });
    }

    pub fn set_radius_filter(&self, radius_m: u32, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_radius_filter(radius_m);
            cx.notify();
        });
    }

    /// 设置物种筛选；None = 全部动物（侧边栏点击用）。
    pub fn set_species_filter(&self, species: Option<usize>, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.set_species_filter(species);
            cx.notify();
        });
    }

    /// 当前选中的物种索引；None = 全部动物。
    pub fn species_filter(&self, cx: &App) -> Option<usize> {
        self.entity.read(cx).filter.species
    }

    fn is_marked(&self, row_ix: usize, cx: &App) -> bool {
        self.entity.read(cx).is_marked(row_ix)
    }

    /// 单行标记 / 取消标记（右键菜单）。与 mark_checked 一样，必须先下发到
    /// 采集线程由执行器在游戏里建/撤标记，否则只是改了本地显示，下一轮刷新就被覆盖。
    fn set_row_marked(&self, row_ix: usize, marked: bool, cx: &mut App) {
        let id = self.entity.read(cx).animal(row_ix).id;
        crate::controller::set_marked(&[id], marked);
        self.entity.update(cx, |state, cx| {
            state.set_row_marked(row_ix, marked);
            cx.notify();
        });
    }

    fn sort(&self, key: SortKey, sort: ColumnSort, cx: &mut App) {
        self.entity.update(cx, |state, cx| {
            state.sort(key, sort);
            cx.notify();
        });
    }
}

struct AnimalDelegate {
    details: AnimalStateHandle,
}

impl AnimalDelegate {
    fn checkbox_cell(checkbox: Checkbox) -> impl IntoElement {
        div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .child(checkbox.label(""))
    }
}

impl TableDelegate for AnimalDelegate {
    fn columns_count(&self, _: &App) -> usize {
        9
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.details.total_count(cx)
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("checked", "")
                .width(px(40.))
                .text_center()
                .selectable(false)
                .resizable(false)
                .movable(false),
            1 => Column::new("animal", "动物").width(px(112.)).text_center(),
            2 => Column::new("gender", "性别").width(px(52.)).text_center(),
            3 => Column::new("age", "年龄").width(px(68.)).text_center(),
            4 => Column::new("fitness", "健康度")
                .width(px(120.))
                .text_center()
                .sortable(),
            5 => Column::new("stage", "成长期")
                .width(px(68.))
                .text_center()
                .sortable(),
            6 => Column::new("trophies", "奖杯")
                .width(px(88.))
                .text_center()
                .sortable(),
            7 => Column::new("distance", "距离")
                .width(px(80.))
                .text_center()
                .sortable(),
            8 => Column::new("marked", "标记状态")
                .width(px(80.))
                .text_center()
                .sortable(),
            _ => unreachable!("invalid column index: {col_ix}"),
        }
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let key = match col_ix {
            4 => SortKey::Fitness,
            5 => SortKey::Stage,
            6 => SortKey::Trophies,
            7 => SortKey::Distance,
            8 => SortKey::Marked,
            _ => return,
        };

        self.details.sort(key, sort, cx);
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let marked = self.details.is_marked(row_ix, cx);
        let label = if marked { "取消标记" } else { "标记" };
        let details = self.details.clone();

        menu.item(
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                details.set_row_marked(row_ix, !marked, cx);
            }),
        )
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if col_ix == 0 {
            let checked_count = self.details.visible_checked_count(cx);
            let total = self.details.total_count(cx);
            let details = self.details.clone();

            let checkbox = Checkbox::new("select-all")
                .checked(total > 0 && checked_count == total)
                .indeterminate(checked_count > 0 && checked_count < total)
                .on_change(move |checked, _, cx| details.set_all_checked(*checked, cx))
                .accessibility_label("全选");

            return Self::checkbox_cell(checkbox).into_any_element();
        }

        div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .child(self.column(col_ix, cx).name)
            .into_any_element()
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let state = self.details.entity.read(cx);
        let animal = state.animal(row_ix);

        match col_ix {
            0 => {
                let details = self.details.clone();
                let checkbox = Checkbox::new(format!("row-check-{row_ix}"))
                    .checked(animal.checked)
                    .on_change(move |_, _, cx| details.toggle_checked(row_ix, cx))
                    .accessibility_label("选择该动物");

                Self::checkbox_cell(checkbox).into_any_element()
            }
            1 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(state.species_name(row_ix))
                .into_any_element(),
            2 => {
                let color = match animal.gender {
                    data::Gender::Male => cx.theme().blue,
                    data::Gender::Female => cx.theme().red,
                };

                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(color)
                    .child(animal.gender.symbol())
                    .into_any_element()
            }
            3 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(data::fmt_age(animal.age, animal.max_age))
                .into_any_element(),
            4 => {
                let color = if animal.fitness <= 50.0 {
                    cx.theme().red
                } else if animal.fitness <= 79.0 {
                    cx.theme().yellow
                } else {
                    cx.theme().green
                };

                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Progress::new(format!("health-{row_ix}"))
                            .value(animal.fitness)
                            .color(color)
                            .flex_1()
                            .min_w(px(0.)),
                    )
                    .child(
                        div()
                            .w(px(48.))
                            .flex_shrink_0()
                            .text_left()
                            .child(format!("{:.1}%", animal.fitness)),
                    )
                    .into_any_element()
            }
            5 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(animal.stage.label())
                .into_any_element(),
            6 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child("⭐".repeat(animal.trophies as usize))
                .into_any_element(),
            7 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(format!("{}m", animal.distance))
                .into_any_element(),
            8 => div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .child(if animal.marked { "已标记" } else { "未标记" })
                .into_any_element(),
            _ => div().w_full().h_full().into_any_element(),
        }
    }
}

pub struct DataTableView {
    table: Entity<TableState<AnimalDelegate>>,
}

impl DataTableView {
    pub fn new(details: AnimalStateHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| TableState::new(AnimalDelegate { details }, window, cx));
        Self { table }
    }

    pub fn refresh(&mut self, cx: &mut App) {
        self.table.update(cx, |_, cx| cx.notify());
    }
}

impl Render for DataTableView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .text_xs()
            .child(DataTable::new(&self.table).with_size(px(36.)))
    }
}
