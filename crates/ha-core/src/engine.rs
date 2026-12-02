//! 引擎接入层 —— 一次性完成「附着进程 + 结构化定位 + 对象/FName 视图」。
//!
//! 外部大脑的所有能力都从这里起步：不读 jmap / offsets.json / 任何快照数据，
//! 全部靠 locator 的结构指纹与对象的自洽关系现场推导。

use std::sync::Arc;

use crate::locator::{self, Located};
use crate::mem::Process;
use crate::objects::{FNamePool, ObjectArray};

pub struct Engine {
    pub proc: Arc<Process>,
    pub image: Vec<u8>,
    pub located: Located,
    pub fname_to_string: usize,
    pub fname_pool: usize,
    pub objects: ObjectArray,
}

impl Engine {
    /// 附着正在运行的游戏并完成全部定位
    pub fn attach() -> Result<Engine, String> {
        let proc = Arc::new(Process::attach_game()?);
        Engine::from_process(proc)
    }

    pub fn from_process(proc: Arc<Process>) -> Result<Engine, String> {
        let image = proc.read_image().ok_or("读取模块镜像失败")?;
        let base = proc.module.base;

        let located = locator::locate_guobject_array(&image, base)
            .ok_or("GUObjectArray 定位失败：没有候选通过结构指纹")?;

        // FName 定位分两步，每步都取全部候选而不是第一个：
        //
        // 旧实现是 `.position()` 第一个序言 + 第一个 LEA，判据只有「目标 +8 的 num 在
        // 2..10000」——随便一个 int 数组都可能满足。一旦编译器改了序言等价形式、
        // 或前 0x80 字节里出现别的 LEA，就会**静默定位到错地址**：报成功，名字全乱。
        //
        // 现在用 `fname(0) == "None"`（UE 硬约定）做结构自检来**优选**。
        // 关键：自检只用于优选，全部候选都过不了时退回第一个候选 + 告警 ——
        // 绝不能因为自检没过就让整个引擎起不来，那是把"能跑"变成"不能跑"。
        let fn_candidates = crate::fname::locate_fname_to_string_all(&image, base);
        let fname_to_string = *fn_candidates
            .first()
            .ok_or("FName::ToString 定位失败：序言未匹配")?;

        let mut picked: Option<usize> = None;
        let mut fallback: Option<usize> = None;
        let mut tried = 0usize;
        'outer: for &fn_addr in &fn_candidates {
            for pool in crate::fname::pool_candidates(&image, base, fn_addr) {
                tried += 1;
                if fallback.is_none() {
                    fallback = Some(pool);
                }
                if crate::fname::verify_pool(proc.clone(), pool) {
                    picked = Some(pool);
                    break 'outer;
                }
            }
        }
        let fname_pool = match picked {
            Some(p) => p,
            None => {
                let p = fallback.ok_or("FNamePool 定位失败：LEA 目标不像 FNamePool")?;
                eprintln!(
                    "[FNamePool 告警] {} 个候选全部未通过 fname(0)==\"None\" 自检，\
                     退回首个候选 0x{:X}。若名字解码异常，多半是游戏更新改了 \
                     FName::ToString 的序言或 FNamePool 布局。",
                    tried, p
                );
                p
            }
        };

        let objects = ObjectArray::new(&*proc, located.guobject_array)
            .ok_or("GUObjectArray 结构非法（chunk 指针/计数自检失败）")?;

        Ok(Engine {
            proc,
            image,
            located,
            fname_to_string,
            fname_pool,
            objects,
        })
    }

    pub fn base(&self) -> usize {
        self.proc.module.base
    }

    pub fn image_size(&self) -> usize {
        self.proc.module.image_size.max(self.proc.module.size)
    }

    /// 新建一个 FName 解码器（持有 Arc 句柄，可移动进扫描逻辑）
    pub fn names(&self) -> Option<FNamePool<Arc<Process>>> {
        FNamePool::new(self.proc.clone(), self.fname_pool)
    }

    /// 对象的类名（带缓存的一步读）
    pub fn object_class_name<R: crate::mem::MemoryReader>(
        &self,
        reader: &R,
        names: &mut FNamePool<Arc<Process>>,
        object: usize,
    ) -> Option<String> {
        let cls = reader.read_ptr(object + crate::objects::OFF_CLASS)?;
        let comp = ObjectArray::class_name_comp(reader, cls)?;
        names.decode(comp)
    }

    /// 对象自身的名字（FName @ +0x18）
    pub fn object_name(
        &self,
        reader: &impl crate::mem::MemoryReader,
        names: &mut FNamePool<Arc<Process>>,
        object: usize,
    ) -> Option<String> {
        let comp = reader.read_u32(object + crate::objects::OFF_NAME)?;
        names.decode(comp)
    }
}
