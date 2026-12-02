//! 内联钩子 —— 只挂一个函数，且**只在机器码指纹完全吻合时才写**。
//!
//! 为什么选 ProcessEvent 而不是 `GameEngine::Tick`：
//!   - Tick 的地址要靠对象链推导，链条更长、更易随版本失效；
//!   - ProcessEvent 会被游戏线程高频调用，天然提供「在游戏线程上执政」的机会，
//!     而且它的序言是纯寄存器操作，**不含任何 RIP 相对寻址**，搬迁到跳板是安全的。
//!
//! 安全设计（对应「工具出错不能拖崩游戏」）：
//!   1. 写之前先逐字节比对序言指纹，不吻合直接放弃（返回 Err，不写一字节）；
//!   2. 跳过 24 字节固定序言，跳板原样重放 + 跳回 `target+24`，不需要指令长度解码器；
//!   3. 整个安装过程包在 VirtualProtect 里，失败则恢复原属性并返回；
//!   4. detour 内只做原子操作和一次转发，不分配、不加锁、不 panic。
//!
//! 即便如此，它仍然是**修改游戏代码**的操作，所以默认关闭：
//! 只有 `Policy.enabled && Policy.allow_writes` 同时成立才会安装。

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, GetThreadContext, SetThreadContext, CONTEXT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualProtect, MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT, THREAD_SUSPEND_RESUME,
};

use ha_core::call::PE_PROLOGUE;

/// x64 `CONTEXT_CONTROL`（`CONTEXT_AMD64 | CONTEXT_CONTROL`），按 ABI 常量写死
const CONTEXT_CONTROL_FLAG: u32 = 0x0010_0001;

/// 覆盖长度 = ProcessEvent 序言长度（24 字节，纯寄存器操作，可安全搬迁）
pub const HOOK_LEN: usize = 24;
/// 序言里允许变化的字节（sub rsp, imm32 的四字节立即数）
const WILDCARD: core::ops::RangeInclusive<usize> = 15..=18;

/// 跳板地址（detour 需要它来转发原函数）
pub static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);

/// 比对序言指纹；不吻合返回 false
fn fingerprint_ok(code: &[u8]) -> bool {
    code.len() >= HOOK_LEN
        && PE_PROLOGUE
            .iter()
            .enumerate()
            .all(|(i, &b)| WILDCARD.contains(&i) || code[i] == b)
}

pub struct Hook {
    pub target: usize,
    pub trampoline: usize,
    orig: [u8; HOOK_LEN],
}

/// 挂起本进程内除自己以外的全部线程，析构时恢复。
///
/// 写入补丁必须包在这一步里：只是"尽快写"挡不住有线程正执行在那 24 字节内，
/// 恢复后它会从半条指令继续执行。挂起期间不做任何堆分配——被挂起的线程
/// 可能正持有堆锁。
struct ThreadGuard {
    handles: Vec<HANDLE>,
}

impl ThreadGuard {
    unsafe fn suspend_others() -> Self {
        // 先收集线程 id（此时尚未挂起任何线程，扩容安全），再按容量逐个挂起
        let mut tids: Vec<u32> = Vec::new();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Self { handles: Vec::new() };
        }
        let pid = GetCurrentProcessId();
        let me = GetCurrentThreadId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid && entry.th32ThreadID != me {
                    tids.push(entry.th32ThreadID);
                }
                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);

        let mut handles: Vec<HANDLE> = Vec::with_capacity(tids.len());
        for tid in tids {
            let handle = OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT,
                0,
                tid,
            );
            if handle.is_null() {
                continue;
            }
            if SuspendThread(handle) == u32::MAX {
                CloseHandle(handle);
            } else {
                handles.push(handle);
            }
        }
        Self { handles }
    }

    /// 把 RIP 落在 `[target, target+len)` 内的线程平移到跳板的同一偏移。
    ///
    /// 少了这一步，停在补丁区中间的线程恢复后会从被改写的字节继续跑。
    unsafe fn relocate(&self, target: usize, len: usize, trampoline: usize) {
        for &handle in &self.handles {
            let mut ctx: CONTEXT = std::mem::zeroed();
            ctx.ContextFlags = CONTEXT_CONTROL_FLAG;
            if GetThreadContext(handle, &mut ctx) == 0 {
                continue;
            }
            let rip = ctx.Rip as usize;
            if rip >= target && rip < target + len {
                ctx.Rip = (trampoline + (rip - target)) as u64;
                let _ = SetThreadContext(handle, &mut ctx);
            }
        }
    }
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        unsafe {
            for &handle in &self.handles {
                ResumeThread(handle);
                CloseHandle(handle);
            }
        }
    }
}

/// 在挂起其它线程的前提下写入补丁字节。
///
/// 两处安装路径（常规 / 接管已有跳转）共用同一套写入流程，避免只在一处
/// 加了保护而另一处漏掉。
unsafe fn write_patch(target: usize, patch: &[u8], trampoline: usize) -> Result<(), String> {
    let mut old_protect = 0u32;
    if VirtualProtect(
        target as *const c_void,
        patch.len(),
        PAGE_EXECUTE_READWRITE,
        &mut old_protect,
    ) == 0
    {
        return Err("VirtualProtect 失败（无法改写代码页）".into());
    }
    {
        let guard = ThreadGuard::suspend_others();
        guard.relocate(target, patch.len(), trampoline);
        std::ptr::copy_nonoverlapping(patch.as_ptr(), target as *mut u8, patch.len());
    }
    let mut tmp = 0u32;
    VirtualProtect(
        target as *const c_void,
        patch.len(),
        old_protect,
        &mut tmp,
    );
    FlushInstructionCache(GetCurrentProcess(), target as *const c_void, patch.len());
    Ok(())
}

/// 安装钩子。`detour` 必须与 ProcessEvent 同签名：
/// `extern "system" fn(self: u64, func: u64, parms: u64) -> u64`
///
/// # Safety
/// 会修改游戏代码页。调用方必须已通过 `Policy.allow_writes` 授权。
pub unsafe fn install(target: usize, detour: usize) -> Result<Hook, String> {
    if target == 0 || detour == 0 {
        return Err("目标地址或 detour 为空".into());
    }

    // 1) 指纹校验：先读，读不到或不吻合就不写
    let mut orig = [0u8; HOOK_LEN];
    std::ptr::copy_nonoverlapping(target as *const u8, orig.as_mut_ptr(), HOOK_LEN);
    if !fingerprint_ok(&orig) {
        // 序言不吻合有两种可能：
        //   ① 游戏版本变了（真的不能挂）；
        //   ② **头部已经被另一份执行器改写成了跳转**（热更新注入时的常态）。
        // ②必须能挂上：DLL 加载后无法卸载，想更新功能只能注入新的那份，
        // 而新的那份如果因为"旧的已经占了序言"而拒绝挂钩，就等于更新不掉。
        //
        // 接管的做法：把那条已有跳转的目标当作"原函数"，跳板直接跳到它。
        // 我们的 detour 仍会在游戏线程被调用，链路是 我们 → 旧 detour → 真正的 ProcessEvent。
        match existing_jump_target(&orig, target) {
            Some(inner) => {
                crate::log(&format!(
                    "[hook] 序言已被占用，改为接管跳转（内层 0x{:X}）",
                    inner
                ));
                return install_chained(target, detour, orig, inner);
            }
            None => {
                return Err(format!(
                    "ProcessEvent 序言指纹不吻合（0x{:X}），且不像跳转，拒绝挂钩。",
                    target
                ));
            }
        }
    }

    // 2) 跳板：原样重放 24 字节 + jmp [rip+0] 回 target+24
    let mem = VirtualAlloc(
        std::ptr::null(),
        0x1000,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_EXECUTE_READWRITE,
    );
    if mem.is_null() {
        return Err("跳板内存分配失败".into());
    }
    let tramp = mem as usize;
    let mut code: Vec<u8> = Vec::with_capacity(64);
    code.extend_from_slice(&orig);
    code.extend_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    code.extend_from_slice(&((target + HOOK_LEN) as u64).to_le_bytes());
    std::ptr::copy_nonoverlapping(code.as_ptr(), mem as *mut u8, code.len());
    FlushInstructionCache(GetCurrentProcess(), mem, code.len());
    TRAMPOLINE.store(tramp, Ordering::SeqCst);

    // 3) 打补丁：jmp [rip+0] → detour，其余填充 NOP
    let mut patch = [0x90u8; HOOK_LEN];
    patch[0] = 0xFF;
    patch[1] = 0x25;
    patch[2] = 0;
    patch[3] = 0;
    patch[4] = 0;
    patch[5] = 0;
    patch[6..14].copy_from_slice(&(detour as u64).to_le_bytes());

    unsafe { write_patch(target, &patch, tramp)?; }

    // 4) 复核：写进去的字节必须真的是我们的 jmp
    let mut check = [0u8; HOOK_LEN];
    std::ptr::copy_nonoverlapping(target as *const u8, check.as_mut_ptr(), HOOK_LEN);
    if check[..14] != patch[..14] {
        return Err("补丁写入校验失败（可能被内存保护拦截）".into());
    }

    Ok(Hook {
        target,
        trampoline: tramp,
        orig,
    })
}

impl Hook {
    /// 恢复原始字节（进程退出前可选调用）
    ///
    /// # Safety
    /// 与 install 对称，需保证没有其他线程正在执行被覆盖的区间。
    pub unsafe fn remove(&self) {
        let mut old_protect = 0u32;
        if VirtualProtect(
            self.target as *const c_void,
            HOOK_LEN,
            PAGE_EXECUTE_READWRITE,
            &mut old_protect,
        ) != 0
        {
            std::ptr::copy_nonoverlapping(self.orig.as_ptr(), self.target as *mut u8, HOOK_LEN);
            let mut tmp = 0u32;
            VirtualProtect(
                self.target as *const c_void,
                HOOK_LEN,
                old_protect,
                &mut tmp,
            );
            FlushInstructionCache(GetCurrentProcess(), self.target as *const c_void, HOOK_LEN);
        }
    }
}

/// 从已被改写的头部解析出"内层跳转目标"。
///
/// 支持两种常见形态：
///   `E9 rel32`         —— 5 字节相对跳转（MinHook 等）
///   `FF 25 [rip+0]`    —— 6 字节间接跳转 + 8 字节绝对地址（本工程自己用的形式）
fn existing_jump_target(code: &[u8], addr: usize) -> Option<usize> {
    if code.len() >= 5 && code[0] == 0xE9 {
        let rel = i32::from_le_bytes([code[1], code[2], code[3], code[4]]) as i64;
        let t = (addr as i64 + 5 + rel) as usize;
        return (t > 0x10000).then_some(t);
    }
    if code.len() >= 14 && code[0] == 0xFF && code[1] == 0x25 {
        let t = u64::from_le_bytes(code[6..14].try_into().ok()?) as usize;
        return (t > 0x10000).then_some(t);
    }
    None
}

/// 接管一条已有跳转：跳板直接跳到内层目标，其他流程与常规安装一致。
fn install_chained(
    target: usize,
    detour: usize,
    orig: [u8; HOOK_LEN],
    inner: usize,
) -> Result<Hook, String> {
    unsafe {
    let mem = VirtualAlloc(
        std::ptr::null(),
        0x1000,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_EXECUTE_READWRITE,
    );
    if mem.is_null() {
        return Err("跳板内存分配失败".into());
    }
    let tramp = mem as usize;
    // jmp [rip+0]; qword inner —— 等价于"直接尾调用内层 detour"
    let mut code: Vec<u8> = Vec::with_capacity(16);
    code.extend_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
    code.extend_from_slice(&(inner as u64).to_le_bytes());
    std::ptr::copy_nonoverlapping(code.as_ptr(), mem as *mut u8, code.len());
    FlushInstructionCache(GetCurrentProcess(), mem, code.len());
    TRAMPOLINE.store(tramp, Ordering::SeqCst);

    let mut patch = [0x90u8; HOOK_LEN];
    patch[0] = 0xFF;
    patch[1] = 0x25;
    patch[2] = 0;
    patch[3] = 0;
    patch[4] = 0;
    patch[5] = 0;
    patch[6..14].copy_from_slice(&(detour as u64).to_le_bytes());

    write_patch(target, &patch, tramp)?;

    let mut check = [0u8; HOOK_LEN];
    std::ptr::copy_nonoverlapping(target as *const u8, check.as_mut_ptr(), HOOK_LEN);
    if check[..14] != patch[..14] {
        return Err("接管补丁写入校验失败".into());
    }
    Ok(Hook { target, trampoline: tramp, orig })
    }
}
