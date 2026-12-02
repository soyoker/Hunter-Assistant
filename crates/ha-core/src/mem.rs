//! 进程附着与跨进程内存访问 —— 全部外部只读/受控写，无需注入。
//!
//! 设计要点：
//!   - `Process` 同时承担「句柄持有者」和 `MemoryReader` 角色，避免每个 bin 重复实现
//!   - 模块 `SizeOfImage` 从 PE 头读取，不写死常量（旧版写死 0xC59D000，游戏更新即失效）
//!   - 所有读接口失败返回 None 而不是 panic，扫描时遇到不可读页只需跳过

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
};
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleBaseNameW, GetModuleInformation, LIST_MODULES_ALL, MODULEINFO,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
};

/// 只读读者抽象：便于单测替换为内存镜像
pub trait MemoryReader {
    fn read(&self, address: usize, size: usize) -> Option<Vec<u8>>;

    /// 读进一个**已有**缓冲，原地写、零分配。
    ///
    /// 对象表一次刷新要读 7 个 chunk（每个 65536 × 24 B ≈ 1.5 MB），4 次/秒
    /// 就是 42 MB/s 的"分配-释放"往返。这些块全部同尺寸，复用一个缓冲即可，
    /// 既省下峰值也省下堆的碎片化（Windows 堆在长期小/大块混跑时非常容易涨）。
    /// 默认实现退回 `read`，只为不破坏其它实现。
    fn read_into(&self, address: usize, buf: &mut [u8]) -> bool {
        match self.read(address, buf.len()) {
            Some(d) => {
                buf.copy_from_slice(&d);
                true
            }
            None => false,
        }
    }

    #[inline]
    fn read_u64(&self, address: usize) -> Option<u64> {
        let d = self.read(address, 8)?;
        Some(u64::from_le_bytes(d[0..8].try_into().ok()?))
    }
    #[inline]
    fn read_ptr(&self, address: usize) -> Option<usize> {
        self.read_u64(address).map(|v| v as usize)
    }
    #[inline]
    fn read_u32(&self, address: usize) -> Option<u32> {
        let d = self.read(address, 4)?;
        Some(u32::from_le_bytes(d[0..4].try_into().ok()?))
    }
    #[inline]
    fn read_i32(&self, address: usize) -> Option<i32> {
        self.read_u32(address).map(|v| v as i32)
    }
    #[inline]
    fn read_f32(&self, address: usize) -> Option<f32> {
        self.read_u32(address).map(f32::from_bits)
    }
    #[inline]
    fn read_f64(&self, address: usize) -> Option<f64> {
        self.read_u64(address).map(f64::from_bits)
    }
}

// 让 FNamePool<&Process> / FNamePool<Arc<Process>> 这类共享形式也能直接使用
impl<T: MemoryReader + ?Sized> MemoryReader for &T {
    fn read(&self, address: usize, size: usize) -> Option<Vec<u8>> {
        (**self).read(address, size)
    }
    fn read_into(&self, address: usize, buf: &mut [u8]) -> bool {
        (**self).read_into(address, buf)
    }
}

impl<T: MemoryReader + ?Sized> MemoryReader for std::sync::Arc<T> {
    fn read(&self, address: usize, size: usize) -> Option<Vec<u8>> {
        (**self).read(address, size)
    }
    fn read_into(&self, address: usize, buf: &mut [u8]) -> bool {
        (**self).read_into(address, buf)
    }
}

/// 模块在目标进程中的位置
#[derive(Debug, Clone, Copy)]
pub struct Module {
    pub base: usize,
    pub size: usize,
    pub image_size: usize,
}

/// 已附着的目标进程
pub struct Process {
    pub pid: u32,
    pub exe: String,
    handle: HANDLE,
    pub module: Module,
}

// 只读访问（ReadProcessMemory）本身是线程安全的；写操作由上层 Policy 单点管控。
unsafe impl Send for Process {}
unsafe impl Sync for Process {}

impl Process {
    /// 按可执行文件名查找并附着（打开读写权限，供阶段 3/4 的受控写使用）
    pub fn attach(exe_name: &str) -> Result<Process, String> {
        let pid = find_pid(exe_name).ok_or_else(|| format!("{} 未运行", exe_name))?;
        let (base, size) = match find_module(pid, exe_name) {
            Some(v) => v,
            None => {
                // 模块枚举失败有两个完全不同的原因，分开报：进程还在加载，或者根本无权打开。
                // 后者在受限令牌（沙箱）或以更高权限运行的游戏上很常见，报"主模块未找到"会误导。
                let probe = unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, pid) };
                if probe.is_null() || probe == INVALID_HANDLE_VALUE {
                    let code = unsafe { GetLastError() };
                    return Err(format!(
                        "无权读取 {exe_name}（pid={pid}，OpenProcess 错误码 {code}）：\
                         助手进程权限受限，或游戏以更高权限运行"
                    ));
                }
                unsafe { CloseHandle(probe) };
                return Err(format!("{exe_name} 主模块未找到（pid={pid}，可能仍在加载）"));
            }
        };

        let access = PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_QUERY_INFORMATION;
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            // 降级为只读（游戏反作弊/权限场景下写权限可能被拒）
            let ro = unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, pid) };
            if ro.is_null() || ro == INVALID_HANDLE_VALUE {
                return Err(format!("OpenProcess 失败 (pid={})", pid));
            }
            return Ok(Process { pid, exe: exe_name.to_string(), handle: ro, module: Module { base, size, image_size: 0 } });
        }

        let mut p = Process {
            pid,
            exe: exe_name.to_string(),
            handle,
            module: Module { base, size, image_size: 0 },
        };
        p.module.image_size = p
            .read_image_size()
            .unwrap_or(size);
        Ok(p)
    }

    /// 游戏主模块的标准入口
    pub fn attach_game() -> Result<Process, String> {
        Process::attach(crate::GAME_EXE)
    }

    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    /// 从 PE 可选头读 SizeOfImage（不写死常量）
    fn read_image_size(&self) -> Option<usize> {
        let hdr = self.read(self.module.base, 0x400)?;
        if hdr.len() < 0x40 || &hdr[0..2] != b"MZ" {
            return None;
        }
        let e_lfanew = u32::from_le_bytes(hdr[0x3C..0x40].try_into().ok()?) as usize;
        if e_lfanew + 0x60 > hdr.len() {
            return None;
        }
        if &hdr[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
            return None;
        }
        // OptionalHeader 起点 = e_lfanew + 4(sig) + 20(file header) = e_lfanew + 24
        // SizeOfImage 在 OptionalHeader + 56
        let off = e_lfanew + 24 + 56;
        Some(u32::from_le_bytes(hdr[off..off + 4].try_into().ok()?) as usize)
    }

    /// 整块读取模块镜像。RPM 对不可读页会失败，但缓冲区偏移仍保持对齐，
    /// 因此即使部分页读不到，AOB 扫描的 VA 计算依然正确。
    pub fn read_image(&self) -> Option<Vec<u8>> {
        let size = if self.module.image_size > 0 {
            self.module.image_size
        } else {
            self.module.size
        };
        let mut buf = vec![0u8; size];
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                self.module.base as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                size,
                &mut got,
            )
        };
        // got 部分成功也可用（未读到的页保持 0）
        if ok != 0 || got > 0 {
            Some(buf)
        } else {
            None
        }
    }

    pub fn write_bytes(&self, address: usize, data: &[u8]) -> bool {
        let mut written = 0usize;
        let ok = unsafe {
            WriteProcessMemory(
                self.handle,
                address as *const c_void,
                data.as_ptr() as *const c_void,
                data.len(),
                &mut written,
            )
        };
        ok != 0 && written == data.len()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl MemoryReader for Process {
    fn read_into(&self, address: usize, buf: &mut [u8]) -> bool {
        let size = buf.len();
        if address == 0 || size == 0 || size > 64 * 1024 * 1024 {
            return false;
        }
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                address as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                size,
                &mut got,
            )
        };
        ok != 0 && got == size
    }

    fn read(&self, address: usize, size: usize) -> Option<Vec<u8>> {
        if address == 0 || size == 0 || size > 64 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; size];
        let mut got = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                address as *const c_void,
                buf.as_mut_ptr() as *mut c_void,
                size,
                &mut got,
            )
        };
        if ok != 0 && got == size {
            Some(buf)
        } else {
            None
        }
    }
}

/// 有些环境（会话/作业隔离）下 Toolhelp 枚举不到游戏进程，但窗口枚举可见。
/// 用 UnrealWindow 窗口反查 PID，作为按进程名查找的兜底。
unsafe extern "system" fn find_game_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let out = &mut *(lparam as *mut Option<u32>);
    let mut cls = [0u16; 256];
    GetClassNameW(hwnd, cls.as_mut_ptr(), cls.len() as i32);
    let class = String::from_utf16_lossy(&cls);
    if class.trim_end_matches('\0').eq_ignore_ascii_case("UnrealWindow") {
        let mut title = [0u16; 512];
        GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let title = String::from_utf16_lossy(&title);
        let title_lower = title.trim_end_matches('\0').to_ascii_lowercase();
        if title_lower.contains("woth2") || title_lower.contains("way of the hunter") {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 {
                *out = Some(pid);
                return 0;
            }
        }
    }
    1
}

fn find_pid_by_window() -> Option<u32> {
    let mut found = None;
    unsafe {
        EnumWindows(
            Some(find_game_window),
            &mut found as *mut Option<u32> as LPARAM,
        );
    }
    found
}

pub fn find_pid(exe_name: &str) -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let name = String::from_utf16_lossy(&pe.szExeFile);
                if name.trim_end_matches('\0').eq_ignore_ascii_case(exe_name) {
                    found = Some(pe.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found.or_else(find_pid_by_window)
    }
}

/// Toolhelp 的模块枚举在某些隔离环境里也会漏掉目标进程，改用 PSAPI 兜底。
fn find_module_by_psapi(pid: u32, module_name: &str) -> Option<(usize, usize)> {
    unsafe {
        let handle = OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, pid);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut modules: Vec<windows_sys::Win32::Foundation::HMODULE> =
            vec![std::ptr::null_mut(); 256];
        let mut needed = 0u32;
        let ok = EnumProcessModulesEx(
            handle,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<windows_sys::Win32::Foundation::HMODULE>()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        );
        if ok == 0 {
            CloseHandle(handle);
            return None;
        }
        let count = (needed as usize)
            / std::mem::size_of::<windows_sys::Win32::Foundation::HMODULE>();
        let count = count.min(modules.len());
        for &module in modules.iter().take(count) {
            let mut buf = [0u16; 260];
            let len = GetModuleBaseNameW(handle, module, buf.as_mut_ptr(), buf.len() as u32);
            let name = String::from_utf16_lossy(&buf[..len as usize]);
            if name.eq_ignore_ascii_case(module_name) {
                let mut info: MODULEINFO = std::mem::zeroed();
                if GetModuleInformation(
                    handle,
                    module,
                    &mut info,
                    std::mem::size_of::<MODULEINFO>() as u32,
                ) != 0
                {
                    let base = info.lpBaseOfDll as usize;
                    let size = info.SizeOfImage as usize;
                    CloseHandle(handle);
                    return Some((base, size));
                }
            }
        }
        CloseHandle(handle);
        None
    }
}

fn find_module(pid: u32, module_name: &str) -> Option<(usize, usize)> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE {
            return find_module_by_psapi(pid, module_name);
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let name = String::from_utf16_lossy(&me.szModule);
                if name.trim_end_matches('\0').eq_ignore_ascii_case(module_name) {
                    found = Some((me.modBaseAddr as usize, me.modBaseSize as usize));
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found.or_else(|| find_module_by_psapi(pid, module_name))
    }
}

/// 某个地址落在哪个模块里 —— 用来判断"这段代码是谁的"。
///
/// 典型用途：`ProcessEvent` 头部已被改成一条跳转时，看跳转目标属于哪个模块，
/// 就能立刻判断是被 UE4SS 之类的第三方工具接管了，而不是游戏自己变了。
pub fn module_of(pid: u32, addr: usize) -> Option<(String, usize, usize)> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut found = None;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let base = me.modBaseAddr as usize;
                let size = me.modBaseSize as usize;
                if addr >= base && addr < base + size {
                    let name = String::from_utf16_lossy(&me.szModule)
                        .trim_end_matches('\0')
                        .to_string();
                    found = Some((name, base, size));
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}
