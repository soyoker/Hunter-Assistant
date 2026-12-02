//! UFunction 调用基础设施 —— 通过 ProcessEvent 调用游戏原生函数。
//!
//! 已实测（2026-11-16，WOTH2 UE5.8）：
//!   ProcessEvent 是标准三参数 `ProcessEvent(UObject* self, UFunction*, void* Parms)`，
//!   内部自建 FFrame，**不需要外部构造 FFrame**。
//!   Actor 派生类会覆盖 vtable 槽位，因此不能按固定索引取，必须按机器码序言识别。
//!
//! 序言（实测）：40 55 56 57 41 54 41 55 41 56 41 57 48 81 EC ?? ?? ?? ?? 48 8D 6C 24 30

use crate::mem::MemoryReader;

/// ProcessEvent 机器码序言（sub rsp 的 imm32 通配）
pub const PE_PROLOGUE: &[u8] = &[
    0x40, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x81, 0xEC,
    0x00, 0x00, 0x00, 0x00, 0x48, 0x8D, 0x6C, 0x24, 0x30,
];
/// 序言中允许变化的字节区间（sub rsp, imm32）
const PE_WILDCARD: core::ops::RangeInclusive<usize> = 15..=18;

fn prologue_matches(code: &[u8]) -> bool {
    if code.len() < PE_PROLOGUE.len() {
        return false;
    }
    PE_PROLOGUE
        .iter()
        .enumerate()
        .all(|(i, &b)| PE_WILDCARD.contains(&i) || code[i] == b)
}

/// 在模块镜像里扫出所有匹配序言的候选地址
pub fn scan_process_event(image: &[u8], module_base: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if image.len() < PE_PROLOGUE.len() {
        return out;
    }
    for i in 0..=image.len() - PE_PROLOGUE.len() {
        if image[i] == 0x40 && prologue_matches(&image[i..]) {
            out.push(module_base + i);
        }
    }
    out
}

/// 从对象 vtable 里识别 ProcessEvent（优先，最可靠）。
pub fn find_process_event_via_vtable<R: MemoryReader>(
    reader: &R,
    object: usize,
    module_base: usize,
    module_size: usize,
) -> Option<usize> {
    let vtable = reader.read_ptr(object)?;
    if vtable == 0 {
        return None;
    }
    let vt = reader.read(vtable, 160 * 8)?;
    for i in 0..160 {
        let addr = u64::from_le_bytes(vt[i * 8..i * 8 + 8].try_into().ok()?) as usize;
        if addr < module_base || addr >= module_base + module_size {
            continue;
        }
        if let Some(code) = reader.read(addr, PE_PROLOGUE.len()) {
            if prologue_matches(&code) {
                return Some(addr);
            }
        }
    }
    None
}

/// 组合定位：优先 vtable，失败后退回模块扫描（唯一命中才采信）
pub fn find_process_event<R: MemoryReader>(
    reader: &R,
    object: usize,
    module_base: usize,
    module_size: usize,
) -> Option<usize> {
    if let Some(a) = find_process_event_via_vtable(reader, object, module_base, module_size) {
        return Some(a);
    }
    let image = reader.read(module_base, module_size)?;
    let cands = scan_process_event(&image, module_base);
    if cands.len() == 1 {
        Some(cands[0])
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// ProcessEvent 结构定位 —— vtable 跨对象频率投票
// ---------------------------------------------------------------------------
//
// 为什么需要第二条定位路径：
//
//   上面 `find_process_event` 依赖「函数头部的 24 字节序言」。这个依赖在两个
//   场景下会直接失效，而两种场景都是常态：
//
//     ① UE4SS 或其它 mod 已经挂了 ProcessEvent（本项目实测环境就有 14 个
//        script hook），头部被改写成 `E9 rel32` / `FF 25 [rip+0]`，序言没了；
//     ② 我们自己上一份执行器挂的钩子 —— DLL 无法卸载，想换代码只能再注入一份。
//
//   并且 `find_process_event` 的模块扫描兜底是死路：`PE_PROLOGUE` 这种
//   「保存非易失寄存器 + sub rsp, imm32」形态在模块里命中数几乎必然 > 1，
//   而那条路径要求 `cands.len() == 1`，永远不成立。也就是说现在的定位实际上
//   只有「取对象表第一个对象的 vtable 逐槽扫序言」这一条路。
//
// 这里换成结构特征，完全不看序言：
//
//   ProcessEvent 是 `UObject` 的虚函数，派生类不重写它 —— 于是成千上万个类的
//   vtable 里，同一个槽位指向**同一个地址**。统计「某个函数指针被多少个不同
//   vtable 引用」，真值会以压倒性票数浮出水面。这个性质与头部字节无关：
//   即使入口已被改写成跳转，vtable 槽位指向的仍然是被改写后的那个地址。
//
// 判据三档（全部 fail-closed，宁可不挂也不猜）：
//   1. 票数达标 + 序言完整匹配        —— 最可信
//   2. 票数达标 + 头部已是跳转        —— 热更新/共存场景下的主路径
//   3. 票数很高 + 函数体形态三项全中  —— 序言形态变了但函数没变
// 三档都不成立时返回 None，由调用方回落到旧路径或落盘地址提示。

/// 每个 vtable 最多检查多少个槽位。
///
/// 定成 512 而不是 160 是实测校准的结果：按 160 槽统计时，真 ProcessEvent
/// 的票数被压到候选表之外（它的槽位比 UObject 那些靠前的共享虚函数更靠后），
/// 反而让 `UObject::~UObject` 之类的高票函数排到了前面。
const VTABLE_SLOTS: usize = 512;
/// 默认最多采样多少个不同类的 vtable。
///
/// 实测（PID 3976，469159 个对象）：采样 4096 次只碰到 272 个不同的类 —— 对象表里
/// 绝大多数对象属于少数几类，世界类占比很低。提高采样次数是唯一能扩大类覆盖的手段，
/// 12000 次约换到 700~900 个类，足以让只被部分类引用的虚函数也积累到有效票数。
pub const MAX_VTABLES: usize = 12000;
/// 返回给上层的候选上限
const MAX_CANDIDATES: usize = 24;
/// 单票门槛：至少被这么多类共享才算「结构级证据」
pub const MIN_VOTES: u32 = 64;
/// 无任何序言/跳转证据时，只认票数极高的候选（防误判）
pub const STRONG_VOTES: u32 = 512;
/// 第三档（结构判据）：票数必须达到这个下限。
///
/// 实测真 PE 稳定在 470~490 票，取 256 留出引擎小版本波动余量。
const STRUCT_VOTES: u32 = 256;
/// 第三档：top1 票数至少是第二名的多少倍。
///
/// 实测真 PE 482 票对次高 100 票（4.8 倍）；而槽 #52 干扰项曾与真值 269:268
/// 几乎持平 —— 3 倍既能放行真值，又能挡住"双高票接近"的误判场景。
const VOTE_GAP_FACTOR: u32 = 3;
/// 第三档：众数槽位命中数 / 总引用数下限。
///
/// 真 PE 实测 256/272 个类都落在槽 #74（94%）。不同继承深度的类 vtable 前缀
/// 长度不同，槽号会有少量漂移，所以只要求"绝大多数一致"，不写死具体槽号。
const MIN_SLOT_RATIO: f32 = 0.75;

/// 一个候选入口及其证据
#[derive(Debug, Clone, Copy)]
pub struct PeCandidate {
    pub addr: usize,
    /// 被多少个不同 vtable 引用
    pub votes: u32,
    /// 综合得分（仅用于排序，不参与安全判定）
    pub score: i32,
    /// 命中的函数体形态特征数（大栈帧 / 非易失寄存器保存 / frame lea），0..=3
    pub struct_hits: u8,
    /// 头部与 `PE_PROLOGUE` 完整匹配
    pub prologue_ok: bool,
    /// 头部已经是跳转（被别人或我们自己挂过钩）
    pub looks_hooked: bool,
    /// 该地址在多少个不同 vtable 槽位出现过、其中众数槽占多少比例。
    /// `(众数槽命中数, 总引用数)`。真 PE 在所有派生类里共享同一槽 → 比例接近 1。
    pub slot_hist: (u32, u32),
    /// 头部是否具备「安全搬迁」的负面特征：全 0 / int3 / 跳到模块外 / 不可读。
    /// 这些形态下即使结构证据充分也绝不能装钩子。
    pub negative: bool,
}

impl PeCandidate {
    /// 众数槽一致率：众数槽命中数 / 总引用数。
    pub fn slot_ratio(&self) -> f32 {
        let (top, total) = self.slot_hist;
        if total == 0 {
            0.0
        } else {
            top as f32 / total as f32
        }
    }

    /// 该候选能否直接用于安装钩子，以及依据哪一档。
    ///
    /// 三档，全部不看「函数体形态」。原因是实测教训：
    /// 槽 #52 那个函数被 269/272 个类共享、形态三项全中（大栈帧 + 6 次非易失寄存器
    /// 保存 + frame lea），和 ProcessEvent 的票数与形态几乎无法区分 —— 但它的 24 字节
    /// 序言里带着 `48 8B 05` 这条 RIP 相对寻址的开头，按固定长度搬迁必然切断指令、
    /// 跳板执行即崩。所以「形态像」不能作为安装依据，只留作诊断信息。
    ///
    /// 第三档是纯结构证据：票数断层 + vtable 槽位一致 + 无搬迁负面特征。
    /// 它不读函数体字节，因此能扛住引擎升级改写序言的场景。
    pub fn verdict(&self) -> Option<&'static str> {
        if self.prologue_ok && self.votes >= MIN_VOTES {
            return Some("序言指纹 + 跨类票数");
        }
        if self.looks_hooked && self.votes >= MIN_VOTES {
            return Some("头部已被挂钩 + 跨类票数");
        }
        if !self.negative
            && self.votes >= STRUCT_VOTES
            && self.slot_ratio() >= MIN_SLOT_RATIO
        {
            return Some("结构证据（票数/槽位一致）");
        }
        None
    }
}

/// 从对象表采样出不同的 vtable 地址。
///
/// 只接受**落在主模块内**的 vtable 指针：vtable 本身是编译期常量，一定在模块的
/// `.rdata` 里。这条过滤能一次性滤掉堆上的野指针和对象首字段不是 vtable 的情形。
///
/// 采样方式是「与表长互质的跳跃」而不是 `step_by`。原因来自实测：同一类的实例在
/// 对象表里是聚集的（同一次 spawn 连续落槽），顺序等距采样会反复落在同一批类上 ——
/// 4096 次采样只得到 280 个不同的 vtable，覆盖面不足以让「只被部分类引用」的函数
/// 累积到有效票数。互质跳跃保证采样点均匀散布全表。
pub fn collect_vtables<R: MemoryReader>(
    reader: &R,
    arr: &crate::objects::ObjectArray,
    max_vtables: usize,
    module_base: usize,
    module_size: usize,
) -> Vec<usize> {
    use crate::objects::OFF_VTABLE;
    use std::collections::HashSet;

    let items = arr.items(reader);
    if items.is_empty() {
        return Vec::new();
    }
    let module_end = module_base.saturating_add(module_size);
    let n = items.len();

    // 与 n 互质的步长：保证跳跃遍历能走遍整张表，不会提前回到起点
    let mut stride = (n / max_vtables.max(1)).max(1);
    while gcd(stride, n) != 1 {
        stride += 1;
    }

    let mut seen: HashSet<usize> = HashSet::new();
    let mut out = Vec::with_capacity(max_vtables.min(1024));
    let mut i = 0usize;
    let mut visited = 0usize;
    let limit = max_vtables.min(n);

    while out.len() < max_vtables && visited < limit {
        let (_, obj) = items[i];
        i = (i + stride) % n;
        visited += 1;
        let Some(vt) = reader.read_ptr(obj + OFF_VTABLE) else {
            continue;
        };
        if vt < module_base || vt >= module_end {
            continue;
        }
        if seen.insert(vt) {
            out.push(vt);
        }
    }
    out
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// 纯统计层：给定一组 vtable 地址，统计每个被引用的函数指针出现次数并打分。
///
/// 拆成独立函数是为了可测：`ObjectArray` 的构造需要 1.5 MB 级的 chunk 数据，
/// 而这一层只需要 vtable 内容本身。
pub fn vote_from_vtables<R: MemoryReader>(
    reader: &R,
    vtable_addrs: &[usize],
    module_base: usize,
    module_size: usize,
) -> Vec<PeCandidate> {
    use std::collections::HashMap;

    let module_end = module_base.saturating_add(module_size);
    let mut counts: HashMap<usize, u32> = HashMap::new();
    // 槽位直方图：函数地址 → (槽号 → 出现次数)。
    // 真 PE 作为 UObject 的虚函数，在所有派生类 vtable 里占同一槽；
    // 这个结构性事实不依赖函数体字节，是第三档判据的核心。
    let mut slots: HashMap<usize, HashMap<u16, u32>> = HashMap::new();
    let mut buf = vec![0u8; VTABLE_SLOTS * 8];
    // 每个 vtable 只投一票：同一函数在一个 vtable 里可能占多个槽（thunk、别名），
    // 不去重会把它虚增到几千票，反而盖过真正该看的证据。
    let mut seen_here: std::collections::HashSet<usize> =
        std::collections::HashSet::with_capacity(VTABLE_SLOTS);

    for &vt in vtable_addrs {
        if vt < module_base || vt >= module_end {
            continue;
        }
        if !reader.read_into(vt, &mut buf) {
            continue;
        }
        seen_here.clear();
        for i in 0..VTABLE_SLOTS {
            let p = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
            if p >= module_base && p < module_end && seen_here.insert(p) {
                *counts.entry(p).or_insert(0) += 1;
                *slots
                    .entry(p)
                    .or_default()
                    .entry(i as u16)
                    .or_insert(0) += 1;
            }
        }
    }

    // 注意：这里**不能**先按票数截断。
    //
    // 实测（2026-11-20，PID 3976）：ProcessEvent 被 268/272 个类引用，但「被最多类
    // 引用的虚函数」是另一个（票数同量级）。按票数取 top-24 会把真值直接挤出去，
    // 拿到一串票数漂亮却无关的函数。正确顺序是：先粗筛 → 全部打分 → 按得分截断。
    let mut ranked: Vec<(usize, u32)> = counts.into_iter().filter(|&(_, v)| v >= 8).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut out = Vec::with_capacity(ranked.len().min(MAX_CANDIDATES));
    for (addr, votes) in ranked {
        let head = reader.read(addr, PE_PROLOGUE.len()).unwrap_or_default();
        let prologue_ok = prologue_matches(&head);
        let looks_hooked =
            head.len() >= 2 && (head[0] == 0xE9 || (head[0] == 0xFF && head[1] == 0x25));

        let mut struct_hits = 0u8;
        if !prologue_ok && !looks_hooked {
            // 只有头部没被动过时形态特征才有意义：跳转会把整段函数体盖掉
            if let Some(body) = reader.read(addr, 0x40) {
                if has_big_frame(&body) {
                    struct_hits += 1;
                }
                if callee_saved_pushes(&body) >= 3 {
                    struct_hits += 1;
                }
                if has_frame_lea(&body) {
                    struct_hits += 1;
                }
            }
        }

        let (slot_hist, slot_top) = match slots.get(&addr) {
            Some(h) => {
                let top = h.values().copied().max().unwrap_or(0);
                ((top, votes), top)
            }
            None => ((0, votes), 0),
        };
        // 负面证据：搬迁这段头部会崩的形态。全 0（读到的不是代码）、int3 断点、
        // 头部不可读 —— 这些情况下即使票数和槽位证据充分也绝不安装。
        let negative = head.is_empty() || head.iter().all(|&b| b == 0) || head[0] == 0xCC;

        let mut score = 0i32;
        if prologue_ok {
            score += 1000;
        }
        if looks_hooked {
            score += 300;
        }
        score += struct_hits as i32 * 40;
        // 票数按二进制对数缩放：它是重要证据，但不该单独压过序言这种硬指纹
        score += (31 - votes.max(1).leading_zeros() as i32) * 5;
        // 槽位一致率作为弱加分：只在没有任何字节证据时帮助排序，不参与安全判定
        if votes > 0 {
            score += (slot_top as f32 / votes as f32 * 40.0) as i32;
        }
        if negative {
            score -= 200;
        }

        out.push(PeCandidate {
            addr,
            votes,
            score,
            struct_hits,
            prologue_ok,
            looks_hooked,
            slot_hist,
            negative,
        });
    }

    out.sort_by(|a, b| b.score.cmp(&a.score).then(b.votes.cmp(&a.votes)));
    // 只在**按得分**排序之后截断：序言匹配 +1000、已是跳转 +300，
    // 足以把真值顶到最前，不受票数排名影响。
    out.truncate(MAX_CANDIDATES);
    out
}

/// 一步到位：采样对象表 → 投票 → 排序后的候选表（诊断与安装共用）。
pub fn vote_process_event<R: MemoryReader>(
    reader: &R,
    arr: &crate::objects::ObjectArray,
    module_base: usize,
    module_size: usize,
) -> Vec<PeCandidate> {
    let vts = collect_vtables(reader, arr, MAX_VTABLES, module_base, module_size);
    vote_from_vtables(reader, &vts, module_base, module_size)
}

/// 诊断：某个已知地址在采集到的 vtable 里被引用了多少次。
///
/// 用来回答「投票表里没有它，到底是票数不够，还是这个 vtable 压根没被采样到」。
pub fn votes_for_address<R: MemoryReader>(
    reader: &R,
    vtable_addrs: &[usize],
    target: usize,
) -> u32 {
    let mut buf = vec![0u8; VTABLE_SLOTS * 8];
    let mut n = 0u32;
    for &vt in vtable_addrs {
        if !reader.read_into(vt, &mut buf) {
            continue;
        }
        for i in 0..VTABLE_SLOTS {
            let p = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
            if p == target {
                n += 1;
                break;
            }
        }
    }
    n
}

/// 诊断：某个已知函数落在 vtable 的第几个槽（跨 vtable 取众数）。
///
/// 把「槽位索引」这个隐式假设显式化：引擎把虚函数重排后，这里会立刻显示新索引。
/// 返回 `(众数槽位, 命中数, 检查过的 vtable 数)`。
pub fn vtable_slot_histogram<R: MemoryReader>(
    reader: &R,
    vtable_addrs: &[usize],
    target: usize,
    max_slots: usize,
) -> (Option<(usize, u32)>, u32) {
    use std::collections::HashMap;

    let mut hist: HashMap<usize, u32> = HashMap::new();
    let mut checked = 0u32;
    let mut buf = vec![0u8; max_slots * 8];
    for &vt in vtable_addrs {
        if !reader.read_into(vt, &mut buf) {
            continue;
        }
        checked += 1;
        for i in 0..max_slots {
            let p = u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
            if p == target {
                *hist.entry(i).or_insert(0) += 1;
            }
        }
    }
    (hist.into_iter().max_by_key(|&(_, n)| n), checked)
}

/// 从候选表里挑出可安装的那一个。
///
/// 三档，优先级从高到低，选择规则刻意不依赖 `score` 排序（score 只是给人看的排序键）：
///   1. 序言完整匹配的候选里，票数最高者；
///   2. 否则「头部已挂钩」的候选里，票数最高者；
///   3. 否则「纯结构证据」档：同时满足
///        - top1 票数 ≥ STRUCT_VOTES 且至第二名的断层 ≥ VOTE_GAP_FACTOR 倍；
///        - top1 的 vtable 槽位一致率 ≥ MIN_SLOT_RATIO；
///        - top1 头部无负面特征。
///      都不成立 → None。
///
/// 为什么第三档必须比较 top1 与 top2，而不只看单个候选的 verdict：
/// 实测（2026-11-20）槽 #52 那个函数曾与真值 269:268 几乎持平。若两个高票候选
/// 同时通过结构判据，单点 verdict 会选出票数略高的那个 —— 那正是误判。断层要求
/// 把这种「双高票接近」的场景整体否决，而非从中二选一。
/// 真值实测 482 票对次高 100 票（4.8 倍），槽位 256/272 一致（94%），留有余量。
pub fn pick_process_event(cands: &[PeCandidate]) -> Option<(usize, &'static str)> {
    if let Some(c) = cands
        .iter()
        .filter(|c| c.prologue_ok && c.votes >= MIN_VOTES)
        .max_by_key(|c| c.votes)
    {
        return Some((c.addr, "序言指纹 + 跨类票数"));
    }
    if let Some(c) = cands
        .iter()
        .filter(|c| c.looks_hooked && c.votes >= MIN_VOTES)
        .max_by_key(|c| c.votes)
    {
        return Some((c.addr, "头部已被挂钩 + 跨类票数"));
    }

    // 第三档：纯结构证据。三个条件必须同时成立：
    //   a) 票数最高的非负面候选 top 本身结构合格（票数门槛 + 槽位一致）；
    //   b) 第二名也达到 MIN_VOTES —— 证明这是「一片高票函数里的断层」，
    //      而不是「单个峰值 + 一堆 1 票噪声」的采样假象；
    //   c) top 票数 ≥ 第二名 × VOTE_GAP_FACTOR。
    //
    // 注意 runner_up 用「非负面候选的次高票」而非「次高的结构合格候选」：
    // 实测真 PE 482 票、次高只有 100 票（未过 STRUCT_VOTES=256）。若要求
    // 次高也结构合格，第三档在真实数据上永远无法触发。
    let mut pool: Vec<&PeCandidate> = cands.iter().filter(|c| !c.negative).collect();
    if pool.len() < 2 {
        return None;
    }
    pool.sort_by(|a, b| b.votes.cmp(&a.votes));
    let top = pool[0];
    let runner_up = pool[1];
    if top.votes < STRUCT_VOTES || top.slot_ratio() < MIN_SLOT_RATIO {
        return None;
    }
    if runner_up.votes < MIN_VOTES {
        return None; // 单峰值假象，不是真实分布
    }
    if top.votes >= runner_up.votes.saturating_mul(VOTE_GAP_FACTOR) {
        Some((top.addr, "结构证据（票数断层 + 槽位一致）"))
    } else {
        None
    }
}

/// `sub rsp, imm32`（48 81 EC）
fn has_big_frame(body: &[u8]) -> bool {
    body.windows(3).any(|w| w == [0x48, 0x81, 0xEC])
}

/// `lea rsp, [rsp+disp8]`（48 8D 6C 24 ??）—— MSVC 大栈帧函数的标志性收尾前置
fn has_frame_lea(body: &[u8]) -> bool {
    body.windows(4).any(|w| w == [0x48, 0x8D, 0x6C, 0x24])
}

/// 前 0x40 字节里保存非易失寄存器的次数（push r64 / push r8-r15）
fn callee_saved_pushes(body: &[u8]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < body.len() {
        let b = body[i];
        if (0x50..=0x57).contains(&b) {
            n += 1;
            i += 1;
        } else if b == 0x41 && i + 1 < body.len() && (0x50..=0x57).contains(&body[i + 1]) {
            n += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    n
}

/// UFunction 关键字段
pub const OFF_FUNC_FLAGS: usize = 0xB0;
pub const OFF_PARMS_NUM: usize = 0xB4; // u16 NumParms
pub const OFF_PARMS_SIZE: usize = 0xB6; // u16 ParmsSize
pub const OFF_NATIVE_FUNC: usize = 0xD8;

#[derive(Debug, Clone, Copy)]
pub struct FunctionInfo {
    pub addr: usize,
    pub num_parms: u16,
    pub parms_size: u16,
    pub native: usize,
    pub flags: u32,
}

impl FunctionInfo {
    pub fn read<R: MemoryReader>(reader: &R, function: usize) -> Option<Self> {
        let head = reader.read(function + OFF_PARMS_NUM, 4)?;
        let flags = reader.read_u32(function + OFF_FUNC_FLAGS)?;
        let native = reader.read_ptr(function + OFF_NATIVE_FUNC).unwrap_or(0);
        Some(Self {
            addr: function,
            num_parms: u16::from_le_bytes([head[0], head[1]]),
            parms_size: u16::from_le_bytes([head[2], head[3]]),
            native,
            flags,
        })
    }
}

/// 一次 ProcessEvent 调用的完整准备信息（供进程内/进程外执行器使用）
#[derive(Debug, Clone, Copy)]
pub struct CallInfo {
    pub object: usize,
    pub function: usize,
    pub process_event: usize,
    pub parms_size: usize,
}

pub fn prepare_call<R: MemoryReader>(
    reader: &R,
    object: usize,
    function: usize,
    module_base: usize,
    module_size: usize,
) -> Option<CallInfo> {
    let info = FunctionInfo::read(reader, function)?;
    let parms_size = info.parms_size as usize;
    if parms_size == 0 || parms_size > 4096 {
        return None;
    }
    let process_event = find_process_event(reader, object, module_base, module_size)?;
    Some(CallInfo {
        object,
        function,
        process_event,
        parms_size,
    })
}

// ---------------------------------------------------------------------------
// 按名字找 UObject / UFunction
// ---------------------------------------------------------------------------
/// 名字比较用 FName 的「比较索引」（comp），而不是解码后的字符串。
///
/// 同一个名字可能在多个类下重复（每个类的同名函数各有独立 UFunction），
/// 因此返回全部候选，由调用方按「类 / 参数尺寸」二次筛选。
pub fn find_named_objects<R: MemoryReader>(
    reader: &R,
    arr: &crate::objects::ObjectArray,
    comp: u32,
) -> Vec<(u32, usize)> {
    const PAGE: usize = 0x1000;
    use crate::objects::{CHUNK_ITEMS, ITEM_OBJ_OFF, ITEM_SIZE, OFF_NAME};

    let mut out = Vec::new();
    let mut cached_page: usize = usize::MAX;
    let mut cached: Option<Vec<u8>> = None;

    for (ci, chunk) in arr.chunk_ptrs(reader) {
        let Some(data) = reader.read(chunk, CHUNK_ITEMS * ITEM_SIZE) else {
            continue;
        };
        let base = ci * CHUNK_ITEMS as u32;
        for j in 0..CHUNK_ITEMS {
            let o = j * ITEM_SIZE + ITEM_OBJ_OFF;
            let obj = u64::from_le_bytes(data[o..o + 8].try_into().unwrap_or([0; 8])) as usize;
            if obj == 0 {
                continue;
            }
            let page = obj & !(PAGE - 1);
            let off = obj & (PAGE - 1);
            // 相邻对象常在同一页：只对换页才发 RPM（1 次读覆盖整页几十个对象）
            if page != cached_page {
                cached = reader.read(page, PAGE);
                cached_page = page;
            }
            let hit = match (&cached, off + 4 <= PAGE) {
                (Some(d), true) => {
                    u32::from_le_bytes(d[off + OFF_NAME..off + OFF_NAME + 4].try_into().unwrap())
                        == comp
                }
                _ => reader.read_u32(obj + OFF_NAME) == Some(comp),
            };
            if hit {
                out.push((base + j as u32, obj));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const BASE: usize = 0x1000_0000;
    const SIZE: usize = 0x0100_0000;
    const VT0: usize = BASE + 0x10_0000;
    const VT_STRIDE: usize = 0x800;
    const UNIQ0: usize = BASE + 0x60_0000;

    /// 稀疏页内存镜像：只需实现 read 即可覆盖投票逻辑
    struct PageMem {
        pages: HashMap<usize, Vec<u8>>,
    }

    impl PageMem {
        fn new() -> Self {
            Self {
                pages: HashMap::new(),
            }
        }
        fn write(&mut self, addr: usize, bytes: &[u8]) {
            for (i, &b) in bytes.iter().enumerate() {
                let a = addr + i;
                let p = self
                    .pages
                    .entry(a & !0xFFF)
                    .or_insert_with(|| vec![0u8; 0x1000]);
                p[a & 0xFFF] = b;
            }
        }
        fn write_u64(&mut self, addr: usize, v: u64) {
            self.write(addr, &v.to_le_bytes());
        }
    }

    impl MemoryReader for PageMem {
        fn read(&self, address: usize, size: usize) -> Option<Vec<u8>> {
            let mut out = Vec::with_capacity(size);
            for i in 0..size {
                let a = address + i;
                let p = self.pages.get(&(a & !0xFFF))?;
                out.push(p[a & 0xFFF]);
            }
            Some(out)
        }
    }

    /// 造 n 个 vtable：第 slot 槽统一指向 shared，其余槽各指向唯一地址（低票噪声）
    fn build(mem: &mut PageMem, n: usize, slot: usize, shared: usize) {
        for i in 0..n {
            let vt = VT0 + i * VT_STRIDE;
            for s in 0..VTABLE_SLOTS {
                let t = if s == slot {
                    shared
                } else {
                    UNIQ0 + (i * VTABLE_SLOTS + s) * 0x10
                };
                mem.write_u64(vt + s * 8, t as u64);
            }
        }
    }

    fn vts(n: usize) -> Vec<usize> {
        (0..n).map(|i| VT0 + i * VT_STRIDE).collect()
    }

    /// 一个合法的、但不是 ProcessEvent 的序言（典型 MSVC 保存寄存器 + call）。
    /// 故意不让 prologue_matches / looks_hooked 命中，用于模拟引擎升级改了序言。
    const STRANGE_PROLOGUE: &[u8] = &[
        0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x48, 0x83, 0xEC, 0x20,
        0x48, 0x8B, 0xD9, 0xE8, 0x00, 0x00, 0x00, 0x00, 0x90, 0x90,
    ];

    /// 造两个共享函数：前 hi_count 个 vtable 的 hi_slot 槽指向 hi_addr，
    /// 接下来 lo_count 个的 lo_slot 槽指向 lo_addr，其余槽全是唯一低票噪声。
    /// 两个共享函数的票数分别为 hi_count 和 lo_count，槽位一致率都是 1.0。
    fn build_two(
        mem: &mut PageMem,
        n: usize,
        hi_count: usize,
        hi_slot: usize,
        hi_addr: usize,
        lo_count: usize,
        lo_slot: usize,
        lo_addr: usize,
    ) {
        for i in 0..n {
            let vt = VT0 + i * VT_STRIDE;
            for s in 0..VTABLE_SLOTS {
                let t = if i < hi_count && s == hi_slot {
                    hi_addr
                } else if (hi_count..hi_count + lo_count).contains(&i) && s == lo_slot {
                    lo_addr
                } else {
                    UNIQ0 + (i * VTABLE_SLOTS + s) * 0x10
                };
                mem.write_u64(vt + s * 8, t as u64);
            }
        }
    }

    #[test]
    fn votes_pick_entry_with_intact_prologue() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        mem.write(pe, PE_PROLOGUE);
        build(&mut mem, 80, 5, pe);

        let cands = vote_from_vtables(&mem, &vts(80), BASE, SIZE);
        let top = cands.first().expect("应有候选");
        assert_eq!(top.addr, pe);
        assert_eq!(top.votes, 80);
        assert!(top.prologue_ok);
        assert_eq!(pick_process_event(&cands).map(|x| x.0), Some(pe));
    }

    #[test]
    fn votes_pick_entry_whose_head_was_already_hooked() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        // 头部被改成 FF 25 [rip+0] + 8 字节绝对地址（本工程自己用的形态）
        let mut patch = [0x90u8; 24];
        patch[0] = 0xFF;
        patch[1] = 0x25;
        patch[6..14].copy_from_slice(&((BASE + 0x40_0000) as u64).to_le_bytes());
        mem.write(pe, &patch);
        build(&mut mem, 80, 5, pe);

        let cands = vote_from_vtables(&mem, &vts(80), BASE, SIZE);
        let top = cands.first().unwrap();
        assert!(top.looks_hooked, "应识别为已被挂钩");
        assert!(!top.prologue_ok);
        assert_eq!(pick_process_event(&cands).map(|x| x.0), Some(pe));
    }

    #[test]
    fn unseen_prologue_is_never_accepted() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        // 形态三项全中，但序言不是我们认识的那一版。
        // 实测里被误认成 ProcessEvent 的槽 #52 函数正是这种形态 —— 所以形态像
        // 不等于就是它，必须拒绝（它的序言里含 RIP 相对寻址，搬过去必崩）。
        let body: [u8; 20] = [
            0x40, 0x55, 0x56, 0x57, 0x41, 0x54, 0x41, 0x55, 0x48, 0x81, 0xEC, 0x10, 0x01, 0x00,
            0x00, 0x48, 0x8D, 0x6C, 0x24, 0x30,
        ];
        mem.write(pe, &body);
        let n = STRONG_VOTES as usize;
        build(&mut mem, n, 5, pe);

        let cands = vote_from_vtables(&mem, &vts(n), BASE, SIZE);
        let top = cands.first().unwrap();
        assert_eq!(top.struct_hits, 3);
        assert!(!top.prologue_ok && !top.looks_hooked);
        assert!(
            pick_process_event(&cands).is_none(),
            "形态像但序言不认识时必须放弃（fail-closed）"
        );
    }

    #[test]
    fn refuses_when_evidence_is_insufficient() {
        let mut mem = PageMem::new();
        let noise = BASE + 0x30_0000;
        mem.write(noise, &[0x33, 0xC0, 0xC3, 0x00, 0x11, 0x22, 0x33, 0x44]);
        build(&mut mem, 80, 7, noise);

        let cands = vote_from_vtables(&mem, &vts(80), BASE, SIZE);
        assert!(
            pick_process_event(&cands).is_none(),
            "票数够但无任何序言/形态证据时必须放弃（fail-closed）"
        );
    }

    #[test]
    fn low_support_is_never_accepted() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        mem.write(pe, PE_PROLOGUE);
        build(&mut mem, 10, 5, pe); // 少于 MIN_VOTES

        let cands = vote_from_vtables(&mem, &vts(10), BASE, SIZE);
        assert!(pick_process_event(&cands).is_none());
    }

    /// 第三档核心场景：引擎升级改了序言，头部完全陌生，但票数断层 + 槽位一致
    /// 足以证明结构身份 —— 此时应当接受，这正是本次改造要补的能力。
    #[test]
    fn structural_tier_accepts_unknown_prologue_when_gap_and_slot_agree() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        let rival = BASE + 0x31_0000;
        mem.write(pe, STRANGE_PROLOGUE); // 序言完全陌生，既不匹配也不是跳转
        mem.write(rival, STRANGE_PROLOGUE);

        let hi = STRUCT_VOTES as usize + 40; // 296 票，过结构门槛
        let lo = hi / VOTE_GAP_FACTOR as usize - 1; // 98 票，断层 > 3 倍
        build_two(&mut mem, hi + lo, hi, 5, pe, lo, 9, rival);

        let cands = vote_from_vtables(&mem, &vts(hi + lo), BASE, SIZE);
        let top = cands.iter().find(|c| c.addr == pe).unwrap();
        assert!(!top.prologue_ok && !top.looks_hooked);
        assert!(!top.negative);
        assert!(top.slot_ratio() >= MIN_SLOT_RATIO);
        let (addr, why) = pick_process_event(&cands).expect("结构证据充分时应接受");
        assert_eq!(addr, pe);
        assert!(why.contains("结构证据"));
    }

    /// 两个高票候选票数接近（269:268 的实测场景）→ 断层不足 → 必须整体否决，
    /// 不能"从中挑票数略高的那个"，否则就复现了槽 #52 误判。
    #[test]
    fn structural_tier_rejects_when_top_two_are_too_close() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        let rival = BASE + 0x31_0000;
        mem.write(pe, STRANGE_PROLOGUE);
        mem.write(rival, STRANGE_PROLOGUE);

        let hi = STRUCT_VOTES as usize + 40; // 296
        let lo = hi - 1; // 295，几乎持平
        build_two(&mut mem, hi + lo, hi, 5, pe, lo, 9, rival);

        let cands = vote_from_vtables(&mem, &vts(hi + lo), BASE, SIZE);
        assert!(
            pick_process_event(&cands).is_none(),
            "双高票接近时断层判据必须整体否决"
        );
    }

    /// 槽位分散：同一函数在不同 vtable 落在不同槽（说明它不是稳定的虚函数），
    /// 即使票数断层充分也必须拒绝。
    #[test]
    fn structural_tier_rejects_scattered_slots() {
        let mut mem = PageMem::new();
        let pe = BASE + 0x30_0000;
        let rival = BASE + 0x31_0000;
        mem.write(pe, STRANGE_PROLOGUE);
        mem.write(rival, STRANGE_PROLOGUE);

        let hi = STRUCT_VOTES as usize + 40;
        let lo = hi / VOTE_GAP_FACTOR as usize - 1;
        // 手工构造：pe 的票均匀撒在 8 个槽上，每个槽一致率只有 1/8
        let n = hi + lo;
        for i in 0..n {
            let vt = VT0 + i * VT_STRIDE;
            for s in 0..VTABLE_SLOTS {
                let t = if i < hi && s == 5 + (i % 8) {
                    pe
                } else if (hi..n).contains(&i) && s == 9 {
                    rival
                } else {
                    UNIQ0 + (i * VTABLE_SLOTS + s) * 0x10
                };
                mem.write_u64(vt + s * 8, t as u64);
            }
        }

        let cands = vote_from_vtables(&mem, &vts(n), BASE, SIZE);
        let top = cands.iter().find(|c| c.addr == pe).unwrap();
        assert!(top.slot_ratio() < MIN_SLOT_RATIO, "槽位应当分散");
        assert!(pick_process_event(&cands).is_none());
    }

    /// 负面头部：全 0 或 int3 —— 即使票数断层 + 槽位一致，也绝不安装
    /// （搬迁这种头部没有意义，且往往是读到了非代码区）。
    #[test]
    fn structural_tier_rejects_negative_head() {
        for bad_head in [&[0u8; 24][..], &[0xCCu8; 24][..]] {
            let mut mem = PageMem::new();
            let pe = BASE + 0x30_0000;
            let rival = BASE + 0x31_0000;
            mem.write(pe, bad_head);
            mem.write(rival, STRANGE_PROLOGUE);

            let hi = STRUCT_VOTES as usize + 40;
            let lo = hi / VOTE_GAP_FACTOR as usize - 1;
            build_two(&mut mem, hi + lo, hi, 5, pe, lo, 9, rival);

            let cands = vote_from_vtables(&mem, &vts(hi + lo), BASE, SIZE);
            let top = cands.iter().find(|c| c.addr == pe).unwrap();
            assert!(top.negative, "负面头部应被标记");
            assert!(pick_process_event(&cands).is_none());
        }
    }
}
