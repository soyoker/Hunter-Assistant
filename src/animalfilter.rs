//! 表格的筛选条件。纯数据，不含渲染或游戏采集逻辑。

/// 界面筛选条件：性别、年龄阶段、健康度区间、显示半径、选中物种。
#[derive(Clone, Copy)]
pub(crate) struct AnimalFilter {
    pub(crate) male: bool,
    pub(crate) female: bool,
    pub(crate) stages: [bool; 3],
    pub(crate) fitness_min: u32,
    pub(crate) fitness_max: u32,
    /// 显示半径（米）：只显示该距离内的动物
    pub(crate) radius_m: u32,
    /// 选中的物种索引；None = 全部动物
    pub(crate) species: Option<usize>,
}

impl Default for AnimalFilter {
    fn default() -> Self {
        Self {
            male: true,
            female: false,
            stages: [true; 3],
            fitness_min: 0,
            fitness_max: 50,
            radius_m: 400,
            species: None,
        }
    }
}
