//! FNameToString 定位 + FNamePool 结构解析 —— 纯结构性，零外部数据。
//!
//! 已实测（2026-11-16，WOTH2 UE5.8）：
//!   - FNameToString 函数序言在模块内唯一匹配
//!   - 从函数 +0x26 的 LEA 解析出 FNamePool
//!   - FNamePool: 106 blocks，FName 索引运行时会变（dump 快照不可用）

/// 在模块镜像里定位 FNameToString（用其函数序言，唯一匹配）。
/// 返回函数地址。
///
/// **已由 [`locate_fname_to_string_all`] 取代**（引擎侧现在遍历全部候选并用
/// `fname(0)=="None"` 自检优选）。这里保留成薄封装，只为不破坏既有调用与双份逻辑。
pub fn locate_fname_to_string(module: &[u8], module_base: usize) -> Option<usize> {
    locate_fname_to_string_all(module, module_base).first().copied()
}

/// 从 FNameToString 函数解析 FNamePool 全局地址。
///
/// 反汇编：
///   fn+0x24: 74 09          je  ...
///   fn+0x26: 4C 8D 05 xx xx xx xx   lea r8, [rip + disp]   ; r8 = FNamePool
/// 实测 fn+0x26 处是 LEA，disp 指向 pool。
///
/// **已由 [`pool_candidates`] + [`verify_pool`] 取代**，保留为薄封装。
pub fn pool_from_fname_to_string(module: &[u8], module_base: usize, fn_addr: usize) -> Option<usize> {
    pool_candidates(module, module_base, fn_addr).first().copied()
}

// ---------------------------------------------------------------------------
// 兜底：多候选 + 结构自检
//
// 上面两个函数各自只取**第一个**命中：
//   - 序言 `.position()` 命中即返回
//   - LEA 只用「目标 +8 处的 num 落在 2..10000」这种很弱的判据
// 一旦编译器版本变了、序言被改写成等价形式、或者前 0x60 字节里出现别的 LEA，
// 就会静默定位到错误地址 —— 表现是"名字全解错/全解不出"，而定位本身报成功。
//
// 这里补两件事：
//   1. 返回**全部**候选，而不是第一个
//   2. 用 `fname(0) == "None"` 这个 UE 的硬约定做结构自检
//
// 注意自检的用法是**优选而不是否决**：全部候选都过不了自检时，调用方应退回
// 第一个候选并告警，绝不能因为自检没过就整体失败 —— 那会把"能跑"变成"不能跑"。
// ---------------------------------------------------------------------------

/// 序言的所有匹配位置（最多 16 个，防止误配到一片重复字节上）。
pub fn locate_fname_to_string_all(module: &[u8], module_base: usize) -> Vec<usize> {
    const PROLOGUE: &[u8] = &[
        0x48, 0x89, 0x5C, 0x24, 0x10, 0x48, 0x89, 0x74, 0x24, 0x18, 0x57, 0x48,
        0x83, 0xEC, 0x30, 0x83, 0x79, 0x04, 0x00, 0x48, 0x8B, 0xFA, 0x8B, 0x19,
    ];
    let mut out = Vec::new();
    let mut from = 0usize;
    while from + PROLOGUE.len() <= module.len() {
        match module[from..].windows(PROLOGUE.len()).position(|w| w == PROLOGUE) {
            Some(p) => {
                out.push(module_base + from + p);
                from += p + 1;
                if out.len() >= 16 {
                    break;
                }
            }
            None => break,
        }
    }
    out
}

/// 某个 FNameToString 函数里的全部 LEA 候选（粗筛：目标可读 + num 合理）。
pub fn pool_candidates(module: &[u8], module_base: usize, fn_addr: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let Some(off) = fn_addr.checked_sub(module_base) else {
        return out;
    };
    let start = off + 0x20;
    let end = (off + 0x80).min(module.len().saturating_sub(7));
    for i in start..end {
        if module[i] == 0x4C && module[i + 1] == 0x8D && module[i + 2] == 0x05 {
            let disp = i32::from_le_bytes([
                module[i + 3],
                module[i + 4],
                module[i + 5],
                module[i + 6],
            ]);
            let insn_end = (module_base + i + 7) as i64;
            let target = (insn_end + disp as i64) as usize;
            if target >= module_base && target + 0x18 < module_base + module.len() {
                let p = target - module_base;
                let num =
                    u32::from_le_bytes([module[p + 8], module[p + 9], module[p + 10], module[p + 11]]);
                if (2..10000).contains(&num) {
                    out.push(target);
                }
            }
        }
    }
    out
}

/// 结构自检：一个真的 FNamePool 解出的 `fname(0)` 必须是 `"None"`。
///
/// 这是 UE 的硬约定（FName 表第 0 项固定为 None），比"num 在 2..10000"强得多 ——
/// 后者随便一个 int 数组都可能满足。
pub fn verify_pool<R: crate::mem::MemoryReader>(reader: R, pool_addr: usize) -> bool {
    let Some(mut pool) = crate::objects::FNamePool::new(reader, pool_addr) else {
        return false;
    };
    matches!(pool.decode(0), Some(ref s) if s == "None")
}
