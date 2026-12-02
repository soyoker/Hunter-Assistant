//! 标记账本 —— 我们自己建了哪些标记。
//!
//! 为什么要单独记账：游戏的 `MarkersWorldSubsystem` 里混着领地标记、设施标记、
//! 玩家手动标记、以及（如果装了）其他 mod 建的标记。撤销时**只能撤自己的**，
//! 否则会误删玩家自己的标记。
//!
//! 账本落盘（`%LOCALAPPDATA%\hunter-assistant\markers.tsv`）是为了跨进程：
//! 助手崩了/被强杀后重启，仍能认出"这些是我上次建的"，从而收干净。
//! 正常关窗则由 `worker::shutdown()` 当场撤完（1.2 秒预算）。
//! 顺带纠正一条早先写在文档里的说法：执行器（`ha-agent`）**没有**心跳自清 ——
//! 它在游戏里只负责执行调用，不判断宿主是否还在。所以宿主没了就只剩账本这一条路。

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 单只动物追踪标记
    Animal,
    /// 种群（群）标记
    Group,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Animal => "animal",
            Kind::Group => "group",
        }
    }
    fn parse(s: &str) -> Kind {
        if s == "group" {
            Kind::Group
        } else {
            Kind::Animal
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub uid: i32,
    pub marker: usize,
    pub kind: Kind,
    /// 建标记时的类名 —— 换图后用来判断这条记录是不是上个世界的
    pub class: String,
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub entries: Vec<Entry>,
}

fn path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("hunter-assistant").join("markers.tsv")
}

impl Ledger {
    pub fn load() -> Ledger {
        let mut l = Ledger::default();
        let Ok(text) = std::fs::read_to_string(path()) else {
            return l;
        };
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 4 {
                continue;
            }
            let (Ok(uid), Ok(marker)) = (f[0].parse::<i32>(), usize::from_str_radix(f[1], 16)) else {
                continue;
            };
            l.entries.push(Entry {
                uid,
                marker,
                kind: Kind::parse(f[2]),
                class: f[3].to_string(),
            });
        }
        l
    }

    pub fn save(&self) -> std::io::Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = String::new();
        for e in &self.entries {
            out.push_str(&format!(
                "{}\t{:X}\t{}\t{}\n",
                e.uid,
                e.marker,
                e.kind.tag(),
                e.class
            ));
        }
        std::fs::write(p, out)
    }

    /// 记一笔；同一只动物同一类型只留最新的一条
    pub fn put(&mut self, uid: i32, marker: usize, kind: Kind, class: &str) {
        self.entries
            .retain(|e| !(e.uid == uid && e.kind == kind));
        self.entries.push(Entry {
            uid,
            marker,
            kind,
            class: class.to_string(),
        });
    }

    pub fn has(&self, uid: i32, kind: Kind) -> bool {
        self.entries.iter().any(|e| e.uid == uid && e.kind == kind)
    }

    pub fn take(&mut self, uid: i32, kind: Kind) -> Option<usize> {
        let pos = self
            .entries
            .iter()
            .position(|e| e.uid == uid && e.kind == kind)?;
        Some(self.entries.remove(pos).marker)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
