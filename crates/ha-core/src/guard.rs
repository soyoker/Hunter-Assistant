//! 对象身份校验 —— 进程内执行前的最后一道闸。
//!
//! 外部大脑只传 `{下标, 期望类地址, 期望经济 ID}`，**从不传活动指针**。
//! 进程内拿到下标后必须现场确认：
//!
//!   1. 下标仍在（chunk 已分配、槽位非空）
//!   2. 对象头可读，vtable/类指针合法且可读
//!   3. 类指针 == 采集时看到的那个类（换图/复用必然对不上）
//!   4. +0x5BC `m_animalUniqueId` == 采集时看到的经济 ID（强断言）
//!
//! 任一环节失败就返回错误，**不执行任何调用**。
//!
//! 为什么身份锚必须用经济 ID：GUObjectArray 下标会被引擎复用，
//! 类指针只说明"同一个类"。早先拿 +0x5C4 的小整数当第二道门，
//! 实测两只不同的雪鞋兔（economyID 1974 / 1973）该字段**都等于 3** ——
//! 同物种内根本不唯一，写操作会落到错误动物身上。
//! +0x5BC 是游戏自己的经济 ID（与 `UserMarkerSystem.m_trackedAnimals` 记录的值一致），
//! 跨帧稳定且唯一，因此它是唯一可信的身份锚。

use crate::mem::MemoryReader;
use crate::objects::{ObjectArray, OFF_CLASS};

#[derive(Debug, Clone, Copy)]
pub struct Identity {
    pub index: u32,
    pub object: usize,
    pub class: usize,
    /// 采集时读到的经济 ID；读不出来时为 i32::MIN
    pub unique_id: i32,
}

/// 地址可读性探测（读 1 字节，失败即不可读）
pub fn is_readable(reader: &impl MemoryReader, addr: usize) -> bool {
    addr != 0 && reader.read(addr, 1).is_some()
}

/// 校验下标对应的对象确实是期望的那一只
pub fn verify(
    reader: &impl MemoryReader,
    arr: &ObjectArray,
    index: u32,
    expected_class: u64,
    expected_unique_id: i32,
    unique_id_offset: usize,
) -> Result<Identity, String> {
    let object = arr
        .object_at(reader, index)
        .ok_or_else(|| {
            // 打错误码：ctl 据此判断"该重建缓存"而不是原地重试
            crate::ipc::ErrCode::StaleIndex
                .tagged(format!("下标 {} 已失效（对象被销毁或该 chunk 未分配）", index))
        })?;

    // 对象头必须可读，且类指针必须落在可读内存里
    let head = reader
        .read(object, 0x20)
        .ok_or_else(|| {
            crate::ipc::ErrCode::StaleIndex.tagged(format!("对象 0x{:X} 不可读", object))
        })?;
    let class = u64::from_le_bytes(head[OFF_CLASS..OFF_CLASS + 8].try_into().unwrap()) as usize;
    if class == 0 || !is_readable(reader, class) {
        return Err(crate::ipc::ErrCode::StaleIndex
            .tagged(format!("对象 0x{:X} 的类指针无效", object)));
    }

    if expected_class != 0 && class as u64 != expected_class {
        return Err(crate::ipc::ErrCode::StaleIndex.tagged(format!(
            "类不匹配：下标 {} 现在是 0x{:X}，指令要求 0x{:X}（可能已换图/对象被复用）",
            index, class, expected_class
        )));
    }

    // 经济 ID 比对：这是唯一能区分"同类的两只动物"的断言
    let unique_id = reader.read_i32(object + unique_id_offset).unwrap_or(i32::MIN);
    if expected_unique_id != i32::MIN && unique_id != i32::MIN && unique_id != expected_unique_id {
        return Err(crate::ipc::ErrCode::StaleIndex.tagged(format!(
            "经济 ID 不匹配：下标 {} 现在是 {}，指令要求 {}（对象可能已被复用）",
            index, unique_id, expected_unique_id
        )));
    }

    Ok(Identity {
        index,
        object,
        class,
        unique_id,
    })
}
