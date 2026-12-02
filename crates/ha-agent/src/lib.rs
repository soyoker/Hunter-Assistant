//! WOTH2 进程内极简执行器。
//!
//! 职责边界（刻意做窄）：
//!   1. 附着本进程，现场校验引擎地址（与外部大脑互为交叉验证）
//!   2. 连接外部控制端具名管道，只接收 `{下标, 断言值, 指令}`
//!   3. **在游戏线程上**执行 ProcessEvent —— 通过 ProcessEvent 自身的钩子投递
//!   4. 不做采集、不做过滤、不做聚类、不做策略 —— 那些全在外部
//!
//! 三道闸（对应「工具出错不能拖崩游戏」）：
//!   `Policy.enabled`（总开关，默认关）→ `Policy.allow_writes`（写权限，默认关）
//!   → 安装钩子；执行前还有 `guard::verify` 的下标/类/状态位现场校验。
//!
//! 为什么钩 ProcessEvent 而不是 GameEngine::Tick：
//!   ProcessEvent 被游戏线程高频调用，天然提供「在游戏线程上执政」的时机，
//!   且其序言是纯寄存器操作（不含 RIP 相对寻址），搬迁进跳板是安全的。
//!   钩子安装前会逐字节校验机器码指纹，不吻合就拒绝 —— 宁可功能不可用，不可写坏代码。

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows_sys::Win32::System::Threading::{CreateThread, Sleep};

pub use ha_core as core;

pub mod dispatch;
pub mod exec;
pub mod hook;
pub mod pipe;

/// 日志文件位置：%LOCALAPPDATA%\hunter-assistant\agent.log
fn log_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let dir = PathBuf::from(base).join("hunter-assistant");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("agent.log")
}

/// 日志上限：超过就滚到 `agent.old.log`。
///
/// 之前一次游戏会话写满 50 MB（每个 INVOKE 两行），既浪费磁盘，排查时也不好翻。
/// 只保留最近一份上一轮日志，够定位"崩之前最后发生了什么"。
const LOG_MAX: u64 = 8 * 1024 * 1024;

fn rotate_log(path: &std::path::Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() < LOG_MAX {
        return;
    }
    let old = path.with_file_name("agent.old.log");
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::rename(path, &old);
}

pub fn log(msg: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(f, "{}", msg);
    }
}

/// 反射优先地解析动物字段偏移，并把结果装进 core 的运行时表。
///
/// 只在 bootstrap 里跑一次：全量分桶约 300–400ms，但期间已经 Sleep 了 4 秒
/// 等世界稳定，这点开销无所谓。失败不致命 —— 会退回硬编码并记日志。
fn resolve_animal_offsets(engine: &core::Engine) {
    let Some(mut names) = engine.names() else {
        log("[agent] 偏移自检跳过：FNamePool 不可用，沿用硬编码");
        return;
    };
    let mut buckets = ha_core::bucket::ClassBuckets::new();
    buckets.update(&*engine.proc, &mut names, &engine.objects);
    let base = ha_core::animal::find_base_class(&buckets, "AnimalCharacter")
        .or_else(|| ha_core::animal::find_base_class(&buckets, "AnimalCharacterNoFur"));
    let Some(base) = base else {
        log("[agent] 偏移自检跳过：找不到 AnimalCharacter 基类，沿用硬编码");
        return;
    };
    let (offs, notes) = ha_core::animal::resolve_offsets(&engine.proc, &mut names, base);
    ha_core::animal::install_offsets(offs);
    log(&format!("[agent] 偏移自检: {}", notes.join(" | ")));
}

extern "system" fn bootstrap(_param: *mut c_void) -> u32 {
    rotate_log(&log_path());
    log("=== ha-agent bootstrap ===");

    // 第一道闸：总开关。关闭时连引擎扫描都不做，直接退出，
    // 保证「装上但没开」的 DLL 对游戏没有任何行为影响。
    let policy = core::Policy::load();
    log(&format!("[agent] 全局策略: {}", policy.describe()));
    if !policy.enabled {
        log("[agent] 总开关关闭 → 不定位、不挂钩子、不监听管道。仅保留本行日志。");
        return 0;
    }

    unsafe { Sleep(4000) };

    let engine = match core::Engine::attach() {
        Ok(e) => e,
        Err(e) => {
            log(&format!("[agent] 附着失败: {}", e));
            return 0;
        }
    };
    log(&format!(
        "[agent] GUObjectArray = 0x{:X}  FNamePool = 0x{:X}  chunks = {}/{}",
        engine.located.guobject_array,
        engine.fname_pool,
        engine.objects.num_chunks,
        engine.objects.max_chunks
    ));

    // 偏移自检：反射优先。agent 与 ctl 各自解析，但必须用同一套值，
    // 否则"外部核对了身份、内部又按旧偏移核对"会出现自相矛盾的通过。
    resolve_animal_offsets(&engine);

    // 第二道闸：钩子会改动游戏代码，只有显式打开「允许写入」才安装
    if policy.allow_writes {
        match install_pe_hook(&engine) {
            Ok(addr) => log(&format!("[agent] ProcessEvent 钩子已安装 @0x{:X}", addr)),
            Err(e) => log(&format!("[agent] 钩子未安装: {}", e)),
        }
    } else {
        log("[agent] allow_writes 关闭 → 不安装钩子（只读模式，调用类指令不可用）");
    }

    let state = exec::AgentState::new(Some(engine));
    log(&format!("[agent] 执行器就绪: {}", state.status()));

    // 管道服务独立线程（此时已脱离 loader lock，可以正常创建线程）
    std::thread::spawn(move || pipe::serve(state));
    log("[agent] 管道服务已启动");
    0
}

/// 定位并挂上 ProcessEvent 钩子
/// ProcessEvent 地址的落盘路径。
///
/// 为什么要存：定位靠的是"标准序言指纹"，而**一旦有人（包括我们自己上一份执行器）
/// 把头部改成了跳转，指纹就没了**。此时新注入的执行器连 PE 在哪都找不到，
/// 于是"钩子未安装"，热更新彻底失效。存一份地址，新版就能直接接管那条跳转。
fn pe_addr_path() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(base).join("hunter-assistant").join("pe.addr")
}

fn read_pe_hint() -> Option<usize> {
    let s = std::fs::read_to_string(pe_addr_path()).ok()?;
    usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn write_pe_hint(addr: usize) {
    let p = pe_addr_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, format!("{addr:X}"));
}

pub fn install_pe_hook(engine: &core::Engine) -> Result<usize, String> {
    let base = engine.base();
    let size = engine.image_size();

    // 断言 1：跨对象 vtable 频率投票。
    //
    // 这条路径**不看函数头部字节**，所以对「序言已被 UE4SS 或我们上一份执行器
    // 改写成跳转」免疫。它利用的是 UObject 派生类不重写 ProcessEvent —— 成千上万个
    // 类的 vtable 里同一个槽指向同一个地址。
    let cands = core::call::vote_process_event(&*engine.proc, &engine.objects, base, size);
    let picked = core::call::pick_process_event(&cands);
    if let Some((addr, why)) = picked {
        log(&format!(
            "[agent] PE 结构定位命中 0x{addr:X}（依据：{why}）"
        ));
    }
    if let Some(top) = cands.first() {
        log(&format!(
            "[agent] PE 投票 top: 0x{:X} 票数 {} 得分 {} 序言={} 已挂钩={}，候选 {} 个",
            top.addr,
            top.votes,
            top.score,
            top.prologue_ok,
            top.looks_hooked,
            cands.len()
        ));
    }
    let mut pe = picked.map(|(addr, _)| addr);

    if pe.is_none() {
        // 断言 2（兜底）：旧的单对象序言扫描。只在投票采样不到 vtable 时才有意义 ——
        // 正常情况下序言完整匹配的 ProcessEvent 必然以极高票数出现在候选表首位。
        let items = engine.objects.items(&*engine.proc);
        if let Some(&(_, sample)) = items.first() {
            pe = core::call::find_process_event(&*engine.proc, sample, base, size);
            if pe.is_some() {
                log("[agent] PE 定位改用单对象序言扫描（结构投票未命中）");
            }
        }
    }

    if pe.is_none() {
        // 断言 3（兜底）：上一份执行器落盘的地址，且头部确实是一条跳转。
        let hint = read_pe_hint().ok_or_else(|| {
            let extra = cands
                .first()
                .map(|t| {
                    format!(
                        "；top 候选 0x{:X} 票数 {} 证据不足（序言={} 已挂钩={} 形态={}/3）",
                        t.addr, t.votes, t.prologue_ok, t.looks_hooked, t.struct_hits
                    )
                })
                .unwrap_or_default();
            format!("ProcessEvent 定位失败（结构投票 / 序言扫描 / 落盘地址均不可用）{extra}")
        })?;
        let head = core::mem::MemoryReader::read(&*engine.proc, hint, 8)
            .ok_or("上一份记录里的 ProcessEvent 地址不可读")?;
        let looks_hooked = head[0] == 0xE9 || (head[0] == 0xFF && head[1] == 0x25);
        if !looks_hooked {
            return Err(format!(
                "ProcessEvent 定位失败，且 0x{hint:X} 已不是跳转（游戏可能重启过）"
            ));
        }
        log(&format!("[agent] 用上一份记录的地址 0x{hint:X} 接管现有钩子"));
        pe = Some(hint);
    }

    let pe = pe.unwrap();
    write_pe_hint(pe);

    let detour = pe_detour as *const () as usize;
    unsafe { hook::install(pe, detour) }.map(|h| {
        // 钩子故意不卸载：进程结束时随模块一起消失，避免并发恢复代码页的风险
        std::mem::forget(h);
        pe
    })
}

extern "system" fn pe_detour(a: u64, b: u64, c: u64) -> u64 {
    dispatch::note_call();
    dispatch::service();
    let tramp = hook::TRAMPOLINE.load(Ordering::Acquire);
    if tramp == 0 {
        return 0;
    }
    type PeFn = unsafe extern "system" fn(u64, u64, u64) -> u64;
    let f: PeFn = unsafe { std::mem::transmute(tramp) };
    unsafe { f(a, b, c) }
}

#[no_mangle]
pub extern "system" fn DllMain(_hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> i32 {
    match reason {
        DLL_PROCESS_ATTACH => {
            log("=== ha-agent loaded ===");
            // 用裸 CreateThread 而不是 std::thread::spawn：
            // DllMain 期间不宜触碰 Rust 运行时的线程初始化路径
            unsafe {
                CreateThread(
                    std::ptr::null(),
                    0,
                    Some(bootstrap),
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                )
            };
        }
        DLL_PROCESS_DETACH => {
            log("=== ha-agent unloaded ===");
        }
        _ => {}
    }
    1
}
