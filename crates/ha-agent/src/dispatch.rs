//! 游戏线程投递器 —— 把「进程外发来的调用请求」送到游戏线程上执行。
//!
//! 结构是经典的单槽信箱：
//!
//! ```text
//! 工作线程(IPC)                        游戏线程(ProcessEvent 钩子)
//!   submit_and_wait()                    detour()
//!     ├ 造 Job{obj,func,parms}             ├ 记录线程命中次数，认出游戏线程
//!     ├ PENDING.store(job)                 ├ PENDING.swap(null) 抢到 Job
//!     ├ WaitForSingleObject(event)  ←──┐   ├ 经跳板调用原 ProcessEvent
//!     └ 超时则标记 abandoned 并放弃     └── SetEvent(event)
//! ```
//!
//! 关键约束：
//!   - detour 里**只会**做原子读写和一次转发调用，不分配内存、不加锁、不 panic；
//!   - 超时的 Job 不释放，标记 `abandoned` 后泄漏（约百字节），
//!     绝不让游戏线程拿到一个已释放的指针 —— 宁可漏内存，不可野指针；
//!   - 只有识别出游戏线程（ProcessEvent 命中最多的那个线程）才执行，
//!     绝不从工作线程直接调 ProcessEvent。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThreadId, SetEvent, WaitForSingleObject,
};

use ha_core::objects::OFF_CLASS;

use crate::hook;

/// 排队期间要复验的身份：目标对象、它的类、它的经济 ID。
///
/// 工作线程上的 `guard::verify` 已经校验过一次，但那之后还要**排队**——
/// 游戏线程卡住时（加载 / 换图 / 主线程长任务）这段能拉到几秒甚至十几秒。
/// 期间动物可能已经销毁、下标被别的同类对象复用，我们手里那个
/// "当时是对的" 的地址就变成了悬空指针。
///
/// 现场代价：游戏在 `ProcessEvent` 里解 FName 时读到索引 0xFFFF、
/// 名称池块为 0，`mov rax,[rdi]` 打在 `0x17FFE8` 上崩溃
/// （`0x17FFE8 = 24 × 0xFFFF`）。所以复验放到**真正调用前一刻**，
/// 在游戏线程上做，窗口缩到几条指令。
#[derive(Clone, Copy, Debug)]
pub struct Verify {
    pub object: u64,
    pub class: u64,
    /// `i32::MIN` = 目标没有经济 ID（如标记对象），只比对类
    pub uid: i32,
    pub uid_off: usize,
}

/// 游戏线程上的复验：读对象头 + 经济 ID。
///
/// 用 `ReadProcessMemory` 读自己进程而不是直接解引用 —— 对象若已随堆块释放，
/// 直接解引用会把执行器自己送进 AV；RPM 只会返回失败。
unsafe fn still_alive(v: Verify) -> bool {
    let proc = GetCurrentProcess();
    let mut head = [0u8; 0x20];
    let mut got = 0usize;
    let ok = ReadProcessMemory(
        proc,
        v.object as *const c_void,
        head.as_mut_ptr() as *mut c_void,
        head.len(),
        &mut got,
    );
    if ok == 0 || got != head.len() {
        return false;
    }
    let class = u64::from_le_bytes(head[OFF_CLASS..OFF_CLASS + 8].try_into().unwrap());
    if v.class != 0 && class != v.class {
        return false;
    }

    if v.uid != i32::MIN {
        let mut b = [0u8; 4];
        let mut g = 0usize;
        let ok = ReadProcessMemory(
            proc,
            (v.object as usize + v.uid_off) as *const c_void,
            b.as_mut_ptr() as *mut c_void,
            b.len(),
            &mut g,
        );
        if ok == 0 || g != b.len() {
            return false;
        }
        let uid = i32::from_le_bytes(b);
        if uid != i32::MIN && uid != v.uid {
            return false;
        }
    }
    true
}

/// 一次待执行的 ProcessEvent 调用
pub struct Job {
    pub object: u64,
    pub function: u64,
    pub parms: *mut u8,
    pub parms_len: usize,
    /// 参数缓冲区**所有权**：Job 活着，这块内存就活着。
    ///
    /// 这一条是踩过崩溃才补上的：参数缓冲区原来由调用方（`exec` 里的局部
    /// `Vec`）持有，超时返回时它随栈一起释放；可游戏线程这时**可能仍在
    /// `ProcessEvent` 里往这块内存写返回值** —— 于是写进已释放的堆块，
    /// 表现为随机的 `EXCEPTION_ACCESS_VIOLATION`（读到 0x17ffe8 这类
    /// "基址接近 0 + 小偏移" 的地址），事后完全看不出是我们干的。
    ///
    /// 现在所有权跟着 Job 走：正常完成时随 Job 一起释放；超时被泄漏时
    /// 也一起泄漏（每次几百字节）—— 和 `abandoned` 的取舍一样，
    /// **宁可漏内存，不可野指针**。
    #[allow(dead_code)] // 只为"活着"存在，不读它
    keepalive: std::sync::Arc<Vec<u8>>,
    /// 调用前在游戏线程上复验身份；`None` 表示不适用（如子系统接收者）
    verify: Option<Verify>,
    done: HANDLE,
    pub ok: AtomicBool,
    /// 复验失败：目标已失效，**没有执行**任何调用
    pub stale: AtomicBool,
    pub executed_by: AtomicU32,
    pub abandoned: AtomicBool,
}

unsafe impl Send for Job {}
unsafe impl Sync for Job {}

/// 单槽信箱（同一时刻只允许一条在途调用）
static PENDING: AtomicPtr<Job> = AtomicPtr::new(std::ptr::null_mut());
/// 抢到 Job 的线程 id（诊断用）
pub static LAST_EXEC_TID: AtomicU32 = AtomicU32::new(0);

/// 线程命中统计：找出「谁才是游戏线程」
const SLOTS: usize = 64;
static TID: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
static HITS: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
static GAME_TID: AtomicU32 = AtomicU32::new(0);
static BEST_HITS: AtomicU32 = AtomicU32::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

/// detour 每次命中都会调用：只做原子操作，必须极致轻量
pub fn note_call() {
    let tid = unsafe { GetCurrentThreadId() };
    let slot = (tid as usize) & (SLOTS - 1);

    if TID[slot].load(Ordering::Relaxed) != tid {
        TID[slot].store(tid, Ordering::Relaxed);
        HITS[slot].store(0, Ordering::Relaxed);
    }
    let n = HITS[slot].fetch_add(1, Ordering::Relaxed) + 1;
    CALLS.fetch_add(1, Ordering::Relaxed);

    // 命中最多的线程 = 游戏线程（第一次跨过阈值时确定，之后只允许被更强的候选替换）
    if n > BEST_HITS.load(Ordering::Relaxed) {
        BEST_HITS.store(n, Ordering::Relaxed);
        GAME_TID.store(tid, Ordering::Relaxed);
    }
}

pub fn game_thread() -> u32 {
    GAME_TID.load(Ordering::Relaxed)
}

pub fn total_calls() -> usize {
    CALLS.load(Ordering::Relaxed)
}

/// detour 每次命中都会调用：若信箱里有活且当前就是游戏线程，就地执行
pub fn service() {
    if PENDING.load(Ordering::Relaxed).is_null() {
        return;
    }
    let game = GAME_TID.load(Ordering::Relaxed);
    if game == 0 || unsafe { GetCurrentThreadId() } != game {
        return;
    }
    let job = PENDING.swap(std::ptr::null_mut(), Ordering::AcqRel);
    if job.is_null() {
        return;
    }
    unsafe {
        let job = &*job;
        if job.abandoned.load(Ordering::Acquire) {
            // 发起方已放弃：什么都不做，内存由发起方决定是否回收
            return;
        }
        // 真正调用前的最后一次复验：对象可能在我们排队期间就被销毁/复用了
        if let Some(v) = job.verify {
            if !still_alive(v) {
                job.stale.store(true, Ordering::Release);
                SetEvent(job.done);
                return;
            }
        }
        let tramp = hook::TRAMPOLINE.load(Ordering::Acquire);
        if tramp != 0 {
            type PeFn = unsafe extern "system" fn(u64, u64, u64) -> u64;
            let f: PeFn = std::mem::transmute(tramp);
            let _ = job.parms_len;
            f(job.object, job.function, job.parms as u64);
            job.ok.store(true, Ordering::Release);
        }
        LAST_EXEC_TID.store(GetCurrentThreadId(), Ordering::Relaxed);
        SetEvent(job.done);
    }
}

/// 从工作线程发起一次调用，阻塞等待游戏线程执行完毕。
///
/// 返回 Err 表示**没有执行**（超时 / 钩子未装 / 被放弃），调用方应原样回报给用户。
pub fn call_on_game_thread(
    object: u64,
    function: u64,
    parms: std::sync::Arc<Vec<u8>>,
    verify: Option<Verify>,
    timeout_ms: u32,
) -> Result<(), String> {
    if hook::TRAMPOLINE.load(Ordering::Acquire) == 0 {
        return Err("钩子未安装（需先 ENABLE + 允许写入）".into());
    }
    if !PENDING.load(Ordering::Acquire).is_null() {
        return Err("已有在途调用，请稍后重试".into());
    }

    let done: HANDLE = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if done.is_null() {
        return Err("CreateEvent 失败".into());
    }

    let parms_len = parms.len();
    let parms_ptr = parms.as_ptr() as *mut u8;
    let job = Box::new(Job {
        object,
        function,
        parms: parms_ptr,
        parms_len,
        keepalive: parms,
        verify,
        done,
        ok: AtomicBool::new(false),
        stale: AtomicBool::new(false),
        executed_by: AtomicU32::new(0),
        abandoned: AtomicBool::new(false),
    });
    let raw = Box::into_raw(job);

    PENDING.store(raw, Ordering::Release);
    let wait = unsafe { WaitForSingleObject(done, timeout_ms) };

    if wait != WAIT_OBJECT_0 {
        // 超时：标记放弃，尽量把信箱里的指针收回来
        unsafe {
            (*raw).abandoned.store(true, Ordering::Release);
            let prev = PENDING.compare_exchange(
                raw,
                std::ptr::null_mut(),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            match prev {
                Ok(_) => {
                    // 我们收回了槽位，游戏线程不会再碰它
                    drop(Box::from_raw(raw));
                    CloseHandle(done);
                }
                Err(_) => {
                    // 游戏线程已经拿走；再给它一点时间完成，仍不完成就泄漏（安全优先）
                    if WaitForSingleObject(done, 200) == WAIT_OBJECT_0 {
                        drop(Box::from_raw(raw));
                    } else {
                        crate::log("[dispatch] 超时且被游戏线程持有，泄漏一个 Job 以保证安全");
                    }
                    CloseHandle(done);
                }
            }
        }
        return Err(ha_core::ipc::ErrCode::Busy.tagged(format!(
            "游戏线程超时未执行（{}ms）。钩子可能未装上，或当前不在游戏中。",
            timeout_ms
        )));
    }

    let ok = unsafe { (*raw).ok.load(Ordering::Acquire) };
    let stale = unsafe { (*raw).stale.load(Ordering::Acquire) };
    unsafe {
        drop(Box::from_raw(raw));
        CloseHandle(done as *const c_void as HANDLE);
    }
    if ok {
        Ok(())
    } else if stale {
        // 打 STALE_INDEX：这是环境变化（对象没了），不该计入熔断
        Err(ha_core::ipc::ErrCode::StaleIndex.tagged(format!(
            "目标对象 0x{:X} 在排队期间失效（已被销毁或复用），已跳过调用",
            object
        )))
    } else {
        Err("游戏线程未执行（跳板不可用）".into())
    }
}
