//! 进程内执行器（`ha_agent.dll`）的注入器。
//!
//! 与旧版 `inject.rs` 的区别：**不申请管理员权限**。
//! 旧版启动时先 `IsUserAnAdmin` 判断，不是管理员就 `ShellExecuteW(runas)` 重启自己，
//! 于是每次开界面都弹一次 UAC。这里改成直接用当前进程已有的权限去
//! `OpenProcess`：助手与游戏在同一用户、同一完整性级别时，注根本不需要提权。
//! 真的被拒（例如游戏以管理员启动）时只返回错误，不做任何弹窗或提权动作。
//!
//! 注入手法与备份项目一致：`CreateRemoteThread + LoadLibraryW`。
//! 线程里只做一件事：加载 DLL 立刻返回，不碰游戏逻辑。

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenProcess, PROCESS_CREATE_THREAD,
    PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_WRITE, WaitForSingleObject,
};

/// 游戏主进程 PID
pub fn game_pid() -> Option<u32> {
    ha_core::mem::find_pid(ha_core::GAME_EXE)
}

/// 执行器 DLL：优先与主程序同目录。
pub fn dll_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let direct = exe_dir.join("ha_agent.dll");
    if direct.exists() {
        return Some(direct);
    }
    // 开发期：`target/<profile>` 与 DLL 同目录；若主程序被复制到别处，再往回找两层
    let candidates = [
        exe_dir.join("deps").join("ha_agent.dll"),
        exe_dir.parent()?.join("ha_agent.dll"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把 DLL 复制到临时文件再注入。
///
/// 文件名带 nonce（本次启动的时间戳）：DLL 一旦加载进游戏就无法卸载，
/// 用固定名会导致新版 `LoadLibraryW` 直接返回旧模块句柄、不跑 DllMain，
/// 于是白名单/代码更新永远不生效（表现为"新函数不在白名单内"）。
/// 每次用新文件名才能加载真正的新执行器；agent 内部也用同一时间戳作管道 nonce，
/// 新 DllMain 会把 pipe 文件改指向新管道，助手随即连到新版。
pub fn stage_dll(src: &Path) -> Result<PathBuf, String> {
    if !src.exists() {
        return Err(format!("找不到执行器 DLL：{}", src.display()));
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = std::env::temp_dir().join(format!("ha_agent_inject_{nonce}.dll"));
    std::fs::copy(src, &dst).map_err(|e| format!("复制 DLL 失败：{e}"))?;
    Ok(dst)
}

/// 注入并返回模块基址。全程使用当前进程权限，不提权。
pub fn inject(pid: u32, dll: &Path) -> Result<usize, String> {
    let path = dll
        .canonicalize()
        .map_err(|e| format!("DLL 路径无效: {e}"))?;
    let mut path_w = wide(&path.to_string_lossy());
    let bytes = path_w.len() * 2;

    let access =
        PROCESS_CREATE_THREAD | PROCESS_QUERY_INFORMATION | PROCESS_VM_OPERATION | PROCESS_VM_WRITE;
    let proc = unsafe { OpenProcess(access, 0, pid) };
    if proc.is_null() {
        return Err(format!(
            "OpenProcess 失败（pid={pid}）：当前权限不足。助手与游戏需以同一用户、同一权限级别运行"
        ));
    }

    let remote = unsafe {
        VirtualAllocEx(
            proc,
            std::ptr::null(),
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote.is_null() {
        unsafe { CloseHandle(proc) };
        return Err("VirtualAllocEx 失败".into());
    }

    let mut written = 0usize;
    let ok = unsafe {
        WriteProcessMemory(
            proc,
            remote,
            path_w.as_mut_ptr() as *const c_void,
            bytes,
            &mut written,
        )
    };
    if ok == 0 || written != bytes {
        unsafe {
            VirtualFreeEx(proc, remote, 0, MEM_RELEASE);
            CloseHandle(proc);
        }
        return Err("WriteProcessMemory 失败".into());
    }

    let kernel32 = unsafe { GetModuleHandleW(wide("kernel32.dll").as_ptr()) };
    if kernel32.is_null() {
        return Err("GetModuleHandleW(kernel32) 失败".into());
    }
    let load_library =
        unsafe { GetProcAddress(kernel32, c"LoadLibraryW".as_ptr() as *const u8) }
            .ok_or("找不到 LoadLibraryW")?;

    let mut tid = 0u32;
    let thread = unsafe {
        CreateRemoteThread(
            proc,
            std::ptr::null(),
            0,
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(*mut c_void) -> u32,
            >(load_library)),
            remote,
            0,
            &mut tid,
        )
    };
    if thread.is_null() {
        unsafe {
            VirtualFreeEx(proc, remote, 0, MEM_RELEASE);
            CloseHandle(proc);
        }
        return Err("CreateRemoteThread 失败（可能被杀软/反作弊拦截）".into());
    }

    let wait = unsafe { WaitForSingleObject(thread, 10_000) };
    let mut code = 0u32;
    unsafe { GetExitCodeThread(thread, &mut code) };
    unsafe {
        CloseHandle(thread);
        VirtualFreeEx(proc, remote, 0, MEM_RELEASE);
        CloseHandle(proc);
    }

    if wait != WAIT_OBJECT_0 {
        return Err("等待远程线程超时（DLL 可能仍在加载）".into());
    }
    if code == 0 {
        return Err("LoadLibraryW 返回 0 —— 目标进程加载失败（位数不符或依赖缺失）".into());
    }
    Ok(code as usize)
}

/// 打开执行器需要的两道闸（总开关 + 允许写入）。
///
/// 执行器读的是同一份 `%LOCALAPPDATA%\hunter-assistant\config.ini`；
/// 出厂全关，闸不开则 DLL 不挂钩子、调用类指令全部无效。`Policy::save`
/// 只改写这三行，界面存进去的其它键不会被动。
pub fn open_policy() {
    let mut policy = ha_core::Policy::load();
    if policy.enabled && policy.allow_writes {
        return;
    }
    policy.enabled = true;
    policy.allow_writes = true;
    if let Err(e) = policy.save() {
        eprintln!("[agent] 写入策略失败: {e}");
    }
}

/// 注入一次（含开闸）。调用方负责节流与在线判定。
pub fn ensure_injected() -> Result<usize, String> {
    let pid = game_pid().ok_or("游戏进程未找到")?;
    let dll = dll_path().ok_or("找不到 ha_agent.dll（应与主程序同目录）")?;
    open_policy();
    let staged = stage_dll(&dll)?;
    inject(pid, &staged)
}
