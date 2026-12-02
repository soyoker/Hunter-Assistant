//! 指令执行器 —— 进程内 agent 的唯一入口。
//!
//! 所有会改变游戏状态的动作都必须经过这里，且依次过三道闸：
//!   1. `Policy.enabled`（全局开关，默认关）
//!   2. `Breaker`（连续失败熔断）
//!   3. `guard::verify`（下标 → 对象 → 类 → 身份 现场校验）
//!
//! 任何一道不过就返回 `Reply::Err`，**不做任何"尽力而为"的调用**。
//! 这样"工具出错"的最坏后果是这一条指令被拒绝，而不是把游戏打崩。

use ha_core::bucket::ClassBuckets;
use ha_core::call::{self, FunctionInfo};
use ha_core::ipc::Target;
use ha_core::mem::MemoryReader;
use ha_core::guard;
use ha_core::ipc::{Command, FieldKind, Fill, FillValue, Reply};
use ha_core::props;
use ha_core::safety::{Breaker, Policy};
use ha_core::Engine;

/// 白名单规则：名字 + 接收者必须是哪个类的派生（空表示不限）+ 是否纯读取
struct Rule {
    name: &'static str,
    receiver_class: &'static str,
    pure: bool,
}

/// 允许被调用的函数。**这是唯一入口**，不在表里的一律拒绝。
///
/// 只放"参数表已经现场核对过"的函数：参数名/类型/偏移来自 `props`，
/// 而不是照抄旧项目常量或凭 ParmsSize 猜。
const WHITELIST: &[Rule] = &[
    Rule { name: "K2_GetActorLocation", receiver_class: "", pure: true },
    Rule { name: "ContainsMarker", receiver_class: "MarkersWorldSubsystem", pure: true },
    Rule { name: "AddMarker", receiver_class: "MarkersWorldSubsystem", pure: false },
    Rule { name: "RemoveMarker", receiver_class: "MarkersWorldSubsystem", pure: false },
    Rule { name: "SetMarkerReplicates", receiver_class: "MarkersWorldSubsystem", pure: false },
    // 把 marker 摆到世界坐标上。不调它，`m_location` 会一直是 (0,0,0)：
    // HUD 把 widget 投影到世界原点，屏幕上根本看不到图标（2026-11-18 复查）。
    Rule { name: "SetLocation", receiver_class: "CommonMarker", pure: false },
    // HUD 物种贴图。`fninfo SetBrushFromTexture` 现场显示同名函数有两个实现：
    // Border 版 1 个参数 (ParmsSize=8)、Image 版 2 个参数 (ParmsSize=9)，
    // 后者才是我要的：+0x0 Texture(ObjectProperty) / +0x8 bMatchSize(BoolProperty)。
    // 调用方按 Outer 类名精确选 Image 版；这里用 receiver_class 再挡一道，
    // 避免拿 Border 的函数地址去调 UImage 对象。
    Rule { name: "SetBrushFromTexture", receiver_class: "Image", pure: false },
    Rule { name: "AddTrackingMarker", receiver_class: "UserMarkerSystem", pure: false },
    Rule { name: "AddGroupTrackingMarker", receiver_class: "UserMarkerSystem", pure: false },
    Rule { name: "RemoveUserMarker", receiver_class: "UserMarkerSystem", pure: false },
    Rule { name: "CreateMarkerFromAsset", receiver_class: "CommonMarker", pure: false },
    // 挂父对象必须走游戏自己的接口：只有它会登记父子关系，Actor 被销毁时
    // 游戏才会把 marker 的父指针清掉。绕过它直接写 `m_attachParent` 会留下
    // 悬空指针，游戏下一帧 `IsValid(父指针)` 读已释放的页 → 崩溃。
    Rule { name: "AttachToActor", receiver_class: "CommonMarker", pure: false },
    // 语义读取：只回答"这只动物算什么年龄类 / 几星"，不改任何游戏状态。
    // 它们的价值在于把"自己算"换成"问游戏"，所以必须留在白名单里。
    Rule { name: "GetAnimalAgeCategoryFromAnimal", receiver_class: "AnimalStaticDataFunctionLibrary", pure: true },
    Rule { name: "GetAnimalAgeCategory", receiver_class: "AnimalStaticDataFunctionLibrary", pure: true },
    Rule { name: "GetTrophyRating", receiver_class: "TrophiesWorldSubsystem", pure: true },
    Rule { name: "GetAnimalTrophyQualityFromAnimal", receiver_class: "TrophiesWorldSubsystem", pure: true },
    Rule { name: "GetHuntRatingFromAnimal", receiver_class: "AnimalClaimBlueprintFunctionLibrary", pure: true },
    // 由动物经济 ID 反查它所属的 TerritoryData（群公母数在那上面）。纯读取。
    Rule { name: "GetAnimalTerritoryData", receiver_class: "AnimalCommonBlueprintFunctionLibrary", pure: true },
    // 注：分析类函数（AnalyseStart / OnAnimalAnalyseFinished 等）已从白名单移除。
    // 它们会走完游戏自己的分析流程并产出不可撤销的物种进度，不属于标记工具职责。
];

pub struct AgentState {
    pub policy: Policy,
    pub breaker: Breaker,
    pub engine: Option<Engine>,
    /// 懒解析缓存：MarkersWorldSubsystem 实例
    subsystem: Option<usize>,
    /// 懒解析缓存：ContainsMarker 的 UFunction
    contains_marker: Option<usize>,
}

impl AgentState {
    pub fn new(engine: Option<Engine>) -> Self {
        AgentState {
            policy: Policy::load(),
            breaker: Breaker::default(),
            engine,
            subsystem: None,
            contains_marker: None,
        }
    }

    pub fn status(&self) -> String {
        format!(
            "enabled={} allow_writes={} tripped={} failures={} engine={} hook={} calls={} game_tid={}",
            self.policy.enabled as u8,
            self.policy.allow_writes as u8,
            self.breaker.tripped as u8,
            self.breaker.consecutive_failures,
            if self.engine.is_some() { "ready" } else { "none" },
            if crate::hook::TRAMPOLINE.load(std::sync::atomic::Ordering::Relaxed) != 0 {
                "on"
            } else {
                "off"
            },
            crate::dispatch::total_calls(),
            crate::dispatch::game_thread()
        )
    }

    /// 统一入口
    pub fn handle(&mut self, cmd: Command) -> Reply {
        match cmd {
            Command::Ping => Reply::Pong,

            Command::Status => Reply::Ok(self.status()),

            Command::Reset => {
                self.breaker.reset();
                crate::log("[exec] 熔断器已复位");
                Reply::Ok(format!("已复位 | {}", self.status()))
            }

            Command::Enable(on) => {
                // 先读盘再改：外部 `switch` 命令是**只写文件**的，agent 手里的
                // 副本可能已经过时。旧实现直接拿旧副本改 enabled 再 save，
                // 会把磁盘上刚改过的 allow_writes 覆盖回旧值 ——
                // 表现就是「switch writes on 了，agent 却还说没开」。
                let mut p = Policy::load();
                p.enabled = on;
                if !on {
                    p.allow_writes = false;
                    self.breaker.reset();
                }
                self.policy = p;
                if let Err(e) = self.policy.save() {
                    return Reply::Err(e);
                }
                let mut extra = String::new();
                if on && self.policy.allow_writes {
                    match self.arm_hook() {
                        Ok(msg) => extra = format!(" | {}", msg),
                        Err(e) => extra = format!(" | 钩子未装: {}", e),
                    }
                }
                Reply::Ok(format!("{}{}", self.status(), extra))
            }

            Command::Sync => {
                let Some(engine) = self.engine.as_ref() else {
                    return Reply::Err(
                        ha_core::ipc::ErrCode::NoEngine.tagged("引擎未就绪"),
                    );
                };
                Reply::Ok(format!(
                    "gu=0x{:X} pool=0x{:X} chunks={} items_capacity={}",
                    engine.located.guobject_array,
                    engine.fname_pool,
                    engine.objects.num_chunks,
                    engine.objects.capacity()
                ))
            }

            Command::Add(target) => {
                // 闸门 1/2
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                match self.try_mark(target, true) {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        let tripped = self
                            .breaker
                            .record_failure(self.policy.auto_disable_after, &e);
                        if tripped {
                            self.policy.enabled = false;
                            let _ = self.policy.save();
                            Reply::Err(format!("{}（已熔断，功能自动关闭）", e))
                        } else {
                            Reply::Err(e)
                        }
                    }
                }
            }

            Command::Remove(target) => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                match self.try_mark(target, false) {
                    Ok(msg) => Reply::Ok(msg),
                    Err(e) => Reply::Err(e),
                }
            }

            Command::Clear => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                // 阶段 4：遍历本 agent 建立的标记并逐个移除
                Reply::Err("阶段 4：批量清理尚未接线".into())
            }

            Command::QueryMarker(target) => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                match self.query_marker(target) {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        self.breaker.record_failure(self.policy.auto_disable_after, &e);
                        Reply::Err(e)
                    }
                }
            }

            Command::Invoke {
                target,
                receiver,
                func,
                parms_size,
                fills,
            } => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                match self.invoke(target, receiver, func, parms_size, &fills) {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        self.breaker.record_failure(self.policy.auto_disable_after, &e);
                        Reply::Err(e)
                    }
                }
            }

            Command::SetField {
                target,
                field,
                kind,
                value,
            } => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                match self.set_field(target, &field, kind, value) {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        self.breaker.record_failure(self.policy.auto_disable_after, &e);
                        Reply::Err(e)
                    }
                }
            }

            Command::TrimAll => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                if !self.policy.allow_writes {
                    return Reply::Err(
                        ha_core::ipc::ErrCode::Denied.tagged("需要 allow_writes 才能清理追踪 ID"),
                    );
                }
                match self.trim_tracked_all() {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        self.breaker.record_failure(self.policy.auto_disable_after, &e);
                        Reply::Err(e)
                    }
                }
            }

            Command::TrimTracked(ids) => {
                if let Err(e) = self.breaker.check(&self.policy) {
                    return Reply::Err(e);
                }
                if !self.policy.allow_writes {
                    return Reply::Err(
                        ha_core::ipc::ErrCode::Denied.tagged("需要 allow_writes 才能清理追踪 ID"),
                    );
                }
                match self.trim_tracked(&ids) {
                    Ok(msg) => {
                        self.breaker.record_success();
                        Reply::Ok(msg)
                    }
                    Err(e) => {
                        self.breaker.record_failure(self.policy.auto_disable_after, &e);
                        Reply::Err(e)
                    }
                }
            }

            Command::Quit => Reply::Ok("BYE".into()),

            Command::Unknown(s) => Reply::Err(format!("未知指令: {}", s)),
        }
    }

    /// 只读查询：这只动物当前是否带标记。
    ///
    /// 走的是完整生产路径：IPC → 现场身份校验 → 游戏线程 → ProcessEvent，
    /// 但调的是 `ContainsMarker`（纯读取），所以即使参数全错，最坏也只是返回 false。
    fn query_marker(&mut self, target: Target) -> Result<String, String> {
        // 先解析目标函数（会短暂占用 &mut self），再借 engine
        let (subsystem, function) = self.resolve_contains_marker()?;
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;

        let id = guard::verify(
            &*engine.proc,
            &engine.objects,
            target.index,
            target.class_ptr,
            target.unique_id,
            ha_core::animal::offsets().unique_id,
        )?;

        let info = FunctionInfo::read(&*engine.proc, function)
            .ok_or_else(|| "读取 UFunction 元信息失败".to_string())?;
        let size = (info.parms_size as usize).max(9);
        if size > 256 {
            return Err(format!("ContainsMarker 参数尺寸异常（{}），拒绝调用", size));
        }
        let mut parms = vec![0u8; size];
        parms[0..8].copy_from_slice(&(id.object as u64).to_le_bytes());

        let parms = std::sync::Arc::new(parms);
        crate::dispatch::call_on_game_thread(
            subsystem as u64,
            function as u64,
            parms.clone(),
            Some(crate::dispatch::Verify {
                object: id.object as u64,
                class: id.class as u64,
                uid: target.unique_id,
                uid_off: ha_core::animal::offsets().unique_id,
            }),
            3000,
        )?;
        let marked = parms.get(8).copied().unwrap_or(0) != 0;
        Ok(format!(
            "MARKED {}  (index={} obj=0x{:X} parms={})",
            marked as u8, id.index, id.object, size
        ))
    }

    /// 白名单函数调用。
    ///
    /// 参数不再"按函数名特判 fill"，而是由外部下发 `fills`（偏移 + 语义值），
    /// 进程内用**函数自带的参数表**逐项核对类型与宽度：
    ///   - 参数表来自 `UStruct::ChildProperties`（UE5 的 FProperty 链），现场读取
    ///   - 填 `Target`/`Object` 必须落在 ObjectProperty 且宽度 8
    ///   - 填 `bool` 必须落在 BoolProperty 且宽度 1
    ///   - 填 `u32`/`f32` 必须落在 IntProperty/FloatProperty 且宽度 4
    /// 只要有一条对不上就整体拒绝 —— 不做"尽力而为"的调用。
    fn invoke(
        &mut self,
        target: Target,
        receiver: u64,
        func: u64,
        expected_size: u16,
        fills: &[Fill],
    ) -> Result<String, String> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let func = func as usize;
        if func == 0 {
            return Err("未提供 UFunction 地址".into());
        }

        // 校验 1：地址可读，且它的类名是 Function
        let mut names = engine.names().ok_or("FNamePool 不可用")?;
        let fcls = engine
            .proc
            .read_ptr(func + ha_core::objects::OFF_CLASS)
            .ok_or("UFunction 地址不可读")?;
        let cls_name = engine
            .proc
            .read_u32(fcls + ha_core::objects::OFF_NAME)
            .and_then(|c| names.decode(c))
            .ok_or("读函数所属类名失败")?;
        if cls_name != "Function" {
            return Err(format!("地址 0x{:X} 不是 UFunction（类={}）", func, cls_name));
        }

        // 校验 2：函数名白名单（只在进程内确认一次解码，不做全池搜索）
        let fname = engine
            .proc
            .read_u32(func + ha_core::objects::OFF_NAME)
            .and_then(|c| names.decode(c))
            .ok_or("读函数名失败")?;
        let Some(rule) = WHITELIST.iter().find(|r| r.name == fname) else {
            let allowed: Vec<&str> = WHITELIST.iter().map(|r| r.name).collect();
            return Err(format!("函数 {} 不在白名单内 {:?}", fname, allowed));
        };
        // 白名单里区分"纯读"和"会改状态"：后者额外要求 allow_writes
        if !rule.pure && !self.policy.allow_writes {
            return Err(format!(
                "{} 会改变游戏状态，需要 allow_writes（switch writes on）",
                fname
            ));
        }
        // 校验 3：参数尺寸必须与外部声明、元信息三方一致
        let info = FunctionInfo::read(&*engine.proc, func)
            .ok_or_else(|| "读取 UFunction 元信息失败".to_string())?;
        if info.parms_size != expected_size {
            return Err(format!(
                "ParmsSize 不一致：元信息 {} / 指令 {}，拒绝调用",
                info.parms_size, expected_size
            ));
        }
        let size = info.parms_size as usize;
        if size == 0 || size > 256 {
            return Err(format!("ParmsSize 异常（{}），拒绝调用", size));
        }
        if info.native == 0 {
            return Err("该函数没有原生实现（蓝图脚本函数），拒绝调用".into());
        }

        // 校验 4：现场身份（下标 → 对象 → 类 → 状态位）
        let id = guard::verify(
            &*engine.proc,
            &engine.objects,
            target.index,
            target.class_ptr,
            target.unique_id,
            ha_core::animal::offsets().unique_id,
        )?;

        // 校验 5：接收者。默认用目标对象本身；外部另给时必须可读、且类符合白名单要求
        let self_obj = if receiver == 0 || receiver == id.object as u64 {
            id.object
        } else {
            let r = receiver as usize;
            let rcls = engine
                .proc
                .read_ptr(r + ha_core::objects::OFF_CLASS)
                .ok_or("接收者地址不可读")?;
            if rcls == 0 {
                return Err("接收者类指针为空".into());
            }
            if !rule.receiver_class.is_empty()
                && !class_chain_has(engine, &mut names, rcls, rule.receiver_class)
            {
                return Err(format!(
                    "接收者 0x{:X} 的类不是 {} 的派生，拒绝调用 {}",
                    r, rule.receiver_class, fname
                ));
            }
            r
        };

        // 校验 6：参数填充逐项对照函数自带参数表
        //
        // 帧大小必须按 `UStruct::PropertiesSize`(+0x58) 分配，而不是 ParmsSize：
        // 蓝图函数的 ParmsSize 只含"参数"，它的局部变量在参数之后，
        // 脚本 VM 会按 PropertiesSize 把调用方缓冲区整块 memcpy 出来/写回去。
        // 实测 `BP_UserMarkerSystem_C::AddTrackingMarker` 就是 ParmsSize=16 / PropertiesSize=49 ——
        // 只给 16 字节等于让 VM 越界读写我方的堆块。
        let props_size = engine
            .proc
            .read_i32(func + 0x58)
            .filter(|v| *v > 0)
            .map(|v| v as usize)
            .unwrap_or(size);
        if props_size > 4096 || props_size < size {
            return Err(format!(
                "函数帧大小异常（ParmsSize={} PropertiesSize={}），拒绝调用",
                size, props_size
            ));
        }
        let mut parms = vec![0u8; props_size];
        if !fills.is_empty() {
            let chain = props::read_fields(&*engine.proc, func, &mut names)
                .ok_or_else(|| format!("读不到 {} 的参数表，拒绝填参", fname))?;
            for fill in fills {
                let Some(field) = chain.fields.iter().find(|f| f.offset as u32 == fill.offset)
                else {
                    return Err(format!(
                        "参数表里没有偏移 +0x{:X} 的字段（{} 的参数是 {:?}）",
                        fill.offset,
                        fname,
                        chain
                            .fields
                            .iter()
                            .map(|f| (f.offset, f.name.as_str()))
                            .collect::<Vec<_>>()
                    ));
                };
                let want = match fill.value {
                    FillValue::Target | FillValue::Object(_) => "ObjectProperty",
                    FillValue::Bool(_) => "BoolProperty",
                    FillValue::U32(_) => "IntProperty",
                    FillValue::F32(_) => "FloatProperty",
                    FillValue::Vec3(..) => "StructProperty(FVector)",
                };
                let ok_type = match fill.value {
                    FillValue::Target | FillValue::Object(_) => field.is_pointer(),
                    FillValue::Bool(_) => field.type_name == "BoolProperty",
                    FillValue::U32(_) => field.type_name == "IntProperty",
                    FillValue::F32(_) => field.type_name == "FloatProperty",
                    // FVector 必须放得下 3 个 double。用 `>= 24` 而不是 `== 24`：
                    // 有的版本 `ElementSize` 对结构体是 0（沿用父类/未填），
                    // 用等号会把唯一能工作的调法也挡掉；真正防越界的是下面的 `at + 24`。
                    FillValue::Vec3(..) => {
                        field.type_name == "StructProperty"
                            && (field.elem_size == 0 || field.elem_size >= 24)
                            && field
                                .sub_type
                                .as_deref()
                                .map(|s| s == "Vector")
                                .unwrap_or(true)
                    }
                };
                if !ok_type {
                    return Err(format!(
                        "参数 +0x{:X} {} 声明为 {}，不能填 {}",
                        fill.offset, field.name, field.type_name, want
                    ));
                }
                let at = fill.offset as usize;
                match fill.value {
                    FillValue::Target => {
                        if at + 8 > size {
                            return Err("目标参数越界".into());
                        }
                        parms[at..at + 8].copy_from_slice(&(id.object as u64).to_le_bytes());
                    }
                    FillValue::Object(a) => {
                        let a = a as usize;
                        if at + 8 > size {
                            return Err("对象参数越界".into());
                        }
                        if a != 0 {
                            // 必须是"看起来像 UObject"的指针，否则拒绝（防野指针进 ProcessEvent）
                            let ac = engine
                                .proc
                                .read_ptr(a + ha_core::objects::OFF_CLASS)
                                .ok_or_else(|| format!("参数对象 0x{:X} 不可读", a))?;
                            if ac == 0
                                || engine.proc.read_u32(ac + ha_core::objects::OFF_NAME).is_none()
                            {
                                return Err(format!("参数对象 0x{:X} 不像 UObject", a));
                            }
                        }
                        parms[at..at + 8].copy_from_slice(&(a as u64).to_le_bytes());
                    }
                    FillValue::Bool(b) => {
                        if at + 1 > size {
                            return Err("bool 参数越界".into());
                        }
                        parms[at] = b as u8;
                    }
                    FillValue::U32(v) => {
                        if at + 4 > size {
                            return Err("u32 参数越界".into());
                        }
                        parms[at..at + 4].copy_from_slice(&v.to_le_bytes());
                    }
                    FillValue::F32(v) => {
                        if at + 4 > size {
                            return Err("f32 参数越界".into());
                        }
                        parms[at..at + 4].copy_from_slice(&v.to_bits().to_le_bytes());
                    }
                    FillValue::Vec3(x, y, z) => {
                        if at + 24 > size {
                            return Err("FVector 参数越界".into());
                        }
                        for (i, v) in [x, y, z].into_iter().enumerate() {
                            parms[at + i * 8..at + i * 8 + 8]
                                .copy_from_slice(&v.to_bits().to_le_bytes());
                        }
                    }
                }
            }
        }

        // 交给 dispatch 的是 Arc：超时后游戏线程可能还在往这块内存写返回值，
        // 缓冲区必须比调用活得久，否则就是野指针（见 `dispatch::Job::keepalive`）
        let parms = std::sync::Arc::new(parms);
        // 纯读取的语义调用给 1.2 秒就够：函数本身是微秒级，等满 3 秒只说明
        // 游戏线程正忙（加载/换图）。排队越久，目标对象失效的窗口越大，
        // 所以宁可早点放弃、下次再来。
        let timeout = if rule.pure { 1200 } else { 3000 };
        crate::dispatch::call_on_game_thread(
            self_obj as u64,
            func as u64,
            parms.clone(),
            Some(crate::dispatch::Verify {
                object: id.object as u64,
                class: id.class as u64,
                uid: target.unique_id,
                uid_off: ha_core::animal::offsets().unique_id,
            }),
            timeout,
        )?;

        // 只把 ParmsSize 范围（参数区）回给外部，局部变量不参与语义
        let hex: String = parms.iter().take(size).map(|b| format!("{:02X}", b)).collect();
        Ok(format!(
            "{} parms={} frame={} ret={}",
            fname, size, props_size, hex
        ))
    }

    /// 写对象里"真实声明过的字段"。
    ///
    /// 这是整个工具里唯一一条**直接写游戏内存**的路径，所以约束到最窄：
    ///   1. 全局开关 + allow_writes 双开（Policy 层已拦）
    ///   2. 身份现场校验（下标 → 对象 → 类 → 状态位）
    ///   3. 字段名必须能在对象类（含祖先）的字段链里找到 —— 不接受任意偏移
    ///   4. 写入类型必须与声明类型一致（Int/Bool/Float）
    ///   5. 写完立刻回读比对，不一致就报错
    /// 从 `UserMarkerSystem.m_trackedAnimals` 里摘掉指定 ID。
    ///
    /// 游戏在 `RemoveUserMarker` 之后**不会**把 ID 从这张表里删掉，于是同一只动物
    /// 再想建标记时被判定为"已在追踪"，`AddTrackingMarker` 直接返回空 ——
    /// 表现为"撤销过的动物再也标不上"。这里只摘我们自己的 ID，别人的一个不动。
    ///
    /// 安全边界：只在原缓冲区里做**原地压缩**（元素数只会变少），
    /// 不重新分配、不改容量，因此不会破坏 TArray 的其余状态。
    fn trim_tracked(&mut self, ids: &[i32]) -> Result<String, String> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let mut names = engine.names().ok_or("FNamePool 不可用")?;
        let buckets = ClassBuckets::build(&*engine.proc, &mut names, &engine.objects);

        let base = buckets
            .find_class("UserMarkerSystem")
            .into_iter()
            .next()
            .ok_or("找不到 UserMarkerSystem 类")?;
        let mut cands: Vec<usize> = buckets
            .derived_classes(&*engine.proc, base)
            .into_iter()
            .collect();
        cands.sort_unstable();
        let mut inst = 0usize;
        'outer: for c in cands {
            let Some(list) = buckets.by_class.get(&c) else { continue };
            for &(_, obj) in list {
                let nm = engine
                    .proc
                    .read_u32(obj + ha_core::objects::OFF_NAME)
                    .and_then(|comp| names.decode(comp))
                    .unwrap_or_default();
                if !nm.starts_with("Default__") {
                    inst = obj;
                    break 'outer;
                }
            }
        }
        if inst == 0 {
            return Err("找不到 UserMarkerSystem 活实例".into());
        }

        // 沿继承链找 m_trackedAnimals
        let cls = engine
            .proc
            .read_ptr(inst + ha_core::objects::OFF_CLASS)
            .ok_or("读实例类失败")?;
        let mut cur = cls;
        let mut off: Option<i32> = None;
        let mut depth = 0;
        while cur != 0 && depth < 12 {
            depth += 1;
            if let Some(chain) = props::read_fields(&*engine.proc, cur, &mut names) {
                if let Some(f) = chain.fields.iter().find(|f| f.name == "m_trackedAnimals") {
                    off = Some(f.offset);
                    break;
                }
            }
            cur = engine
                .proc
                .read_ptr(cur + ha_core::objects::OFF_SUPER)
                .unwrap_or(0);
        }
        let off = off.ok_or("类里没有 m_trackedAnimals 字段")?;
        if off < 0 {
            return Err("m_trackedAnimals 偏移非法".into());
        }
        let base_addr = inst + off as usize;
        let data = engine.proc.read_ptr(base_addr).unwrap_or(0);
        let num = engine.proc.read_i32(base_addr + 8).unwrap_or(0);
        if data == 0 || num <= 0 {
            return Ok("m_trackedAnimals 为空，无需清理".into());
        }
        if num > 8192 {
            return Err(format!("m_trackedAnimals 数量异常（{num}），拒绝操作"));
        }

        // 读全量 → 过滤 → 原地写回
        let mut kept: Vec<i32> = Vec::with_capacity(num as usize);
        let mut dropped = 0usize;
        for i in 0..num as usize {
            let Some(v) = engine.proc.read_i32(data + i * 4) else {
                return Err("读 m_trackedAnimals 元素失败".into());
            };
            if ids.contains(&v) {
                dropped += 1;
            } else {
                kept.push(v);
            }
        }
        if dropped == 0 {
            return Ok("没有需要清理的追踪 ID".into());
        }
        let mut buf = Vec::with_capacity(kept.len() * 4);
        for v in &kept {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        if !buf.is_empty() && !engine.proc.write_bytes(data, &buf) {
            return Err("写回 m_trackedAnimals 失败".into());
        }
        if !engine.proc.write_bytes(base_addr + 8, &(kept.len() as i32).to_le_bytes()) {
            return Err("写回数量失败".into());
        }
        Ok(format!(
            "从已追踪列表摘掉 {dropped} 个 ID（{} → {} 项）",
            num,
            kept.len()
        ))
    }

    /// 把整张 m_trackedAnimals 清空（只写 num=0，不动缓冲区）
    fn trim_tracked_all(&mut self) -> Result<String, String> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let mut names = engine.names().ok_or("FNamePool 不可用")?;
        let buckets = ClassBuckets::build(&*engine.proc, &mut names, &engine.objects);
        let base = buckets
            .find_class("UserMarkerSystem")
            .into_iter()
            .next()
            .ok_or("找不到 UserMarkerSystem 类")?;
        let mut cands: Vec<usize> = buckets
            .derived_classes(&*engine.proc, base)
            .into_iter()
            .collect();
        cands.sort_unstable();
        for c in cands {
            let Some(list) = buckets.by_class.get(&c) else { continue };
            for &(_, obj) in list {
                let nm = engine
                    .proc
                    .read_u32(obj + ha_core::objects::OFF_NAME)
                    .and_then(|comp| names.decode(comp))
                    .unwrap_or_default();
                if nm.starts_with("Default__") {
                    continue;
                }
                let cls = engine
                    .proc
                    .read_ptr(obj + ha_core::objects::OFF_CLASS)
                    .unwrap_or(0);
                let mut cur = cls;
                let mut depth = 0;
                while cur != 0 && depth < 12 {
                    depth += 1;
                    if let Some(chain) = props::read_fields(&*engine.proc, cur, &mut names) {
                        if let Some(f) = chain.fields.iter().find(|f| f.name == "m_trackedAnimals") {
                            if f.offset >= 0 {
                                let at = obj + f.offset as usize;
                                let num = engine.proc.read_i32(at + 8).unwrap_or(0);
                                if !engine.proc.write_bytes(at + 8, &0i32.to_le_bytes()) {
                                    return Err("写回数量失败".into());
                                }
                                return Ok(format!("已清空已追踪表（{num} → 0 项）"));
                            }
                        }
                    }
                    cur = engine
                        .proc
                        .read_ptr(cur + ha_core::objects::OFF_SUPER)
                        .unwrap_or(0);
                }
            }
        }
        Err("找不到 m_trackedAnimals".into())
    }

    fn set_field(
        &mut self,
        target: Target,
        field: &str,
        kind: FieldKind,
        value: i64,
    ) -> Result<String, String> {
        if !self.policy.allow_writes {
            return Err("allow_writes 未开启：写字段属于写操作，需 `hunterassist switch writes on`".into());
        }
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let mut names = engine.names().ok_or("FNamePool 不可用")?;

        // 拒绝直接改写"父子关系"字段。
        //
        // 2026-11-18 01:16 崩溃复盘：外部把 marker 的 `m_attachParent` 直接写成某只动物，
        // 但没有走游戏的 `CommonMarker::AttachToActor`，游戏内部没登记这层关系。
        // 动物被销毁时游戏循自己的登记表清父指针，漏掉了这一个 → 父指针悬空，
        // 游戏下一帧 `IsValid(父指针)` 读已释放页 → 整进程崩。
        // 写这种字段必须用游戏的接口，所以在这里挡住，避免以后再走回头路。
        if field == "m_attachParent" {
            return Err(
                "拒绝直接写 m_attachParent：请改用 CommonMarker::AttachToActor，\
                 否则游戏不会登记父子关系，Actor 销毁后会留下悬空指针并崩溃"
                    .into(),
            );
        }

        let id = guard::verify(
            &*engine.proc,
            &engine.objects,
            target.index,
            target.class_ptr,
            target.unique_id,
            ha_core::animal::offsets().unique_id,
        )?;

        // 沿继承链找字段（字段可能声明在父类上）
        let mut cur = id.class;
        let mut found: Option<props::Field> = None;
        let mut depth = 0;
        while cur != 0 && depth < 12 {
            depth += 1;
            if let Some(chain) = props::read_fields(&*engine.proc, cur, &mut names) {
                if let Some(f) = chain.fields.iter().find(|f| f.name == field) {
                    found = Some(f.clone());
                    break;
                }
            }
            cur = engine
                .proc
                .read_ptr(cur + ha_core::objects::OFF_SUPER)
                .unwrap_or(0);
        }
        let Some(f) = found else {
            return Err(format!("类 0x{:X} 里没有字段 {}", id.class, field));
        };

        let (want_type, width) = match kind {
            FieldKind::Int => ("IntProperty", 4usize),
            FieldKind::Bool => ("BoolProperty", 1usize),
            FieldKind::Float => ("FloatProperty", 4usize),
            FieldKind::Object => ("ObjectProperty", 8usize),
        };
        let type_ok = if kind == FieldKind::Object {
            f.is_pointer()
        } else {
            f.type_name == want_type
        };
        if !type_ok {
            return Err(format!(
                "字段 {} 声明为 {}，不能按 {} 写",
                field, f.type_name, want_type
            ));
        }
        if f.elem_size as usize != width || f.offset < 0 {
            return Err(format!(
                "字段 {} 宽度 {} / 偏移 {} 异常，拒绝写",
                field, f.elem_size, f.offset
            ));
        }
        // obj 类型：指针必须"看起来像 UObject"，防止把野地址写进对象里
        if kind == FieldKind::Object && value != 0 {
            let p = value as usize;
            let pcls = engine
                .proc
                .read_ptr(p + ha_core::objects::OFF_CLASS)
                .ok_or_else(|| format!("要写入的对象 0x{:X} 不可读", p))?;
            if pcls == 0 || engine.proc.read_u32(pcls + ha_core::objects::OFF_NAME).is_none() {
                return Err(format!("要写入的对象 0x{:X} 不像 UObject", p));
            }
        }

        let addr = id.object + f.offset as usize;
        let old = engine.proc.read(addr, width).unwrap_or_default();
        let bytes: Vec<u8> = match kind {
            FieldKind::Int => (value as i32).to_le_bytes().to_vec(),
            FieldKind::Bool => vec![(value != 0) as u8],
            FieldKind::Float => (value as f32).to_le_bytes().to_vec(),
            FieldKind::Object => (value as u64).to_le_bytes().to_vec(),
        };
        if !engine.proc.write_bytes(addr, &bytes) {
            return Err(format!("写 0x{:X} 失败（页面不可写？）", addr));
        }
        let after = engine.proc.read(addr, width).unwrap_or_default();
        if after != bytes {
            return Err(format!(
                "回读不一致：期望 {:02X?}，实际 {:02X?}（已写入但被游戏改回？）",
                bytes, after
            ));
        }
        Ok(format!(
            "SETFIELD {} @0x{:X} (obj+0x{:X}) {:02X?} → {:02X?}",
            field, addr, f.offset, old, bytes
        ))
    }

    /// 武装钩子：只有 allow_writes 打开才允许改写游戏代码
    fn arm_hook(&mut self) -> Result<String, String> {
        if crate::hook::TRAMPOLINE.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            return Ok("钩子已就绪".into());
        }
        if !self.policy.allow_writes {
            return Err("allow_writes 未开启".into());
        }
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let addr = crate::install_pe_hook(engine)?;
        crate::log(&format!("[exec] 钩子武装完成 @0x{:X}", addr));
        Ok(format!("钩子已安装 @0x{:X}", addr))
    }

    /// 解析 MarkersWorldSubsystem 实例与其 ContainsMarker 函数（只做一次）
    fn resolve_contains_marker(&mut self) -> Result<(usize, usize), String> {
        if let (Some(s), Some(f)) = (self.subsystem, self.contains_marker) {
            return Ok((s, f));
        }
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪".to_string())?;
        let mut names = engine.names().ok_or("FNamePool 不可用")?;
        let buckets = ClassBuckets::build(&*engine.proc, &mut names, &engine.objects);

        let cls = buckets
            .find_class("MarkersWorldSubsystem")
            .into_iter()
            .next()
            .ok_or("找不到 MarkersWorldSubsystem 类")?;

        // 取实例（跳过 CDO）。注意：原生类通常只有 CDO，
        // 真正活着的实例挂在蓝图子类上（BP_MarkersWorldSubsystem_C），
        // 所以必须沿继承树找，而不是只看精确类。
        let mut instance = None;
        let mut candidates: Vec<usize> = buckets
            .derived_classes(&*engine.proc, cls)
            .into_iter()
            .collect();
        candidates.sort_unstable();
        for cand in candidates {
            let Some(list) = buckets.by_class.get(&cand) else {
                continue;
            };
            for &(_, obj) in list {
                let name = engine
                    .proc
                    .read_u32(obj + ha_core::objects::OFF_NAME)
                    .and_then(|c| names.decode(c))
                    .unwrap_or_default();
                if !name.starts_with("Default__") {
                    instance = Some(obj);
                    break;
                }
            }
            if instance.is_some() {
                break;
            }
        }
        let subsystem = instance.ok_or("找不到 MarkersWorldSubsystem 实例")?;

        let comp = names
            .find_index(b"ContainsMarker")
            .ok_or("FNamePool 里没有 ContainsMarker 这个名字")?;
        let hits = call::find_named_objects(&*engine.proc, &engine.objects, comp);
        let mut function = None;
        for (_, obj) in hits {
            // 所属类 = OuterPrivate(+0x20)，必须是 MarkersWorldSubsystem
            if engine.proc.read_ptr(obj + 0x20) == Some(cls) {
                function = Some(obj);
                break;
            }
        }
        let function = function.ok_or("找不到 MarkersWorldSubsystem.ContainsMarker")?;
        crate::log(&format!(
            "[exec] ContainsMarker 解析完成: subsystem=0x{:X} function=0x{:X}",
            subsystem, function
        ));
        self.subsystem = Some(subsystem);
        self.contains_marker = Some(function);
        Ok((subsystem, function))
    }

    /// 闸门 3：现场校验 + （阶段 4）ProcessEvent
    fn try_mark(&mut self, target: Target, add: bool) -> Result<String, String> {
        let engine = self
            .engine
            .as_ref()
            .ok_or_else(|| "引擎未就绪（对象表未定位）".to_string())?;

        // 下标可能已失效 / 被复用，必须现场确认还是同一只
        let id = guard::verify(
            &*engine.proc,
            &engine.objects,
            target.index,
            target.class_ptr,
            target.unique_id,
            ha_core::animal::offsets().unique_id,
        )?;

        // 到这里才算"确认过身份"，可以进入真正的游戏调用。
        // 阶段 4/5 接线位置：hook GameEngine::Tick 后在游戏线程执行，
        // 这里先如实返回未接线，绝不从工作线程直接 ProcessEvent。
        Err(format!(
            "身份已校验通过（index={} obj=0x{:X} class=0x{:X} unique_id={}），但{}尚未接线（阶段 4/5）",
            id.index,
            id.object,
            id.class,
            id.unique_id,
            if add { "创建标记" } else { "移除标记" }
        ))
    }
}

/// 沿 SuperStruct 链判断某个类的祖先里是否有指定名字的类。
///
/// 用"名字"而不是"地址"是因为白名单是编译进 DLL 的常量，
/// 拿不到运行时的类地址；而类名在同一个游戏版本内是稳定的。
/// 类或其祖先里是否有叫 want 的类。
///
/// 实现已下沉到 `ha_core::bucket::class_chain_has`（与 ctl 共用一份），
/// 这里只做 `&Engine` → `&Process` 的借用适配。
fn class_chain_has(
    engine: &Engine,
    names: &mut ha_core::FNamePool<std::sync::Arc<ha_core::mem::Process>>,
    class: usize,
    want: &str,
) -> bool {
    ha_core::bucket::class_chain_has(&*engine.proc, names, class, want)
}
