//! 具名管道服务端 —— 外部大脑（hunterassist）与本 agent 的唯一通道。
//!
//! 只做三件事：读一行 → 交给 `AgentState::handle` → 回一行。
//! 协议在 `ha_core::ipc`，这里是纯搬运，不含任何业务判断。
//!
//! 安全：除了 `handle` 里那几道闸，服务端本身不会执行任何游戏调用；
//! 客户端断开只影响本管道，不影响游戏。

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};

use ha_core::ipc::{pipe_file_path, pipe_name_for, Command, Reply};

use crate::exec::AgentState;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 阻塞式服务循环（在一个独立线程里跑）
pub fn serve(mut state: AgentState) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = pipe_name_for(std::process::id(), nonce);
    let name = wide(&path);
    // 把管道名落盘，外部工具据此连接（支持多开与版本并存）
    let _ = std::fs::write(pipe_file_path(), &path);
    crate::log(&format!("[pipe] 服务名 {}", path));

    loop {
        let handle: HANDLE = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                0x10000,
                0x10000,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            // 名字被占用（ERROR_ACCESS_DENIED=5 / ERROR_PIPE_BUSY=231）说明
            // **本进程里已经有一个执行器在服务**——多半是重复注入了。
            // 此时必须安静退出：继续每 5 秒重试会刷日志，而且永远抢不到名字，
            // 更糟的是会让人误以为"执行器坏了"而反复注入，越注越乱。
            let err = unsafe { GetLastError() };
            if err == 5 || err == 231 {
                crate::log(
                    "[pipe] 同名管道已被占用 → 本进程已有执行器在服务，本次注入作废（不重试）",
                );
                return;
            }
            crate::log(&format!("[pipe] CreateNamedPipe 失败（{}），5 秒后重试", err));
            unsafe { windows_sys::Win32::System::Threading::Sleep(5000) };
            continue;
        }

        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) } != 0;
        if !connected {
            // 客户端在我们 connect 之前就断开，也继续等下一个
        }
        crate::log("[pipe] 客户端已连接");

        let mut buf = [0u8; 4096];
        let mut acc: Vec<u8> = Vec::new();
        loop {
            let mut got = 0u32;
            let ok = unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr() as *mut _,
                    buf.len() as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || got == 0 {
                crate::log("[pipe] 客户端断开");
                break;
            }
            acc.extend_from_slice(&buf[..got as usize]);

            // 逐行处理
            while let Some(pos) = acc.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = acc.drain(..=pos).collect();
                let text = String::from_utf8_lossy(&line);
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let cmd = Command::parse(text);
                let quit = matches!(cmd, Command::Quit);
                crate::log(&format!("[pipe] <- {}", text));
                let reply: Reply = state.handle(cmd);
                let out = format!("{}\n", reply.encode());
                crate::log(&format!("[pipe] -> {}", out.trim()));
                let mut written = 0u32;
                unsafe {
                    WriteFile(
                        handle,
                        out.as_ptr() as *const _,
                        out.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                };
                if quit {
                    // 主动让位：释放管道名，方便注入新版本
                    crate::log("[pipe] 收到 QUIT，释放管道后退出服务循环");
                    unsafe {
                        DisconnectNamedPipe(handle);
                        CloseHandle(handle);
                    }
                    return;
                }
            }
        }

        unsafe {
            DisconnectNamedPipe(handle);
            CloseHandle(handle);
        }
    }
}
