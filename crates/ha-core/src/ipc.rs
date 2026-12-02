//! 外部大脑 ↔ 进程内 agent 的 IPC 协议（具名管道，行文本）。
//!
//! 核心约束：**只传整数身份，绝不传活动 UObject 指针**。
//! 指令里带的是"断言值"（下标 + 期望类地址 + 期望小整数），进程内必须现场重新解析
//! 下标得到对象、再逐项比对；对不上就拒绝执行。
//! 这样换图/对象复用后过期指令自动失效，而不是把 ProcessEvent 打到野指针上。
//!
//! 指令形态：
//!   PING                              -> PONG
//!   QUERY <index> <class_hex> <unique_id>  -> OK MARKED 1|0 | ERR <reason>   （只读）
//!   INVOKE <index> <class_hex> <unique_id> <receiver_hex> <func_hex> <parms_size>
//!                                        -> OK <parms-hex> | ERR <reason>
//!   ADD <index> <class_hex> <unique_id>    -> OK ADD <index> <marker> | ERR <reason>
//!   REMOVE <index> <class_hex> <unique_id> -> OK REMOVE <index> | ERR <reason>
//!   CLEAR                             -> OK CLEAR <n>
//!   SYNC                              -> OK SYNC <guobject_array> <fname_pool> <objects>
//!   QUIT                              -> OK BYE

pub const PIPE_NAME: &str = r"\\.\pipe\hunterassist";

/// 每个 agent 进程用独立管道名：允许多个游戏实例共存，也避免旧版本占名。
///
/// `nonce` 让**同一进程里的新旧两份执行器也能共存**：DLL 一旦加载就无法卸载，
/// 想要热更新只能注入新的那份，而新那份必须用一个新名字，
/// 否则会和旧的那份抢同一个管道（CreateNamedPipe 失败，新版等于没装上）。
pub fn pipe_name_for(pid: u32, nonce: u64) -> String {
    format!(r"\\.\pipe\hunterassist_{}_{}", pid, nonce)
}

/// 当前应连接的管道名由 agent 写入该文件（%LOCALAPPDATA%\hunter-assistant\agent.pipe）
pub fn pipe_file_path() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(base)
        .join("hunter-assistant")
        .join("agent.pipe")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Ping,
    Add(Target),
    Remove(Target),
    /// 只读查询：这只动物当前是否带标记（调 ContainsMarker，无副作用）
    QueryMarker(Target),
    /// 白名单函数调用。
    /// 地址与参数尺寸**由外部大脑解析后提供**，进程内只做校验与执行 ——
    /// 避免 agent 里出现"扫全名池找函数"这种又慢又容易卡住游戏线程的操作。
    Invoke {
        target: Target,
        /// 调用接收者（UObject*）。为空则由 agent 用 target 解析出的对象
        receiver: u64,
        /// 已解析的 UFunction 地址
        func: u64,
        /// 期望的 ParmsSize（必须与函数元信息一致，否则拒绝）
        parms_size: u16,
        /// 参数填充（偏移 + 语义值）。每一项进进程内都要和函数自带参数表比对
        fills: Vec<Fill>,
    },
    /// 写对象里"真实声明过的字段"。
    /// 不接受任意地址：字段名现场解析，类型必须与声明一致，写完回读确认。
    SetField {
        target: Target,
        field: String,
        kind: FieldKind,
        value: i64,
    },
    Clear,
    Sync,
    /// 全局开关：ENABLE 1 / ENABLE 0
    Enable(bool),
    /// 从游戏的"已追踪动物 ID"列表里摘掉这些 ID。
    ///
    /// 为什么需要它：`RemoveUserMarker` 把标记对象撤了，但游戏把 ID 留在
    /// `m_trackedAnimals` 里，于是**同一只动物再也建不上标记**（返回空）。
    /// 只摘我们自己建的 ID，绝不动别人的。
    TrimTracked(Vec<i32>),
    /// 清空整张"已追踪 ID"表（用于清理历史遗留；不影响存档进度）
    TrimAll,
    /// 查询当前策略与状态
    Status,
    /// 复位熔断器（连续失败后需要人工确认才能继续）
    Reset,
    Quit,
    Unknown(String),
}

/// 一条"针对某只动物"的指令所携带的全部断言值（全部是整数，不含活动指针语义）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub index: u32,
    /// 采集时看到的类对象地址 —— 进程内用来断言"这个下标还是同一类"
    pub class_ptr: u64,
    /// 采集时 +0x5BC 的经济 ID —— 强断言，用于区分"同类的两只动物"
    pub unique_id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Pong,
    Ok(String),
    Err(String),
}

impl Command {
    pub fn parse(line: &str) -> Command {
        let mut it = line.split_whitespace();
        let verb = it.next().unwrap_or("").to_ascii_uppercase();
        match verb.as_str() {
            "PING" => Command::Ping,
            "QUERY" | "ADD" | "REMOVE" => {
                let index = it.next().and_then(|v| v.parse::<u32>().ok());
                let class_ptr = it.next().and_then(parse_hex);
                let unique_id = it.next().and_then(|v| v.parse::<i32>().ok());
                match (index, class_ptr, unique_id) {
                    (Some(index), Some(class_ptr), Some(unique_id)) => {
                        let t = Target { index, class_ptr, unique_id };
                        match verb.as_str() {
                            "ADD" => Command::Add(t),
                            "REMOVE" => Command::Remove(t),
                            _ => Command::QueryMarker(t),
                        }
                    }
                    _ => Command::Unknown(line.to_string()),
                }
            }
            "INVOKE" => {
                let index = it.next().and_then(|v| v.parse::<u32>().ok());
                let class_ptr = it.next().and_then(parse_hex);
                let unique_id = it.next().and_then(|v| v.parse::<i32>().ok());
                let receiver = it.next().and_then(parse_hex);
                let func = it.next().and_then(parse_hex);
                let parms_size = it.next().and_then(|v| v.parse::<u16>().ok());
                let mut fills = Vec::new();
                let mut bad = false;
                for tok in it {
                    match Fill::parse(tok) {
                        Some(f) => fills.push(f),
                        None => {
                            bad = true;
                            break;
                        }
                    }
                }
                match (index, class_ptr, unique_id, receiver, func, parms_size) {
                    (
                        Some(index),
                        Some(class_ptr),
                        Some(unique_id),
                        Some(receiver),
                        Some(func),
                        Some(parms_size),
                    ) if !bad => Command::Invoke {
                        target: Target { index, class_ptr, unique_id },
                        receiver,
                        func,
                        parms_size,
                        fills,
                    },
                    _ => Command::Unknown(line.to_string()),
                }
            }
            "SETFIELD" => {
                let index = it.next().and_then(|v| v.parse::<u32>().ok());
                let class_ptr = it.next().and_then(parse_hex);
                let unique_id = it.next().and_then(|v| v.parse::<i32>().ok());
                let field = it.next().map(|s| s.to_string());
                let kind = it.next().and_then(FieldKind::parse);
                let raw = it.next();
                // obj 类型的取值是十六进制地址，其余是十进制
                let value: Option<i64> = match (kind, raw) {
                    (Some(FieldKind::Object), Some(v)) => parse_hex(v).map(|h| h as i64),
                    (_, Some(v)) => v.parse::<i64>().ok(),
                    _ => None,
                };
                match (index, class_ptr, unique_id, field, kind, value) {
                    (
                        Some(index),
                        Some(class_ptr),
                        Some(unique_id),
                        Some(field),
                        Some(kind),
                        Some(value),
                    ) => Command::SetField {
                        target: Target { index, class_ptr, unique_id },
                        field,
                        kind,
                        value,
                    },
                    _ => Command::Unknown(line.to_string()),
                }
            }
            "TRIMALL" => Command::TrimAll,
            "TRIMTRACKED" => {
                let ids: Vec<i32> = it
                    .next()
                    .map(|s| {
                        s.split(',')
                            .filter_map(|v| v.trim().parse::<i32>().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    Command::Unknown(line.to_string())
                } else {
                    Command::TrimTracked(ids)
                }
            }
            "ENABLE" => Command::Enable(truthy(it.next().unwrap_or("1"))),
            "DISABLE" => Command::Enable(false),
            "STATUS" => Command::Status,
            "RESET" => Command::Reset,
            "CLEAR" => Command::Clear,
            "SYNC" => Command::Sync,
            "QUIT" => Command::Quit,
            _ => Command::Unknown(line.to_string()),
        }
    }

    pub fn encode(&self) -> String {
        match self {
            Command::Ping => "PING".into(),
            Command::Add(t) => format!("ADD {} {:X} {}", t.index, t.class_ptr, t.unique_id),
            Command::Remove(t) => format!("REMOVE {} {:X} {}", t.index, t.class_ptr, t.unique_id),
            Command::QueryMarker(t) => format!("QUERY {} {:X} {}", t.index, t.class_ptr, t.unique_id),
            Command::Invoke {
                target,
                receiver,
                func,
                parms_size,
                fills,
            } => {
                let mut s = format!(
                    "INVOKE {} {:X} {} {:X} {:X} {}",
                    target.index, target.class_ptr, target.unique_id, receiver, func, parms_size
                );
                for f in fills {
                    s.push(' ');
                    s.push_str(&f.encode());
                }
                s
            }
            Command::SetField {
                target,
                field,
                kind,
                value,
            } => format!(
                "SETFIELD {} {:X} {} {} {} {}",
                target.index,
                target.class_ptr,
                target.unique_id,
                field,
                kind.as_str(),
                value
            ),
            Command::Clear => "CLEAR".into(),
            Command::Sync => "SYNC".into(),
            Command::Enable(v) => format!("ENABLE {}", *v as u8),
            Command::TrimAll => "TRIMALL".into(),
            Command::TrimTracked(ids) => format!(
                "TRIMTRACKED {}",
                ids.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",")
            ),
            Command::Status => "STATUS".into(),
            Command::Reset => "RESET".into(),
            Command::Quit => "QUIT".into(),
            Command::Unknown(s) => s.clone(),
        }
    }
}

impl Reply {
    pub fn parse(line: &str) -> Reply {
        let line = line.trim();
        if line.eq_ignore_ascii_case("PONG") {
            return Reply::Pong;
        }
        if let Some(rest) = line.strip_prefix("OK ") {
            return Reply::Ok(rest.to_string());
        }
        if let Some(rest) = line.strip_prefix("ERR ") {
            return Reply::Err(rest.to_string());
        }
        Reply::Err(format!("无法解析的回复: {}", line))
    }

    pub fn encode(&self) -> String {
        match self {
            Reply::Pong => "PONG".into(),
            Reply::Ok(s) => format!("OK {}", s),
            // 错误码写在消息最前面：`ERR STALE_INDEX 下标 3 已失效`
            //
            // 之前 ctl 靠 `err.contains("已失效")` 这类关键词猜"要不要丢弃缓存重建"
            // （`ops_should_rebuild`），文案一改就静默失效 —— 而失效的后果是
            // 世界重载后一直用旧下标重试，标记全部建不上，还看不出原因。
            // 现在语义走码、描述走文案，改文案不再影响控制流。
            //
            // 用 `ErrCode::x.tagged(msg)` 生成带码文本；未打码的走 `split_err` 兜底分类，
            // 所以 agent 与 ctl 版本不一致时行为不会比以前差。
            Reply::Err(s) => format!("ERR {}", s),
        }
    }
}

/// 协议级错误码 —— **控制流看它，不看文案**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrCode {
    /// 下标 / 类指针 / 经济 ID 对不上：对象被销毁或复用，世界多半已重载。
    /// ctl 收到这个应当丢弃缓存重建，而不是原地重试。
    StaleIndex,
    /// 引擎未定位（对象表/名字池还没就绪）
    NoEngine,
    /// 熔断已跳闸，功能自动关闭
    Breaker,
    /// 游戏线程忙 / 等待超时 —— 可稍后重试
    Busy,
    /// 白名单、填充规格、越界等校验拒绝 —— 重试无用
    Denied,
    /// 其它
    Other,
}

impl ErrCode {
    pub fn tag(self) -> &'static str {
        match self {
            ErrCode::StaleIndex => "STALE_INDEX",
            ErrCode::NoEngine => "NO_ENGINE",
            ErrCode::Breaker => "BREAKER",
            ErrCode::Busy => "BUSY",
            ErrCode::Denied => "DENIED",
            ErrCode::Other => "OTHER",
        }
    }

    pub fn from_tag(t: &str) -> ErrCode {
        match t {
            "STALE_INDEX" => ErrCode::StaleIndex,
            "NO_ENGINE" => ErrCode::NoEngine,
            "BREAKER" => ErrCode::Breaker,
            "BUSY" => ErrCode::Busy,
            "DENIED" => ErrCode::Denied,
            _ => ErrCode::Other,
        }
    }

    /// 生成带码的错误文本（给 `Reply::Err` 用）
    pub fn tagged(self, msg: impl Into<String>) -> String {
        format!("{} {}", self.tag(), msg.into())
    }
}

/// 从 `Reply::Err` 的原始文本里解出 (错误码, 人话描述)。
///
/// **向后兼容**：agent 是旧版本时文本里没有码，此时按关键词兜底分类 ——
/// 保证 ctl 与旧 agent 混跑时行为不比以前差。
pub fn split_err(raw: &str) -> (ErrCode, &str) {
    let body = raw.strip_prefix("ERR ").unwrap_or(raw);
    let mut it = body.splitn(2, ' ');
    let head = it.next().unwrap_or("");
    let rest = it.next().unwrap_or("");
    if let Some(code) = KNOWN.iter().find(|t| **t == head) {
        return (ErrCode::from_tag(code), rest);
    }
    (legacy_classify(body), body)
}

const KNOWN: [&str; 6] = [
    "STALE_INDEX",
    "NO_ENGINE",
    "BREAKER",
    "BUSY",
    "DENIED",
    "OTHER",
];

/// 旧版 agent 没有错误码时的兜底分类（关键词法，仅用于兼容）
fn legacy_classify(msg: &str) -> ErrCode {
    if msg.contains("已失效") || msg.contains("类不匹配") || msg.contains("经济 ID 不匹配") {
        ErrCode::StaleIndex
    } else if msg.contains("引擎未就绪") {
        ErrCode::NoEngine
    } else if msg.contains("熔断") {
        ErrCode::Breaker
    } else if msg.contains("超时") {
        ErrCode::Busy
    } else if msg.contains("拒绝") || msg.contains("越界") || msg.contains("白名单") {
        ErrCode::Denied
    } else {
        ErrCode::Other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Int,
    Bool,
    Float,
    /// 对象指针（8 字节）—— 用于把字段指向某个 UObject
    Object,
}

impl FieldKind {
    pub fn parse(s: &str) -> Option<FieldKind> {
        match s {
            "int" => Some(FieldKind::Int),
            "bool" => Some(FieldKind::Bool),
            "float" => Some(FieldKind::Float),
            "obj" => Some(FieldKind::Object),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::Int => "int",
            FieldKind::Bool => "bool",
            FieldKind::Float => "float",
            FieldKind::Object => "obj",
        }
    }
    /// 该类型在内存里的字节宽度
    pub fn width(self) -> usize {
        match self {
            FieldKind::Int | FieldKind::Float => 4,
            FieldKind::Bool => 1,
            FieldKind::Object => 8,
        }
    }
}

/// 一个参数的填充值。**语义而非地址**：内部要么现场解析，要么是纯数值。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FillValue {
    /// 目标对象本身（由下标现场解析出来，外部不知道也不需要知道它的地址）
    Target,
    /// 明确指定的对象地址 —— 进程内仍会校验它是个合法 UObject
    Object(u64),
    Bool(bool),
    U32(u32),
    F32(f32),
    /// `FVector`（3 × double，24 字节，UE5 LWC 布局）。用于 `SetLocation(FVector)` 这类收结构体的函数。
    ///
    /// 为什么必须有它：`FVector` 在内联参数区是 3 个 `double`，用 `@0=f32` 或
    /// `@8=f32` 都填不进去（执行器按参数表的**字段偏移**匹配，FVector 只占 +0 一项）。
    /// 少这个类型，`UCommonMarker::SetLocation` 就永远调不了，marker 的 `m_location`
    /// 一直是 (0,0,0) —— 图标会被摆到世界原点，屏幕上什么都看不到。
    Vec3(f64, f64, f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fill {
    pub offset: u32,
    pub value: FillValue,
}

impl Fill {
    pub fn parse(tok: &str) -> Option<Fill> {
        let rest = tok.strip_prefix('@')?;
        let (off, val) = rest.split_once('=')?;
        let offset = off.parse::<u32>().ok()?;
        let (kind, arg) = match val.split_once(':') {
            Some((k, a)) => (k, a),
            None => (val, ""),
        };
        let value = match kind {
            "target" => FillValue::Target,
            "obj" => FillValue::Object(parse_hex(arg)?),
            "bool" => FillValue::Bool(truthy(arg)),
            "u32" => FillValue::U32(arg.parse().ok()?),
            "i32" => FillValue::U32(arg.parse::<i32>().ok()? as u32),
            "f32" => FillValue::F32(arg.parse().ok()?),
            "vec" => {
                let mut it = arg.split(',');
                let x = it.next()?.trim().parse().ok()?;
                let y = it.next()?.trim().parse().ok()?;
                let z = it.next()?.trim().parse().ok()?;
                if it.next().is_some() {
                    return None;
                }
                FillValue::Vec3(x, y, z)
            }
            _ => return None,
        };
        Some(Fill { offset, value })
    }

    pub fn encode(&self) -> String {
        match self.value {
            FillValue::Target => format!("@{}={}", self.offset, "target"),
            FillValue::Object(a) => format!("@{}=obj:{:X}", self.offset, a),
            FillValue::Bool(b) => format!("@{}={}:{}", self.offset, "bool", b as u8),
            FillValue::U32(v) => format!("@{}={}:{}", self.offset, "u32", v),
            FillValue::F32(v) => format!("@{}={}:{}", self.offset, "f32", v),
            FillValue::Vec3(x, y, z) => {
                format!("@{}={}:{},{},{}", self.offset, "vec", x, y, z)
            }
        }
    }
}

fn parse_hex(v: &str) -> Option<u64> {
    u64::from_str_radix(v.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

fn truthy(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 错误码必须能从 wire 文本里解出来，且**旧版无码文本**要按关键词兜底 ——
    /// 否则 ctl 与旧 agent 混跑时会丢掉"该重建缓存"的判断。
    #[test]
    fn err_code_roundtrip() {
        let (c, m) = split_err("ERR STALE_INDEX 下标 3 已失效");
        assert_eq!(c, ErrCode::StaleIndex);
        assert_eq!(m, "下标 3 已失效");

        // 旧 agent：没有码，靠关键词兜底
        let (c, m) = split_err("ERR 下标 3 已失效（对象被销毁）");
        assert_eq!(c, ErrCode::StaleIndex);
        assert!(m.contains("已失效"));

        let (c, _) = split_err("ERR 游戏线程超时未执行（3000ms）");
        assert_eq!(c, ErrCode::Busy);

        let (c, m) = split_err("ERR OTHER 别的错");
        assert_eq!(c, ErrCode::Other);
        assert_eq!(m, "别的错");

        // 打码函数与解析函数必须互为逆
        let tagged = ErrCode::Breaker.tagged("熔断了");
        let (c, m) = split_err(&tagged);
        assert_eq!(c, ErrCode::Breaker);
        assert_eq!(m, "熔断了");
    }

    /// `FVector` 参数（3 × double）必须能原样往返。
    /// 这是 `CommonMarker::SetLocation` 的唯一填充方式，坏了就等于标记永远没有位置。
    #[test]
    fn vec_fill_roundtrip() {
        let f = Fill::parse("@0=vec:1.5,-2.25,300").expect("应该能解析");
        assert_eq!(f.value, FillValue::Vec3(1.5, -2.25, 300.0));
        assert_eq!(f.encode(), "@0=vec:1.5,-2.25,300");
        // 分量少一个 / 多一个都必须拒绝，绝不做"尽力而为"的截断
        assert!(Fill::parse("@0=vec:1,2").is_none());
        assert!(Fill::parse("@0=vec:1,2,3,4").is_none());
        assert!(Fill::parse("@0=vec:a,b,c").is_none());
    }

    #[test]
    fn roundtrip_commands() {
        for cmd in [
            Command::Ping,
            Command::Add(Target { index: 678, class_ptr: 0x7FF7_1234_ABCD, unique_id: 7 }),
            Command::Remove(Target { index: 0, class_ptr: 0, unique_id: -1 }),
            Command::QueryMarker(Target { index: 424185, class_ptr: 0x7FE7, unique_id: 3 }),
            Command::Invoke {
                target: Target { index: 7, class_ptr: 0xABC, unique_id: 1 },
                receiver: 0x1234,
                func: 0x7FF7_4444_5555,
                parms_size: 24,
                fills: vec![
                    Fill { offset: 0, value: FillValue::Target },
                    Fill { offset: 8, value: FillValue::Bool(true) },
                    Fill { offset: 0x10, value: FillValue::Object(0x7FEC_1234_5678) },
                    Fill { offset: 0x14, value: FillValue::U32(40000) },
                    Fill { offset: 0x18, value: FillValue::F32(1.5) },
                ],
            },
            Command::SetField {
                target: Target { index: 84335, class_ptr: 0x7FEF_06FD_E400, unique_id: i32::MIN },
                field: "m_maximumAnimalTrackingMarkersCount".into(),
                kind: FieldKind::Int,
                value: 64,
            },
            Command::Clear,
            Command::Sync,
            Command::Enable(false),
            Command::Enable(true),
            Command::Status,
            Command::Quit,
        ] {
            assert_eq!(Command::parse(&cmd.encode()), cmd);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(Command::parse("ADD abc ABCD 1"), Command::Unknown(_)));
        assert!(matches!(Command::parse("ADD 5 ABCD"), Command::Unknown(_)));
        assert!(matches!(Command::parse("HELLO"), Command::Unknown(_)));
    }

    #[test]
    fn reply_roundtrip() {
        assert_eq!(
            Reply::parse(&Reply::Ok("ADD 1 0xABC".into()).encode()),
            Reply::Ok("ADD 1 0xABC".into())
        );
        assert_eq!(Reply::parse("PONG"), Reply::Pong);
    }
}
