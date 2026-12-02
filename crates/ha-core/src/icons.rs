//! HUD 物种贴图 —— 不等游戏给图标，自己往 widget 的两个 UImage 上贴纹理。
//!
//! ## 为什么需要它
//!
//! 手工通路建出来的 marker，widget 会进 `RootContainer_Overlay` 的 slot、
//! `m_userMarker` / `m_commonMarker` 都绑对、`m_location` 是真实坐标、
//! `m_iconVisible=1`，但 `m_isLoaded=0` 且 `m_localPlayerDistance` 恒为 0 ——
//! 游戏的每帧更新链没跑起来，图标是空的。继续在 marker 字段上打补丁没有依据。
//!
//! 参考实现 WOTH2AnimalMap 的做法是绕开这套判断：`WorldMarkers.lua:313-324`
//! 的 `setIcon` 直接对 `Image_Marker` / `Image_Mini` 调
//! `img:SetBrushFromTexture(tex, false)`，由 `W.applyIcons`（`:406-444`）
//! 每 150 ms 巡检、每轮最多 8 个 widget、用 `W.done` 签名缓存避免重复调用。
//!
//! ## 现场核对过的事实（2026-11-18）
//!
//! - `fninfo SetBrushFromTexture` 有**两个**实现：`Border` 版 ParmsSize=8、1 个参数；
//!   `Image` 版 ParmsSize=9、PropertiesSize=16，参数为
//!   `+0x0 Texture(ObjectProperty)` / `+0x8 bMatchSize(BoolProperty)`。
//!   必须按 Outer 类名精确选 `Image` 版，否则执行器的参数表校验会拒。
//! - `findobj T_UI_AnimalSubspecies` 证实这些 `Texture2D` 已经加载。
//! - `fields WBP_UiElement_HUDMarker_Custom_C --at <widget>` 给出
//!   `Image_Mini +0x608` / `Image_Marker +0x610` / `m_userMarker +0x620`。
//!   但偏移一律现场反射，不写死。
//!
//! ## 调用成本
//!
//! 每条 `INVOKE` 是一次跨进程 IPC + 一次游戏线程 UFunction。所以带两层节流：
//! `done` 按 (widget, 纹理) 记住贴过的，只有 widget 被重建（地址变了）才重贴；
//! 上层再按预算分轮，不一次刷完。

use std::collections::HashMap;

use crate::mem::MemoryReader;
use crate::objects::{OFF_CLASS, OFF_NAME};
use crate::semantic::find_field_deep;
use crate::session::Session;
use crate::{call, props, rpc};

/// 一轮最多处理多少个 widget（每个 widget 最多发两条 INVOKE）。
pub const BUDGET: usize = 4;

#[derive(Clone, Debug)]
pub struct IconDeps {
    /// `Image.SetBrushFromTexture` 的 UFunction 地址
    pub func: usize,
    pub parms_size: u16,
    pub wcls: usize,
    pub o_user: usize,
    pub o_img: usize,
    pub o_mini: usize,
    /// marker → 挂载的动物 Actor
    pub o_attach: usize,
    /// `T_UI_AnimalSubspecies_<拉丁连写>` → Texture2D 地址（一次构建，之后零查找）
    pub textures: HashMap<String, usize>,
}

fn name_of(s: &mut Session, addr: usize) -> String {
    if addr < 0x10000 {
        return String::new();
    }
    let proc = s.engine.proc.clone();
    proc.read_u32(addr + OFF_NAME)
        .and_then(|i| s.names.decode(i))
        .unwrap_or_default()
}

/// 现场解析所有依赖。任何一项读不到就返回 `None`，绝不猜偏移或函数地址。
pub fn resolve(s: &mut Session) -> Option<IconDeps> {
    let proc = s.engine.proc.clone();
    let fn_classes: Vec<usize> = s
        .buckets
        .class_name
        .iter()
        .filter(|(_, n)| n.starts_with("Function") || n.contains("DelegateFunction"))
        .map(|(c, _)| *c)
        .collect();
    let mut brush: Option<(usize, u16)> = None;
    for cls in fn_classes {
        let addrs: Vec<usize> = s
            .buckets
            .by_class
            .get(&cls)
            .map(|v| v.iter().map(|&(_, a)| a).collect())
            .unwrap_or_default();
        for addr in addrs {
            if name_of(s, addr) != "SetBrushFromTexture" {
                continue;
            }
            let outer = proc.read_ptr(addr + 0x20).unwrap_or(0);
            if name_of(s, outer) != "Image" {
                continue;
            }
            let Some(info) = call::FunctionInfo::read(&*proc, addr) else {
                continue;
            };
            let ok = props::read_fields(&*proc, addr, &mut s.names)
                .map(|c| {
                    c.fields.iter().any(|f| {
                        f.name == "Texture" && f.offset == 0 && f.is_pointer()
                    }) && c.fields
                        .iter()
                        .any(|f| {
                            f.name == "bMatchSize"
                                && f.offset == 8
                                && f.type_name == "BoolProperty"
                        })
                })
                .unwrap_or(false);
            if ok {
                brush = Some((addr, info.parms_size));
            }
        }
    }
    let (func, parms_size) = brush?;

    let wcls = s
        .buckets
        .class_name
        .iter()
        .find(|(_, n)| n.as_str() == "WBP_UiElement_HUDMarker_Custom_C")
        .map(|(c, _)| *c)?;
    let mcls = s
        .buckets
        .class_name
        .iter()
        .find(|(_, n)| n.as_str() == "BP_AnimalTrackingMarker_C")
        .map(|(c, _)| *c)?;
    let o_user = find_field_deep(s, wcls, "m_userMarker")?;
    let o_img = find_field_deep(s, wcls, "Image_Marker")?;
    let o_mini = find_field_deep(s, wcls, "Image_Mini")?;
    let o_attach = find_field_deep(s, mcls, "m_attachParent")?;

    // 纹理对象全部收进表：apply() 里按物种名 O(1) 取，不重复遍历对象表。
    let tex_classes: Vec<usize> = s
        .buckets
        .class_name
        .iter()
        .filter(|(_, n)| n.contains("Texture2D"))
        .map(|(c, _)| *c)
        .collect();
    let mut textures = HashMap::new();
    for cls in tex_classes {
        let addrs: Vec<usize> = s
            .buckets
            .by_class
            .get(&cls)
            .map(|v| v.iter().map(|&(_, a)| a).collect())
            .unwrap_or_default();
        for a in addrs {
            let nm = name_of(s, a);
            if nm.starts_with("T_UI_AnimalSubspecies_") {
                textures.entry(nm).or_insert(a);
            }
        }
    }
    if textures.is_empty() {
        return None;
    }
    Some(IconDeps {
        func,
        parms_size,
        wcls,
        o_user,
        o_img,
        o_mini,
        o_attach,
        textures,
    })
}

/// `BP_HippopotamusAmphibiusAmphibius_M_C` → `HippopotamusAmphibiusAmphibius`。
/// 纹理资产名用的正是这种连写拉丁名（AnimalMap `WorldMarkers.lua:245-278` 的 ICONS）。
fn latin_of(class: &str) -> String {
    let mut code = class
        .trim_start_matches("BP_")
        .trim_end_matches("_C")
        .to_string();
    for suf in ["_M", "_F", "_Male", "_Female"] {
        if code.ends_with(suf) {
            code.truncate(code.len() - suf.len());
            break;
        }
    }
    code
}

/// 列出本轮**会被贴**的 widget（只读，不发 IPC）：(widget 地址, 物种代码, 纹理地址)。
/// CLI 的 `--dry` 和 `apply()` 都走这里，保证两处看到的是同一批对象。
pub fn plan(
    s: &mut Session,
    deps: &IconDeps,
    done: &HashMap<usize, usize>,
) -> Vec<(usize, String, usize)> {
    let proc = s.engine.proc.clone();
    let widgets: Vec<usize> = s
        .buckets
        .by_class
        .get(&deps.wcls)
        .map(|v| v.iter().map(|&(_, a)| a).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for w in widgets {
        let Some(m) = proc.read_ptr(w + deps.o_user).filter(|m| *m > 0x10000) else {
            continue;
        };
        // 群标记挂在兽群管理器上，不是动物 Actor —— 没有物种纹理，跳过。
        let Some(actor) = proc.read_ptr(m + deps.o_attach).filter(|a| *a > 0x10000) else {
            continue;
        };
        let Some(acls) = proc.read_ptr(actor + OFF_CLASS) else {
            continue;
        };
        let code = latin_of(&name_of(s, acls));
        let want = format!("T_UI_AnimalSubspecies_{code}");
        let Some(&tex) = deps.textures.get(&want) else {
            continue;
        };
        if done.get(&w) == Some(&tex) {
            continue;
        }
        out.push((w, code, tex));
    }
    out
}

/// 巡检一轮。返回 (本轮贴成功的 widget 数, 失败的 widget 数)。
///
/// `done` 由调用方持有：widget 地址 → 上次贴上的纹理地址。游戏重建 widget 时
/// 地址通常会变，自然就会重贴；但对象池可能**复用同一地址**，所以调用方还要
/// 每隔几秒清一次缓存（AnimalMap `WorldMarkers.lua:409-412` 每 5 秒清 `W.done`）。
pub fn apply(
    s: &mut Session,
    deps: &IconDeps,
    done: &mut HashMap<usize, usize>,
    budget: usize,
) -> (usize, usize) {
    let proc = s.engine.proc.clone();
    let todo = plan(s, deps, done);
    let mut ok_count = 0usize;
    let mut bad_count = 0usize;
    for (w, _code, tex) in todo.into_iter().take(budget) {
        let mut ok = true;
        for o in [deps.o_img, deps.o_mini] {
            let Some(img) = proc.read_ptr(w + o).filter(|a| *a > 0x10000) else {
                ok = false;
                continue;
            };
            let Some(icls) = proc.read_ptr(img + OFF_CLASS) else {
                ok = false;
                continue;
            };
            let Some(idx) = s.engine.objects.index_of(&*proc, img) else {
                ok = false;
                continue;
            };
            // uid 用 i32::MIN：UImage 不是动物，guard 会跳过经济 ID 校验。
            let line = format!(
                "INVOKE {idx} {icls:X} {} {img:X} {:X} {} @0=obj:{tex:X} @8=bool:0",
                i32::MIN, deps.func, deps.parms_size
            );
            if rpc::send_ok(&line).is_err() {
                ok = false;
            }
        }
        if ok {
            done.insert(w, tex);
            ok_count += 1;
        } else {
            bad_count += 1;
        }
    }
    (ok_count, bad_count)
}

#[cfg(test)]
mod tests {
    use super::latin_of;

    #[test]
    fn class_name_to_texture_code() {
        assert_eq!(
            latin_of("BP_HippopotamusAmphibiusAmphibius_M_C"),
            "HippopotamusAmphibiusAmphibius"
        );
        assert_eq!(
            latin_of("BP_AnasUndulataUndulata_F_C"),
            "AnasUndulataUndulata"
        );
    }
}
