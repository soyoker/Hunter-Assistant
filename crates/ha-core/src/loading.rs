//! 原生加载屏在屏检测 —— 纯只读，一次游戏函数都不调。
//!
//! ## 参考实现是怎么做的
//!
//! `WOTH2AnimalMap/Scripts/LoadingPause.lua`（v4.17.0 起）：
//!
//! 1. 用 `RegisterHook` 挂 `WBP_UiSystem_Loading_C` 的 `PlayOpenPreload` / `PlayOpen`，
//!    事件一来立刻暂停（给 0.5 秒宽限，因为预加载事件早于第一帧可见）；
//! 2. 兜底每 2 秒 `FindAllOf('WBP_UiSystem_Loading_C')`，覆盖"启动时就已开着"的加载屏；
//! 3. 每个已知 widget 用"路径 + 地址"重新解析，再判 `onScreen`：
//!    沿父子链最多走 16 层，任一层 `Visibility` 是 Collapsed/Hidden 判否，
//!    任一层 `IsInViewport()` 为真判是。
//!
//! 它自己的注释也写了：旧的加载屏 widget **会跨图存活在屏幕外**，所以必须靠
//! 视口祖先链把这些残留挡掉 —— 否则会永久暂停。
//!
//! ## 我们这边能拿到什么
//!
//! 对象表已经在分桶里（`ClassBuckets::find_class`），`WBP_UiSystem_Loading_C` 的实例
//! 就是普通 UObject；`UWidget::Visibility` 是 UPROPERTY，偏移可以从属性链现场读
//! （和 `subspecies.rs` 读 `m_maxAge` 同一套 `props::read_fields`）。
//!
//! 判不了的是"在视口里"：`IsInViewport()` 是 UFunction，调它就得在游戏线程上
//! `ProcessEvent` —— 恰恰是这道闸想避免的动作，等于为了判断危险去做危险的事。
//! 纯属性也不可靠：视口级 widget 的 `Slot == nullptr`，跨图残留的孤儿也是 `nullptr`，
//! 两者读起来一样。
//!
//! 所以这里只用 `Visibility`：Collapsed/Hidden 一定不在屏上，其余按"在屏"处理。
//! 代价是可能把残留 widget 误判成在屏 —— 这个代价由上层用**时限**兜住
//! （`worker.rs`：连续在屏超过 90 秒就忽略，直到 widget 消失为止）。

use crate::mem::MemoryReader;
use crate::objects::{OFF_NAME, OFF_SUPER};
use crate::props;
use crate::session::Session;

/// 游戏里那张加载屏的蓝图类名（来自参考实现，写在
/// `/Game/BASE/UI/Display_System/UiScreen_Loading/WBP_UiSystem_Loading`）。
pub const CLASS: &str = "WBP_UiSystem_Loading_C";

/// 连续多少轮找不到实例就重新解析类地址（世界重载会把类对象换掉）
const MISS_LIMIT: u8 = 2;

/// ESlateVisibility：0 Visible / 1 Collapsed / 2 Hidden / 3 HitTestInvisible / 4 SelfHitTestInvisible
fn on_screen_visibility(v: u8) -> bool {
    v != 1 && v != 2
}

/// 一次探测的结果
#[derive(Debug, Default, Clone, Copy)]
pub struct Probe {
    /// 对象表里这个类的实例数（不含 CDO）
    pub instances: usize,
    /// 其中"看起来在屏上"的实例数
    pub on_screen: usize,
    /// 类或字段还没解析出来（找不到类 = 这个版本没有这张加载屏）
    pub unresolved: bool,
}

pub struct Gate {
    class: Option<usize>,
    vis_off: Option<usize>,
    miss: u8,
    /// 只在第一次找不到类时说明一次，别每轮刷日志
    noted: bool,
    /// 类找到了但 `Visibility` 读不出来（属性链变了）也只说明一次
    noted_vis: bool,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Gate {
    pub fn new() -> Self {
        Self {
            class: None,
            vis_off: None,
            miss: 0,
            noted: false,
            noted_vis: false,
        }
    }

    /// 类地址失效（换图/世界重载）后强制重新解析。
    pub fn reset(&mut self) {
        self.class = None;
        self.vis_off = None;
        self.miss = 0;
        self.noted_vis = false;
    }

    /// 这一轮要不要暂停。纯读，不产生任何游戏线程调用。
    pub fn probe(&mut self, s: &mut Session) -> Probe {
        let mut out = Probe::default();

        if self.class.is_none() || self.miss >= MISS_LIMIT {
            let found = s.buckets.find_class(CLASS);
            let new = found.first().copied();
            if new != self.class {
                self.vis_off = None;
            }
            self.class = new;
            self.miss = 0;
            if self.class.is_none() && !self.noted {
                self.noted = true;
                s.notes.push(format!(
                    "加载屏闸：对象表里没有 {CLASS}（这个版本没有这张屏，闸门不生效）"
                ));
            }
        }

        let Some(cls) = self.class else {
            out.unresolved = true;
            return out;
        };

        if self.vis_off.is_none() {
            self.vis_off = visibility_offset(s, cls);
            if self.vis_off.is_none() && !self.noted_vis {
                self.noted_vis = true;
                s.notes.push(
                    "加载屏闸：读不到 UWidget::Visibility（属性链变了），闸门不生效".into(),
                );
            }
        }

        let proc = s.engine.proc.clone();
        let list = s.buckets.by_class.get(&cls).cloned().unwrap_or_default();
        for (_, addr) in list {
            if let Some(n) = proc.read_u32(addr + OFF_NAME).and_then(|n| s.names.decode(n)) {
                if n.starts_with("Default__") {
                    continue;
                }
            }
            out.instances += 1;
            let Some(off) = self.vis_off else { continue };
            if let Some(v) = proc.read(addr + off, 1).map(|b| b[0]) {
                if on_screen_visibility(v) {
                    out.on_screen += 1;
                }
            }
        }

        if out.instances == 0 {
            self.miss = self.miss.saturating_add(1);
        } else {
            self.miss = 0;
            self.noted = true;
        }
        out.unresolved = self.vis_off.is_none();
        out
    }
}

/// `UWidget::Visibility` 的偏移。
///
/// 蓝图派生类（`WBP_UiSystem_Loading_C`）的 `ChildProperties` 只有蓝图自己声明的字段，
/// `Visibility` 在原生基类 `UWidget` 上 —— 所以沿 `SuperStruct` 链往上找。
fn visibility_offset(s: &mut Session, cls: usize) -> Option<usize> {
    let proc = s.engine.proc.clone();
    let mut cur = cls;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..16 {
        if cur == 0 || !seen.insert(cur) {
            break;
        }
        if let Some(chain) = props::read_fields(&*proc, cur, &mut s.names) {
            if let Some(f) = chain.fields.iter().find(|f| f.name == "Visibility") {
                if f.offset > 0 && f.elem_size == 1 {
                    return Some(f.offset as usize);
                }
            }
        }
        match proc.read_ptr(cur + OFF_SUPER) {
            Some(next) if next != 0 && next != cur => cur = next,
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_collapsed_are_off_screen() {
        assert!(!on_screen_visibility(1));
        assert!(!on_screen_visibility(2));
    }

    #[test]
    fn visible_variants_count_as_on_screen() {
        for v in [0u8, 3, 4] {
            assert!(on_screen_visibility(v), "{v} 应算在屏");
        }
    }
}
