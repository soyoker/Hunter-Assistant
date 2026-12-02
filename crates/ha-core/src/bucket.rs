//! 按类分桶的对象索引 —— 取代全表三重复查，是「外部大脑」的采集底座。
//!
//! 关键洞察（旧项目走通但没抽象出来的东西）：
//!   - UClass 对象的 **自身 FName(+0x18)** 才是类名（如 `BP_Animal_C`），
//!     而它的 ClassPrivate 指向元类（`BlueprintGeneratedClass`）。
//!     用「元类 == Class」过滤蓝图类会把真实动物类全部漏掉。
//!   - 因此先全量分桶拿到唯一类集合，再沿 `SuperStruct(+0x40)` 链做 is_a 判定。
//!
//! ## 增量刷新的实现要点（2026-11-16）
//!
//! 全量重建的代价集中在 `class_of_batch`：38.9 万对象 → 约 9.5 万次页读取，实测 250–300 ms。
//! 但绝大多数对象两轮之间根本没变。于是做了两级缓存：
//!
//! 1. **槽位对齐缓存**：`chunks[ci].obj[j] / .cls[j]` 与对象表逐槽一一对应。
//!    每轮只需整块读 7 个 chunk（实测 8 ms），逐槽比对对象指针即可知道谁变了。
//!    这一步刻意**不用 HashMap**：39 万条插入本身就要 60–80 ms，比读内存还贵。
//! 2. **派生集合缓存**：按基类缓存 `is_a` 结果，只有出现新类时才失效。
//!
//! 稳态实测：一轮 15–25 ms（读表 8 ms + 变化对象补读类指针 + 索引维护）。
//! 一次性的 `class_of_batch` 只在首轮或大量对象新建时发生。

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::mem::MemoryReader;
use crate::objects::{ObjectArray, CHUNK_ITEMS, ITEM_OBJ_OFF, ITEM_SIZE, OFF_CLASS, OFF_SUPER};

/// 一轮刷新相对上一轮的差异
#[derive(Debug, Clone, Copy, Default)]
pub struct Delta {
    /// 新出现的下标（对象被创建 / 槽位从空变非空）
    pub added: usize,
    /// 消失的下标（对象被销毁）
    pub removed: usize,
    /// 下标不变但对象地址变了（槽位被复用）
    pub reused: usize,
    /// 本轮实际读了多少个对象的类指针（稳态应接近 0）
    pub class_reads: usize,
    /// 本轮是否重建过派生集合缓存
    pub derived_rebuilt: bool,
    /// 读对象表（7 次大块 RPM）耗时
    pub items_ms: f64,
    /// 维护实例索引耗时
    pub index_ms: f64,
    pub elapsed_ms: f64,
}

impl Delta {
    pub fn is_clean(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.reused == 0
    }

    pub fn summary(&self) -> String {
        format!(
            "+{} -{} 复用{} 读类{} 读表{:.0} 索引{:.0}",
            self.added, self.removed, self.reused, self.class_reads, self.items_ms, self.index_ms
        )
    }
}

/// 单个 chunk 的槽位缓存，与对象表逐槽对齐
struct ChunkCache {
    obj: Vec<usize>,
    cls: Vec<usize>,
}

impl ChunkCache {
    fn new() -> Self {
        ChunkCache {
            obj: vec![0; CHUNK_ITEMS],
            cls: vec![0; CHUNK_ITEMS],
        }
    }
}

/// 类集合与实例索引
pub struct ClassBuckets {
    /// 类对象地址 → [(全局下标, 对象地址)]
    pub by_class: HashMap<usize, Vec<(u32, usize)>>,
    /// 类对象地址 → 类名（取自类对象自身 FName）
    pub class_name: HashMap<usize, String>,
    /// 类对象地址 → 元类名（Class / BlueprintGeneratedClass / ...）
    pub meta_name: HashMap<usize, String>,
    pub total_objects: usize,
    pub elapsed_ms: f64,
    /// chunk 序号 → 槽位缓存（惰性分配）
    chunks: Vec<Option<ChunkCache>>,
    /// 基类 → 派生类集合（出现新类时整表失效）
    derived_cache: HashMap<usize, HashSet<usize>>,
    /// 读 chunk 用的复用缓冲（65536 × 24 B ≈ 1.5 MB）。
    /// 以前每次 `read` 都新分配一份，7 个 chunk × 4 次/秒 = 42 MB/s 的往返，
    /// 峰值与堆碎片都被这一件事撑起来。
    scratch: Vec<u8>,
    pub last_delta: Delta,
}

impl ClassBuckets {
    pub fn new() -> Self {
        ClassBuckets {
            by_class: HashMap::new(),
            class_name: HashMap::new(),
            meta_name: HashMap::new(),
            total_objects: 0,
            elapsed_ms: 0.0,
            chunks: Vec::new(),
            derived_cache: HashMap::new(),
            scratch: vec![0u8; CHUNK_ITEMS * ITEM_SIZE],
            last_delta: Delta::default(),
        }
    }

    /// 全量构建（等价于「空缓存 + 一次刷新」）
    pub fn build(
        proc: &impl MemoryReader,
        names: &mut crate::objects::FNamePool<impl MemoryReader>,
        arr: &ObjectArray,
    ) -> ClassBuckets {
        let mut b = ClassBuckets::new();
        b.update(proc, names, arr);
        b
    }

    /// 增量刷新：逐槽比对，只对变化的对象读类指针
    pub fn update(
        &mut self,
        proc: &impl MemoryReader,
        names: &mut crate::objects::FNamePool<impl MemoryReader>,
        arr: &ObjectArray,
    ) {
        let t0 = Instant::now();
        let ptrs = arr.chunk_ptrs(proc);

        let mut total = 0usize;
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut reused = 0usize;
        let mut misses: Vec<(u32, usize)> = Vec::new();
        let mut drops: Vec<(u32, usize)> = Vec::new();
        let mut live: Vec<u32> = Vec::with_capacity(ptrs.len());

        let mut scratch = std::mem::take(&mut self.scratch);
        if scratch.len() != CHUNK_ITEMS * ITEM_SIZE {
            scratch.resize(CHUNK_ITEMS * ITEM_SIZE, 0);
        }

        for &(ci, ptr) in &ptrs {
            live.push(ci);
            if !proc.read_into(ptr, &mut scratch) {
                continue;
            }
            let data = &scratch;
            if self.chunks.len() <= ci as usize {
                self.chunks.resize_with(ci as usize + 1, || None);
            }
            let cc = self.chunks[ci as usize].get_or_insert_with(ChunkCache::new);
            let base = ci * CHUNK_ITEMS as u32;

            for j in 0..CHUNK_ITEMS {
                let o = j * ITEM_SIZE + ITEM_OBJ_OFF;
                let obj = u64::from_le_bytes(data[o..o + 8].try_into().unwrap_or([0; 8])) as usize;
                let old = cc.obj[j];
                if obj == old {
                    if obj != 0 {
                        total += 1;
                    }
                    continue;
                }
                let index = base + j as u32;
                if old != 0 {
                    // 老对象消失或被复用
                    if obj == 0 {
                        removed += 1;
                    } else {
                        reused += 1;
                    }
                    if cc.cls[j] != 0 {
                        drops.push((index, cc.cls[j]));
                    }
                    cc.obj[j] = 0;
                    cc.cls[j] = 0;
                } else {
                    added += 1;
                }
                if obj != 0 {
                    total += 1;
                    cc.obj[j] = obj;
                    misses.push((index, obj));
                }
            }
        }

        // chunk 指针被收回（换图/释放）→ 整块下线
        for ci in 0..self.chunks.len() {
            if live.contains(&(ci as u32)) {
                continue;
            }
            let Some(cc) = self.chunks[ci].take() else {
                continue;
            };
            let base = ci as u32 * CHUNK_ITEMS as u32;
            for j in 0..CHUNK_ITEMS {
                if cc.obj[j] != 0 {
                    removed += 1;
                    if cc.cls[j] != 0 {
                        drops.push((base + j as u32, cc.cls[j]));
                    }
                }
            }
        }

        // 统一摘除已消失的实例（延后执行，避免与 chunk 缓存的可变借用冲突）
        for (index, cls) in drops {
            self.drop_index(index, cls);
        }

        let items_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t_index = Instant::now();

        // 只对变化的对象读类指针（页批量）
        let class_reads = misses.len();
        if !misses.is_empty() {
            let classes = class_of_batch(proc, &misses);
            let mut new_classes: HashSet<usize> = HashSet::new();
            for (k, &(index, obj)) in misses.iter().enumerate() {
                let cls = classes[k];
                let ci = (index / CHUNK_ITEMS as u32) as usize;
                let j = (index % CHUNK_ITEMS as u32) as usize;
                if let Some(cc) = self.chunks.get_mut(ci).and_then(|c| c.as_mut()) {
                    cc.cls[j] = cls;
                }
                if cls != 0 {
                    self.by_class.entry(cls).or_default().push((index, obj));
                    if !self.class_name.contains_key(&cls) {
                        new_classes.insert(cls);
                    }
                }
            }

            // 新出现的类：解码类名 / 元类名
            for cls in new_classes {
                if let Some(comp) = proc.read_u32(cls + crate::objects::OFF_NAME) {
                    if let Some(s) = names.decode(comp) {
                        self.class_name.insert(cls, s);
                    }
                }
                if let Some(meta) = proc.read_ptr(cls + OFF_CLASS) {
                    if let Some(comp) = proc.read_u32(meta + crate::objects::OFF_NAME) {
                        if let Some(s) = names.decode(comp) {
                            self.meta_name.insert(cls, s);
                        }
                    }
                }
            }
        }

        // 有新对象就可能带来新类 → 派生集合缓存保守失效（下次 is_a 重算一次）
        let derived_rebuilt = added + reused > 0;
        if derived_rebuilt {
            self.derived_cache.clear();
        }

        self.scratch = scratch;
        self.total_objects = total;
        self.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.last_delta = Delta {
            added,
            removed,
            reused,
            class_reads,
            derived_rebuilt,
            items_ms,
            index_ms: t_index.elapsed().as_secs_f64() * 1000.0,
            elapsed_ms: self.elapsed_ms,
        };
    }

    /// 从实例索引里摘掉一个下标（线性查找，只在对象变化时调用）
    fn drop_index(&mut self, index: u32, cls: usize) {
        if cls == 0 {
            return;
        }
        if let Some(v) = self.by_class.get_mut(&cls) {
            if let Some(pos) = v.iter().position(|&(i, _)| i == index) {
                v.swap_remove(pos);
            }
            if v.is_empty() {
                self.by_class.remove(&cls);
            }
        }
    }

    pub fn class_count(&self) -> usize {
        self.by_class.len()
    }

    pub fn instances_of(&self, class: usize) -> usize {
        self.by_class.get(&class).map(|v| v.len()).unwrap_or(0)
    }

    /// 按类名精确查找类对象地址
    pub fn find_class(&self, name: &str) -> Vec<usize> {
        self.class_name
            .iter()
            .filter(|(_, n)| n.as_str() == name)
            .map(|(c, _)| *c)
            .collect()
    }

    /// 沿 SuperStruct 链判断 derived 是否继承自 base（含自身）
    pub fn is_a(proc: &impl MemoryReader, derived: usize, base: usize, max_depth: usize) -> bool {
        let mut cur = derived;
        for _ in 0..max_depth {
            if cur == base {
                return true;
            }
            match proc.read_ptr(cur + OFF_SUPER) {
                Some(next) if next != 0 && next != cur => cur = next,
                _ => return false,
            }
        }
        false
    }

    /// 给定基类，找出所有派生类（不带缓存）
    pub fn derived_classes(&self, proc: &impl MemoryReader, base: usize) -> HashSet<usize> {
        self.by_class
            .keys()
            .copied()
            .filter(|&cls| Self::is_a(proc, cls, base, 64))
            .collect()
    }

    /// 带缓存的派生集合：稳态零读，只在出现新类时重算一次
    pub fn derived_classes_cached(
        &mut self,
        proc: &impl MemoryReader,
        base: usize,
    ) -> HashSet<usize> {
        if let Some(set) = self.derived_cache.get(&base) {
            return set.clone();
        }
        let set = self.derived_classes(proc, base);
        self.derived_cache.insert(base, set.clone());
        set
    }

    /// 派生类名清单（按实例数降序）
    pub fn derived_names(&self, derived: &HashSet<usize>) -> Vec<(String, usize)> {
        let mut v: Vec<(String, usize)> = derived
            .iter()
            .map(|&c| {
                (
                    self.class_name.get(&c).cloned().unwrap_or_else(|| "?".into()),
                    self.instances_of(c),
                )
            })
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    }

    /// 实例数最多的若干类（诊断用）
    pub fn top_classes(&self, n: usize) -> Vec<(String, String, usize)> {
        let mut v: Vec<(String, String, usize)> = self
            .by_class
            .iter()
            .map(|(&c, objs)| {
                (
                    self.class_name.get(&c).cloned().unwrap_or_else(|| "?".into()),
                    self.meta_name.get(&c).cloned().unwrap_or_else(|| "?".into()),
                    objs.len(),
                )
            })
            .collect();
        v.sort_by(|a, b| b.2.cmp(&a.2));
        v.truncate(n);
        v
    }
}

impl Default for ClassBuckets {
    fn default() -> Self {
        Self::new()
    }
}

/// 批量读取对象的 ClassPrivate（+0x10）。
///
/// 按对象地址排序后整页读取，把「每对象一次 RPM」压成「每 4KB 页一次 RPM」。
/// 返回与 `items` 同序的类指针数组。
fn class_of_batch<R: MemoryReader>(reader: &R, items: &[(u32, usize)]) -> Vec<usize> {
    const PAGE: usize = 0x1000;
    let mut out = vec![0usize; items.len()];
    if items.is_empty() {
        return out;
    }

    let mut order: Vec<u32> = (0..items.len() as u32).collect();
    order.sort_unstable_by_key(|&i| items[i as usize].1);

    let mut k = 0usize;
    while k < order.len() {
        let page = items[order[k] as usize].1 & !(PAGE - 1);
        let mut e = k + 1;
        while e < order.len() && (items[order[e] as usize].1 & !(PAGE - 1)) == page {
            e += 1;
        }
        let page_data = reader.read(page, PAGE);
        for &i in &order[k..e] {
            let obj = items[i as usize].1;
            let off = obj - page;
            // 对象头 0x20；只要 +0x18 不越出本页就能在页内直接取
            let cls = match (&page_data, off + 0x18 <= PAGE) {
                (Some(d), true) => {
                    u64::from_le_bytes(d[off + OFF_CLASS..off + OFF_CLASS + 8].try_into().unwrap())
                        as usize
                }
                _ => reader.read_ptr(obj + OFF_CLASS).unwrap_or(0),
            };
            out[i as usize] = cls;
        }
        k = e;
    }
    out
}

/// 类自身或任一祖先的类名是否等于 `want`（沿 `SuperStruct` 上溯，最多 32 层）。
///
/// 这个判断 ctl 与 agent 两侧都要用（函数白名单、接收者类校验），
/// 早期各写了一份：ctl 用硬编码 `0x18 / 0x40`，agent 用 `OFF_NAME / OFF_SUPER`。
/// 两者语义相同，但维护点分散 —— 改一处忘一处，正好是"参数顺序写反"那类
/// 静默错误的高发区（`is_a` 的 derived/base 顺序就踩过）。
///
/// 收拢到这里，两侧都只留一行调用。
pub fn class_chain_has(
    proc: &impl MemoryReader,
    names: &mut crate::objects::FNamePool<std::sync::Arc<crate::mem::Process>>,
    class: usize,
    want: &str,
) -> bool {
    let mut cur = class;
    for _ in 0..32 {
        if cur == 0 {
            return false;
        }
        if proc
            .read_u32(cur + crate::objects::OFF_NAME)
            .and_then(|c| names.decode(c))
            .as_deref()
            == Some(want)
        {
            return true;
        }
        match proc.read_ptr(cur + OFF_SUPER) {
            Some(next) if next != 0 && next != cur => cur = next,
            _ => return false,
        }
    }
    false
}
