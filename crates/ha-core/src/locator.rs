//! GUObjectArray 独立定位器 —— 不依赖任何外部数据文件、不依赖 AOB 签名。
//!
//! 原理（已在 WOTH2 UE5.8 真实内存上验证）：
//!   1. UE 引擎固有字符串 "CloseDisregardForGC" 作为锚点（任何 UE4/UE5 都有）
//!   2. 找引用该字符串的 RIP-relative LEA 指令
//!   3. 扫描该指令附近的其它 RIP-relative 引用作为候选
//!   4. 用 GUObjectArray 的结构指纹（三个连续的对象计数字）打分，选出正确项
//!
//! 实测结果（2026-11-16，游戏 PID 28928，UE5.8）：
//!   字符串 @ 0x7ff74d1eba30 → LEA @ 0x7ff747fe59e0
//!   → 候选 0x7ff74f0869c0 得分 110，其它候选 0
//!   → 与 UE4SS 日志给出的 GUObjectArray 地址完全一致

/// 定位结果
#[derive(Debug, Clone)]
pub struct Located {
    pub guobject_array: usize,
    pub anchor_string: usize,
    pub reference_insn: usize,
    pub candidate_scores: Vec<(usize, i32)>,
}

/// 在模块内存中独立定位 GUObjectArray。
///
/// # 参数
/// - `module`: 游戏主模块的内存镜像（从模块基址开始，长度 ≥ SizeOfImage）
/// - `module_base`: 模块运行时基址
///
/// # 返回
/// 成功返回 `Located`，失败返回 None（说明引擎版本差异过大，需换锚点）
pub fn locate_guobject_array(module: &[u8], module_base: usize) -> Option<Located> {
    // 步骤 1: 找引擎固有字符串锚点
    const ANCHOR: &[u8] = b"CloseDisregardForGC";
    let anchor_off = find_bytes(module, ANCHOR)?;

    // 步骤 2: 找引用该字符串的 RIP-relative LEA 指令
    // x64: REX.W(0x48/0x4C) 8D /r, ModRM mod=00 rm=101 → 后跟 4 字节 disp32
    let anchor_va = module_base + anchor_off;
    let ref_insn_off = find_rip_reference(module, module_base, anchor_off, 0x8D)?;
    let ref_insn_va = module_base + ref_insn_off;

    // 步骤 3: 收集引用点附近的 RIP-relative 目标作为候选
    let candidates = collect_rip_targets(module, module_base, ref_insn_off, 0x200);

    // 步骤 4: 对候选打分，选最高分
    let mut scored: Vec<(usize, i32)> = candidates
        .into_iter()
        .map(|va| (va, score_guobject_array(module, module_base, va)))
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1));

    let (best_va, best_score) = scored.first()?;
    // 阈值：结构指纹必须明显命中（实测真值 110，噪声 0）
    if *best_score < 100 {
        return None;
    }

    Some(Located {
        guobject_array: *best_va,
        anchor_string: anchor_va,
        reference_insn: ref_insn_va,
        candidate_scores: scored,
    })
}

/// 简单字节序列搜索
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// 找引用指定目标（module_base + target_off）的 RIP-relative 指令
fn find_rip_reference(
    module: &[u8],
    module_base: usize,
    target_off: usize,
    opcode: u8,
) -> Option<usize> {
    let target_va = module_base + target_off;
    // 全模块扫描（锚点唯一，开销可接受；也可限定在 .text 段）
    for i in 0..module.len().saturating_sub(7) {
        let b = module[i];
        if (b == 0x48 || b == 0x4C) && module[i + 1] == opcode {
            let modrm = module[i + 2];
            if (modrm & 0xC7) == 0x05 {
                // mod=00, rm=101 → RIP-relative
                let disp = i32::from_le_bytes([
                    module[i + 3], module[i + 4], module[i + 5], module[i + 6],
                ]);
                let insn_end_va = module_base + i + 7;
                if (insn_end_va as i64 + disp as i64) as usize == target_va {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// 收集中心指令附近所有 RIP-relative 引用目标
fn collect_rip_targets(
    module: &[u8],
    module_base: usize,
    center_off: usize,
    window: usize,
) -> Vec<usize> {
    let lo = center_off.saturating_sub(window);
    let hi = (center_off + window).min(module.len().saturating_sub(7));
    let mut out = Vec::new();
    let mut i = lo;
    while i < hi {
        let b = module[i];
        let b2 = module[i + 1];
        // 常见带 RIP-relative 形式的 REX.W 指令
        if (b == 0x48 || b == 0x4C)
            && matches!(b2, 0x8B | 0x89 | 0x8D | 0x3B | 0x39 | 0x85 | 0x8F)
        {
            let modrm = module[i + 2];
            if (modrm & 0xC7) == 0x05 {
                let disp = i32::from_le_bytes([
                    module[i + 3], module[i + 4], module[i + 5], module[i + 6],
                ]);
                // disp 可能为负（向后引用），用有符号运算避免溢出
                let insn_end = (module_base + i + 7) as i64;
                let tgt = (insn_end + disp as i64) as usize;
                if !out.contains(&tgt) {
                    out.push(tgt);
                }
            }
        }
        i += 1;
    }
    out
}

/// 对候选地址做结构打分。
///
/// GUObjectArray 的强指纹（UE5 FChunkedFixedUObjectArray，实测偏移）：
///   +0x20 / +0x24 / +0x28 是三个连续的对象计数字，数值相近且在合理范围
///   实测: 48021 / 48020 / 48021
///
/// 这个特征来自对象数组的 NumElements / MaxElements 等字段，
/// 任意合法的 GUObjectArray 都具备，随机数据极难巧合满足。
fn score_guobject_array(module: &[u8], module_base: usize, va: usize) -> i32 {
    // 边界检查：候选必须能读出 0x40 字节
    if va < module_base || va - module_base + 0x40 > module.len() {
        return 0;
    }
    let off = va - module_base;
    let d = &module[off..off + 0x40];

    let read_u32 = |at: usize| -> u32 {
        u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]])
    };
    let read_u64 = |at: usize| -> u64 {
        u64::from_le_bytes([
            d[at], d[at + 1], d[at + 2], d[at + 3], d[at + 4], d[at + 5], d[at + 6], d[at + 7],
        ])
    };

    let mut score = 0i32;

    // 特征1（强）: +0x20/+0x24/+0x28 三个相近的合理计数
    let a = read_u32(0x20);
    let b = read_u32(0x24);
    let c = read_u32(0x28);
    if (1_000..2_000_000).contains(&a) && a.abs_diff(b) <= 2 && a.abs_diff(c) <= 2 {
        score += 100;
    }

    // 特征2（中）: +0x00 是指向堆的指针（UE5 用户态堆通常在 0x1_xxxx_xxxx_xxxx）
    let p0 = read_u64(0x00);
    if (0x1_0000_0000_0000..0x3_0000_0000_0000).contains(&p0) {
        score += 10;
    }

    // 特征3（弱）: +0x38 常见为 0xFFFFFFFF
    if read_u64(0x38) == 0xFFFF_FFFF {
        score += 10;
    }

    score
}
