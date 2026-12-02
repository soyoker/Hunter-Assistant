//! 与进程内 agent 的管道客户端。
//!
//! 规则（都是踩过的坑）：
//! * **只重连重发"确定没送达"的指令**。写进去了但没读到回复 → 判失败、丢连接，
//!   绝不重发：那可能是指令已执行、回包丢了，重发会变成重复建标记。
//! * 连接要复用。Windows 管道一次只挂一个实例，agent 每条处理完会重建实例，
//!   频繁 connect 会撞上几毫秒空窗（表现为"偶发连不上"）。
//! * 管道名由 agent 写进 `%LOCALAPPDATA%\hunter-assistant\agent.pipe`，每轮重读：
//!   agent 重启后进程号变了，名字跟着变。

use std::io::{BufRead, BufReader, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::ipc;

struct Conn {
    w: std::fs::File,
    r: BufReader<std::fs::File>,
}

static CONN: OnceLock<Mutex<Option<Conn>>> = OnceLock::new();

fn cell() -> &'static Mutex<Option<Conn>> {
    CONN.get_or_init(|| Mutex::new(None))
}

/// 打开管道并容忍瞬时空窗（最多 ~200 ms）
fn open_pipe(path: &str) -> std::io::Result<std::fs::File> {
    let mut last = None;
    for _ in 0..40 {
        match std::fs::OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => return Ok(f),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    Err(last.unwrap())
}

fn pipe_path() -> String {
    std::fs::read_to_string(ipc::pipe_file_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ipc::PIPE_NAME.to_string())
}

/// agent 是否"看起来在"（只看管道名文件，**不建立连接**）。
///
/// 这里踩过一个坑：曾经用 `open_pipe()` 来探活，结果它和本进程自己的常驻连接
/// 抢同一个管道实例（`nMaxInstances=1`），探活失败 → 上层以为"执行器未注入"
/// → 标记功能静默不工作，而日志里一条 tick 都没有。
/// 探活必须是无连接的：有文件就算在，真有问题让第一次调用自己报错。
pub fn agent_present() -> bool {
    std::fs::metadata(ipc::pipe_file_path()).is_ok()
}

/// 真正探一次活（会占用/复用常驻连接）。仅在需要明确结论时用。
pub fn ping() -> bool {
    matches!(send("PING").as_deref(), Some("PONG"))
}

/// 丢弃常驻连接，下次 send 会重读 pipe 文件并重连。
///
/// 执行器热更新时必须调用：新 DLL 会写新的管道名到 pipe 文件，
/// 但只要旧连接还能写，`send` 就会一直复用它、连到旧执行器，
/// 表现为"新函数不在白名单内"反复出现。
pub fn drop_connection() {
    let mut guard = match cell().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    *guard = None;
}

/// 发一条指令，返回原始回复行（`OK ...` / `ERR ...` / `PONG`）
pub fn send(line: &str) -> Option<String> {
    if line.is_empty() {
        return None;
    }
    let guard = match cell().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let mut guard = guard;

    // ① 先试现成连接：写失败 = 连接已断，指令没送达，重连重发是安全的
    if let Some(c) = guard.as_mut() {
        if writeln!(c.w, "{line}").is_ok() {
            let mut reply = String::new();
            match c.r.read_line(&mut reply) {
                Ok(n) if n > 0 && !reply.trim().is_empty() => {
                    return Some(reply.trim().to_string());
                }
                _ => {
                    *guard = None;
                    return None;
                }
            }
        }
        *guard = None;
    }

    // ② 重连
    let path = pipe_path();
    let f = open_pipe(&path).ok()?;
    let w = f.try_clone().ok()?;
    let mut conn = Conn { w, r: BufReader::new(f) };
    if writeln!(conn.w, "{line}").is_err() {
        return None;
    }
    let mut reply = String::new();
    match conn.r.read_line(&mut reply) {
        Ok(n) if n > 0 && !reply.trim().is_empty() => {
            let out = reply.trim().to_string();
            *guard = Some(conn);
            Some(out)
        }
        _ => None,
    }
}

/// 发一条指令，要求回复是 `OK ...`，否则返回 Err（带 agent 的错误码）
pub fn send_ok(line: &str) -> Result<String, String> {
    match send(line) {
        Some(r) if r.starts_with("OK") => Ok(r),
        Some(r) => Err(r),
        None => Err("agent 无响应（未注入 / 总开关关闭 / 正忙）".into()),
    }
}

/// 解析 `... ret=<hex>` 里的帧字节
pub fn parse_ret(reply: &str) -> Option<Vec<u8>> {
    let hex = reply.split("ret=").nth(1)?.trim();
    if hex.len() % 2 != 0 || hex.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).ok()?);
    }
    Some(out)
}

/// 从帧字节里按偏移取 u32 / u8
pub fn u32_at(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
}

pub fn u8_at(buf: &[u8], off: usize) -> Option<u8> {
    buf.get(off).copied()
}
