//! UE5.8 对象表遍历与 FName 解码 —— 纯结构性，零外部数据。
//!
//! ## UE5.8 实测结构（2026-11-16 复核，重要修正）
//!
//! ```text
//! GUObjectArray
//!   +0x00  FUObjectItem**  chunk 指针表
//!   +0x08  (u32 431044, u32 33)          ← 语义未知，勿使用
//!   +0x10  u32 NumChunks     = 7          ← 已分配的 chunk 数
//!   +0x14  u32 MaxChunks     = 33         ← 指针表容量（chunk 惰性分配，故多于 NumChunks）
//!   +0x20  u32 48021（另有 +0x24/+0x28 同量级计数）
//!          ★ 这三个数 **不是** 对象总数：实测 7 个 chunk 里实际有 30 万量级对象。
//!            用它们做容量判断会只扫第一个 chunk，漏掉绝大多数对象。
//!   +0x50  u32 4000   +0x58 指针
//!
//! FUObjectItem (0x18)
//!   +0x00 编码标志（0x4000xxxx）
//!   +0x08 UObject*
//!   +0x10 序列号/簇根下标（**不是** 全局下标，勿用作身份）
//!
//! 每 chunk 槽位数 = 0x10000（65536），已用「vtable 必须落在模块内」逐槽验证。
//! 因此对象的全局下标 = chunk_index * 0x10000 + 槽位。这个下标才是跨进程稳定的身份。
//!
//! UObject
//!   +0x00 vtable  +0x10 ClassPrivate  +0x18 NamePrivate(FName)
//! UStruct::SuperStruct @ +0x40
//!
//! FNamePool
//!   +0x08 [Num:u32|Max:u32]   +0x10 block 指针数组
//! FName 编码: block = comp>>16, byte_offset = (comp & 0xffff) * 2
//! FNameEntry: 2 字节 header（高 10 位 = 长度）+ ASCII

use std::collections::HashMap;

use crate::mem::MemoryReader;

pub const OFF_VTABLE: usize = 0x00;
pub const OFF_CLASS: usize = 0x10;
pub const OFF_NAME: usize = 0x18;
pub const OFF_SUPER: usize = 0x40;

// ---------------------------------------------------------------------------
// FNamePool
// ---------------------------------------------------------------------------
pub struct FNamePool<R: MemoryReader> {
    reader: R,
    pool_addr: usize,
    num_blocks: u32,
    block_cache: HashMap<u32, Option<Vec<u8>>>,
}

impl<R: MemoryReader> FNamePool<R> {
    pub fn new(reader: R, pool_addr: usize) -> Option<Self> {
        let num = reader.read_u32(pool_addr + 8)?;
        if num == 0 || num > 10000 {
            return None;
        }
        Some(Self {
            reader,
            pool_addr,
            num_blocks: num,
            block_cache: HashMap::new(),
        })
    }

    pub fn num_blocks(&self) -> u32 {
        self.num_blocks
    }

    fn block(&mut self, idx: u32) -> Option<&Vec<u8>> {
        if idx >= self.num_blocks {
            return None;
        }
        if !self.block_cache.contains_key(&idx) {
            let ptr = self.reader.read_ptr(self.pool_addr + 0x10 + idx as usize * 8)?;
            let data = if ptr == 0 { None } else { self.reader.read(ptr, 0x20000) };
            self.block_cache.insert(idx, data);
        }
        self.block_cache.get(&idx)?.as_ref()
    }

    pub fn decode(&mut self, comp: u32) -> Option<String> {
        let block = comp >> 16;
        let off = ((comp & 0xFFFF) as usize) * 2;
        let data = self.block(block)?;
        if off + 2 > data.len() {
            return None;
        }
        let header = u16::from_le_bytes([data[off], data[off + 1]]);
        let len = (header >> 6) as usize;
        if len == 0 || len > 100 || off + 2 + len > data.len() {
            return None;
        }
        String::from_utf8(data[off + 2..off + 2 + len].to_vec()).ok()
    }

    /// 在 pool 里搜索字符串，返回其 FName ComparisonIndex（运行时动态，不依赖快照）
    pub fn find_index(&mut self, needle: &[u8]) -> Option<u32> {
        for blk in 0..self.num_blocks {
            if let Some(data) = self.block(blk) {
                if let Some(pos) = data.windows(needle.len()).position(|w| w == needle) {
                    if pos >= 2 {
                        return Some((blk << 16) | (((pos - 2) / 2) as u32 & 0xFFFF));
                    }
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// GUObjectArray
// ---------------------------------------------------------------------------
pub const OFF_CHUNKS: usize = 0x00;
pub const OFF_NUM_CHUNKS: usize = 0x10;
pub const OFF_MAX_CHUNKS: usize = 0x14;
/// 语义未明，禁止用于容量判断（见模块注释）
pub const OFF_UNKNOWN_COUNTS: usize = 0x20;

pub const ITEM_SIZE: usize = 0x18;
pub const ITEM_OBJ_OFF: usize = 0x08;
/// 每 chunk 槽位数（已逐槽验证，非推测）
pub const CHUNK_ITEMS: usize = 0x10000;

pub struct ObjectArray {
    pub addr: usize,
    /// 已分配 chunk 数（+0x10）
    pub num_chunks: u32,
    /// 指针表容量（+0x14）
    pub max_chunks: u32,
    pub chunks_ptr: usize,
    /// 语义未明的三个计数（+0x20/+0x24/+0x28），仅供定位打分与日志
    pub unknown_counts: (u32, u32, u32),
}

impl ObjectArray {
    pub fn new<R: MemoryReader>(reader: &R, addr: usize) -> Option<Self> {
        let chunks_ptr = reader.read_ptr(addr + OFF_CHUNKS)?;
        let num_chunks = reader.read_u32(addr + OFF_NUM_CHUNKS)?;
        let max_chunks = reader.read_u32(addr + OFF_MAX_CHUNKS)?;
        let a = reader.read_u32(addr + OFF_UNKNOWN_COUNTS)?;
        let b = reader.read_u32(addr + OFF_UNKNOWN_COUNTS + 4)?;
        let c = reader.read_u32(addr + OFF_UNKNOWN_COUNTS + 8)?;

        if chunks_ptr == 0
            || max_chunks == 0
            || max_chunks > 4096
            || num_chunks > max_chunks
        {
            return None;
        }
        Some(Self {
            addr,
            num_chunks,
            max_chunks,
            chunks_ptr,
            unknown_counts: (a, b, c),
        })
    }

    pub fn chunk_items(&self) -> usize {
        CHUNK_ITEMS
    }

    /// 理论容量 = chunk 数 × 65536（用于日志，不作为遍历边界）
    pub fn capacity(&self) -> usize {
        self.max_chunks as usize * CHUNK_ITEMS
    }

    /// 非空 chunk 的 (chunk 序号, 表指针)
    pub fn chunk_ptrs<R: MemoryReader>(&self, reader: &R) -> Vec<(u32, usize)> {
        let Some(d) = reader.read(self.chunks_ptr, self.max_chunks as usize * 8) else {
            return Vec::new();
        };
        (0..self.max_chunks as usize)
            .filter_map(|i| {
                let p = u64::from_le_bytes(d[i * 8..i * 8 + 8].try_into().ok()?) as usize;
                if p == 0 { None } else { Some((i as u32, p)) }
            })
            .collect()
    }

    /// 列出全部对象槽：(全局下标, 对象地址)
    ///
    /// 只做 7 次大块 RPM（每 chunk 一次 1.5 MB），不做任何逐对象读取，
    /// 因此这一步在 30 万对象量级下也是毫秒级。
    pub fn items<R: MemoryReader>(&self, reader: &R) -> Vec<(u32, usize)> {
        let mut out = Vec::with_capacity(self.capacity() / 2);
        for (ci, chunk) in self.chunk_ptrs(reader) {
            let Some(data) = reader.read(chunk, CHUNK_ITEMS * ITEM_SIZE) else {
                continue;
            };
            let base = ci * CHUNK_ITEMS as u32;
            for j in 0..CHUNK_ITEMS {
                let o = j * ITEM_SIZE + ITEM_OBJ_OFF;
                let obj = u64::from_le_bytes(
                    data[o..o + 8].try_into().unwrap_or([0; 8]),
                ) as usize;
                if obj != 0 {
                    out.push((base + j as u32, obj));
                }
            }
        }
        out
    }

    /// 遍历所有对象，回调 (全局下标, 对象地址, ClassPrivate)
    pub fn for_each_indexed<R: MemoryReader, F: FnMut(u32, usize, usize)>(
        &self,
        reader: &R,
        mut callback: F,
    ) {
        for (index, obj) in self.items(reader) {
            if let Some(cls) = reader.read_ptr(obj + OFF_CLASS) {
                if cls != 0 {
                    callback(index, obj, cls);
                }
            }
        }
    }

    pub fn for_each<R: MemoryReader, F: FnMut(usize, usize)>(&self, reader: &R, mut cb: F) {
        self.for_each_indexed(reader, |_, obj, cls| cb(obj, cls));
    }

    /// 通过下标取对象地址（IPC 身份校验用）
    pub fn object_at<R: MemoryReader>(&self, reader: &R, index: u32) -> Option<usize> {
        let ci = index / CHUNK_ITEMS as u32;
        let j = index % CHUNK_ITEMS as u32;
        if ci >= self.max_chunks {
            return None;
        }
        let chunk = reader.read_ptr(self.chunks_ptr + ci as usize * 8)?;
        if chunk == 0 {
            return None;
        }
        let obj = reader.read_ptr(chunk + j as usize * ITEM_SIZE + ITEM_OBJ_OFF)?;
        if obj == 0 { None } else { Some(obj) }
    }

    /// 反查对象的全局下标（代价 O(n)，仅调试用）
    pub fn index_of<R: MemoryReader>(&self, reader: &R, target: usize) -> Option<u32> {
        self.items(reader)
            .into_iter()
            .find(|&(_, obj)| obj == target)
            .map(|(i, _)| i)
    }

    pub fn class_name_comp<R: MemoryReader>(reader: &R, class_addr: usize) -> Option<u32> {
        reader.read_u32(class_addr + OFF_NAME)
    }
}
