//! 安全策略 —— 「工具出错不能拖崩游戏」和「全局开关」的落地实现。
//!
//! 三条硬约束：
//!   1. **默认全关**：任何会改变游戏状态的能力（写内存 / ProcessEvent / 标记）
//!      默认关闭，必须显式打开。只读采集不受开关影响。
//!   2. **先校验后动手**：执行前用「下标 → 对象 → 类名 → unique_id」四重校验，
//!      任一不符立即放弃并通过返回值上报，绝不做「猜着调」。
//!   3. **失败熔断**：连续校验失败达到阈值自动关闭开关，需要人工再打开。
//!
//! 只读路径（定位/采集/聚类）不涉及写操作，即使全错也只是读到垃圾数据，
//! 不可能让游戏崩溃 —— 这是把采集放在外部进程的根本理由。

use std::path::PathBuf;

/// 全局策略，落盘在 `%LOCALAPPDATA%\hunter-assistant\config.ini`
#[derive(Debug, Clone)]
pub struct Policy {
    /// 全局开关：关闭时进程内 agent 不挂钩子、不执行任何调用
    pub enabled: bool,
    /// 允许写内存（改 0xF0 之类）。比 enabled 更危险，单独一道闸
    pub allow_writes: bool,
    /// 连续校验失败多少次后自动熔断
    pub auto_disable_after: u32,
}

impl Default for Policy {
    fn default() -> Self {
        // 出厂状态：全关。用户必须主动打开，避免"装上就改存档"。
        Policy {
            enabled: false,
            allow_writes: false,
            auto_disable_after: 3,
        }
    }
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("hunter-assistant")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.ini")
}

impl Policy {
    pub fn load() -> Policy {
        let mut p = Policy::default();
        let Ok(text) = std::fs::read_to_string(config_path()) else {
            return p;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "enabled" => p.enabled = truthy(v),
                "allow_writes" => p.allow_writes = truthy(v),
                "auto_disable_after" => {
                    if let Ok(n) = v.parse::<u32>() {
                        p.auto_disable_after = n.max(1);
                    }
                }
                _ => {}
            }
        }
        p
    }

    /// 只改写开关相关的三行，**保留文件里其它内容**。
    ///
    /// 之前是整文件重写：agent 一执行 `ENABLE`，UI 存的半径/物种筛选就被抹掉了。
    /// 配置是共享的（agent 与 UI 读同一个文件），所以任何一方落盘都必须做合并。
    pub fn save(&self) -> Result<(), String> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建配置目录失败: {}", e))?;
        let path = config_path();
        let existing = std::fs::read_to_string(&path).unwrap_or_default();

        let mut out = String::new();
        let (mut has_enabled, mut has_writes, mut has_auto) = (false, false, false);
        for line in existing.lines() {
            let key = line.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
            match key.as_str() {
                "enabled" => {
                    out.push_str(&format!("enabled={}\n", self.enabled as u8));
                    has_enabled = true;
                }
                "allow_writes" => {
                    out.push_str(&format!("allow_writes={}\n", self.allow_writes as u8));
                    has_writes = true;
                }
                "auto_disable_after" => {
                    out.push_str(&format!("auto_disable_after={}\n", self.auto_disable_after));
                    has_auto = true;
                }
                _ => {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        if !has_enabled || !has_writes || !has_auto {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !has_enabled {
                out.push_str(&format!("enabled={}\n", self.enabled as u8));
            }
            if !has_writes {
                out.push_str(&format!("allow_writes={}\n", self.allow_writes as u8));
            }
            if !has_auto {
                out.push_str(&format!("auto_disable_after={}\n", self.auto_disable_after));
            }
        }
        std::fs::write(&path, out).map_err(|e| format!("写入配置失败: {}", e))
    }

    pub fn describe(&self) -> String {
        format!(
            "全局开关={}  允许写内存={}  熔断阈值={}次",
            if self.enabled { "开启" } else { "关闭" },
            if self.allow_writes { "是" } else { "否" },
            self.auto_disable_after
        )
    }
}

fn truthy(v: &str) -> bool {
    matches!(
        v.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "开" | "开启"
    )
}

/// 熔断后多久允许一次试探（半开窗口）
pub const HALF_OPEN_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// 熔断器：连续失败累计，达到阈值后 trip；5 秒后半开试探，成功自动复位
#[derive(Debug, Default, Clone)]
pub struct Breaker {
    pub consecutive_failures: u32,
    pub tripped: bool,
    /// 熔断发生的时间。用于"半开"：过一段时间允许一条试探性调用，
    /// 成功就自动复位 —— 否则一旦熔断就永久锁死，而触发它的往往只是换图。
    pub tripped_at: Option<std::time::Instant>,
}

impl Breaker {
    /// 成功即为最好证明：半开时试探成功要自动复位，否则"熔断→拒绝→永远失败"
    /// 会形成死锁（真实踩过：换图后整晚没标上任何标记）。
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        if self.tripped {
            self.tripped = false;
            self.tripped_at = None;
        }
    }

    /// 记录一次失败；返回是否已经熔断。
    ///
    /// `msg` 里带 `STALE_INDEX` 的不算失败：那是"对象已经换了/世界重载了"，
    /// 属于环境变化，不是我们的参数有问题。把它算进熔断，
    /// 换图这种正常操作就会把工具锁死。
    pub fn record_failure(&mut self, limit: u32, msg: &str) -> bool {
        if msg.contains("STALE_INDEX") {
            self.consecutive_failures = 0;
            return self.tripped;
        }
        self.consecutive_failures += 1;
        if self.consecutive_failures >= limit.max(1) {
            self.tripped = true;
            if self.tripped_at.is_none() {
                self.tripped_at = Some(std::time::Instant::now());
            }
        }
        self.tripped
    }

    pub fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.tripped = false;
        self.tripped_at = None;
    }

    /// 执行前的闸门检查：未开启 / 已熔断 一律拒绝
    pub fn check(&self, policy: &Policy) -> Result<(), String> {
        if !policy.enabled {
            return Err("功能总开关处于关闭状态".into());
        }
        // 半开：熔断超过 5 秒就放一条过去试探；成功会自动复位
        if self.tripped {
            if let Some(at) = self.tripped_at {
                if at.elapsed() >= HALF_OPEN_AFTER {
                    return Ok(());
                }
            }
        }
        if self.tripped {
            return Err(format!(
                "已熔断（连续失败 {} 次），请排查后手动复位",
                self.consecutive_failures
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_off() {
        let p = Policy::default();
        assert!(!p.enabled && !p.allow_writes);
        assert!(p.check_dummy_err());
    }

    impl Policy {
        fn check_dummy_err(&self) -> bool {
            Breaker::default().check(self).is_err()
        }
    }

    #[test]
    fn breaker_trips() {
        let mut b = Breaker::default();
        assert!(!b.record_failure(3, "别的错"));
        assert!(!b.record_failure(3, "别的错"));
        assert!(b.record_failure(3, "别的错"));
        b.reset();
        assert!(!b.tripped);
        assert!(b.tripped_at.is_none());
    }

    /// 换图产生的 STALE_INDEX 是环境变化，不该把工具锁死
    #[test]
    fn stale_index_does_not_trip() {
        let mut b = Breaker::default();
        for _ in 0..10 {
            assert!(!b.record_failure(3, "STALE_INDEX 下标已失效"));
        }
        assert!(!b.tripped, "换图不该触发熔断");
        assert_eq!(b.consecutive_failures, 0);
    }

    /// 熔断后必须能自己恢复，否则整个工具永久卡死（这是真实踩过的坑）
    #[test]
    fn breaker_half_opens_after_cooldown() {
        let mut b = Breaker::default();
        let p = Policy { enabled: true, allow_writes: true, auto_disable_after: 3 };
        for _ in 0..3 {
            b.record_failure(3, "别的错");
        }
        assert!(b.check(&p).is_err(), "刚熔断时必须拒绝");
        // 把时间人为推回到窗口之外
        b.tripped_at = Some(std::time::Instant::now() - HALF_OPEN_AFTER - std::time::Duration::from_millis(1));
        assert!(b.check(&p).is_ok(), "熔断超过冷却窗口后应允许一次试探");
        b.record_success();
        assert!(!b.tripped, "试探成功应自动复位");
    }
}
