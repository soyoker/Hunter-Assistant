//! UStruct / FProperty 字段链解析 —— 用来读「函数参数的真实名字与偏移」。
//!
//! 为什么需要它：调 `CreateMarkerFromAsset` / `AddMarker` 这类写操作时，
//! 参数布局不能靠"猜 ParmsSize 除以 8"。`ParmsSize` 只告诉我们多大，
//! 真正决定能不能安全调用的是：每个参数叫什么、类型是什么、偏移多少、
//! 哪个是返回值（`CPF_ReturnParm`）、哪个是 out 参数。
//!
//! 这些信息全部在 `UStruct::ChildProperties`（`FProperty` 链）里，纯结构读取即可拿到。
//!
//! ## UE5 字段链结构（按 UFunction 已知偏移反推，实机验证）
//!
//! ```text
//! UStruct
//!   +0x40  SuperStruct
//!   +0x48  Children            (UField*，UE5 已废弃，通常为空)
//!   +0x50  ChildProperties     (FProperty* ← 参数链在这里)
//!   +0x58  PropertiesSize (i32) / +0x5C MinAlignment
//!   +0x60  Script (TArray)
//!   +0x70  PropertyLink
//!   ...
//!   +0xB0  UFunction::FunctionFlags   ← 已实测
//!   +0xB4  NumParms  +0xB6 ParmsSize  +0xB8 ReturnValueOffset
//!   +0xD8  Func (原生实现地址)         ← 已实测
//! ```
//!
//! FProperty 头部有两种版本，这里两种都试、谁自洽用谁：
//! ```text
//!   NoVtable : Class@0x00 Owner@0x08 Next@0x10 Name@0x18 Flags@0x20
//!              ArrayDim@0x28 ElemSize@0x2C PropFlags@0x30 Offset@0x3C
//!   WithVtable: Class@0x08 Owner@0x10 Next@0x18 Name@0x20 Flags@0x28
//!              ArrayDim@0x30 ElemSize@0x34 PropFlags@0x38 Offset@0x44
//! ```

use crate::mem::MemoryReader;
use crate::objects::FNamePool;

/// `UStruct::ChildProperties`
pub const OFF_CHILD_PROPERTIES: usize = 0x50;
/// 备用候选：不同版本可能有 ±8 的漂移，解析时依次尝试
pub const CHILD_CANDIDATES: [usize; 5] = [0x50, 0x48, 0x58, 0x60, 0x40];

/// UFunction 元信息补充字段
pub const OFF_RETURN_VALUE_OFFSET: usize = 0xB8;

// 属性标志（UE5 EPropertyFlags）
pub const CPF_PARM: u64 = 0x0000_0000_0000_0080;
pub const CPF_OUT_PARM: u64 = 0x0000_0000_0000_0100;
pub const CPF_RETURN_PARM: u64 = 0x0000_0000_0000_0400;
pub const CPF_REFERENCE_PARM: u64 = 0x0000_0000_0000_0004;
pub const CPF_CONST_PARM: u64 = 0x0000_0000_0000_0002;
// ---- 存档相关的属性标志（判断"这个字段会不会进存档"的硬依据）----
/// 参与通用 SaveGame 序列化（UE 的 UObject::Serialize 会写它）
pub const CPF_SAVE_GAME: u64 = 0x0000_0000_0100_0000;
/// Transient：明确不序列化
pub const CPF_TRANSIENT: u64 = 0x0000_0000_0000_2000;
/// 来自 ini/配置，不进存档
pub const CPF_CONFIG: u64 = 0x0000_0000_0000_4000;
/// 编辑器只读
pub const CPF_EDIT_CONST: u64 = 0x0000_0000_0002_0000;
/// 编辑器可见
pub const CPF_EDIT: u64 = 0x0000_0000_0000_0001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldLayout {
    NoVtable,
    WithVtable,
}

impl FieldLayout {
    fn class_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x00,
            FieldLayout::WithVtable => 0x08,
        }
    }
    fn next_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x10,
            FieldLayout::WithVtable => 0x18,
        }
    }
    fn name_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x18,
            FieldLayout::WithVtable => 0x20,
        }
    }
    fn array_dim_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x28,
            FieldLayout::WithVtable => 0x30,
        }
    }
    fn elem_size_off(self) -> usize {
        self.array_dim_off() + 4
    }
    fn flags_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x30,
            FieldLayout::WithVtable => 0x38,
        }
    }
    fn offset_internal_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x3C,
            FieldLayout::WithVtable => 0x44,
        }
    }
    /// FProperty 尾部之后第一个子类字段（FStructProperty::Struct / FObjectPropertyBase::PropertyClass）
    fn subclass_off(self) -> usize {
        match self {
            FieldLayout::NoVtable => 0x48,
            FieldLayout::WithVtable => 0x50,
        }
    }
}

/// 一个参数/字段的现场解析结果
#[derive(Clone, Debug)]
pub struct Field {
    pub addr: usize,
    pub name: String,
    /// FProperty 具体类型名（ObjectProperty / BoolProperty / StructProperty ...）
    pub type_name: String,
    /// 结构体参数的具体类型（StructProperty / ObjectProperty 时为类名）
    pub sub_type: Option<String>,
    pub offset: i32,
    pub elem_size: i32,
    pub array_dim: i32,
    pub flags: u64,
}

impl Field {
    pub fn is_return(&self) -> bool {
        self.flags & CPF_RETURN_PARM != 0
    }
    pub fn is_out(&self) -> bool {
        self.flags & CPF_OUT_PARM != 0
    }
    /// 传给游戏时是"指针（8 字节）"还是"内联值"
    pub fn is_pointer(&self) -> bool {
        matches!(
            self.type_name.as_str(),
            "ObjectProperty"
                | "ClassProperty"
                | "WeakObjectProperty"
                | "SoftObjectProperty"
                | "LazyObjectProperty"
                | "InterfaceProperty"
                | "DelegateProperty"
                | "MulticastDelegateProperty"
                | "MulticastInlineDelegateProperty"
                | "MulticastSparseDelegateProperty"
        )
    }
    /// 一行紧凑描述：`+0x00 name : ObjectProperty<Actor> size=8`
    pub fn describe(&self) -> String {
        let mut s = format!(
            "+0x{:02X} {:<28} {:<26} size={} dim={}",
            self.offset, self.name, self.type_name, self.elem_size, self.array_dim
        );
        if let Some(t) = &self.sub_type {
            s.push_str(&format!(" <{}>", t));
        }
        if self.is_return() {
            s.push_str(" [RET]");
        }
        if self.is_out() && !self.is_return() {
            s.push_str(" [OUT]");
        }
        if self.flags & CPF_CONST_PARM != 0 {
            s.push_str(" [const]");
        }
        if self.flags & CPF_REFERENCE_PARM != 0 {
            s.push_str(" [bp-visible]");
        }
        // 存档语义：直接标出来，避免每次靠猜
        if self.flags & CPF_SAVE_GAME != 0 {
            s.push_str(" [SaveGame]");
        }
        if self.flags & CPF_TRANSIENT != 0 {
            s.push_str(" [Transient]");
        }
        if self.flags & CPF_CONFIG != 0 {
            s.push_str(" [Config]");
        }
        if self.flags & CPF_EDIT_CONST != 0 {
            s.push_str(" [EditConst]");
        }
        s.push_str(&format!(" flags=0x{:X}", self.flags));
        s
    }
}

/// StructProperty 里指向 UScriptStruct 的指针位置。
///
/// 不能复用 `subclass_off`：那组偏移（0x48/0x50）实测只对 `ObjectProperty` 成立
/// （`props` 能给 ObjectProperty 打出类型名，对 StructProperty 却一直是空的）。
/// FStructProperty 的 `Struct` 成员在 FProperty 尾部，随 UE 版本在 0x70~0x88 之间浮动，
/// 所以这里和 `CHILD_CANDIDATES` 用同样的套路：给一组候选，靠「指针指向的对象
/// 类名必须是 ScriptStruct/Class」这条硬校验来筛，命中即用。
const STRUCT_PTR_CANDIDATES: [usize; 9] = [0x48, 0x50, 0x58, 0x60, 0x68, 0x70, 0x78, 0x80, 0x88];

/// 对一个 StructProperty 字段，继续向下解析它引用的 UScriptStruct 的成员表。
///
/// 为什么需要这一步：顶层反射只给出"这个结构体在类里的偏移"和"它有多大"，
/// 结构体内部有哪些成员、各在第几字节，全在 UScriptStruct 自己的 `Children` 链里。
/// `m_animalFeaturesInitializationData` 正是这种情形 —— 它内部就是
/// `AnimalFeaturesData { Age, fitness, RandomSeed, rarity }`，四项都是 UPROPERTY。
///
/// 返回 `(结构体地址, 结构体名, 成员链)`。
pub fn struct_members<R: MemoryReader>(
    r: &R,
    field: &Field,
    layout: FieldLayout,
    names: &mut FNamePool<ArcProcess>,
) -> Option<(usize, String, FieldChain)> {
    let base = match layout {
        FieldLayout::NoVtable => 0,
        FieldLayout::WithVtable => 8,
    };
    for cand in STRUCT_PTR_CANDIDATES {
        let Some(p) = r.read_ptr(field.addr + cand + base) else {
            continue;
        };
        if p == 0 || p < 0x10000 {
            continue;
        }
        // 必须确认 p 真的是个类型对象，否则只是撞上了一个随机指针
        let Some(cp) = r.read_ptr(p + crate::objects::OFF_CLASS) else {
            continue;
        };
        if cp == 0 {
            continue;
        }
        let Some(cc) = r.read_u32(cp + crate::objects::OFF_NAME) else {
            continue;
        };
        let Some(cn) = names.decode(cc) else {
            continue;
        };
        if !matches!(
            cn.as_str(),
            "Class" | "ScriptStruct" | "BlueprintGeneratedClass" | "Function" | "UserDefinedStruct"
        ) {
            continue;
        }
        let Some(nc) = r.read_u32(p + crate::objects::OFF_NAME) else {
            continue;
        };
        let Some(sname) = names.decode(nc) else {
            continue;
        };
        if !ident_ok(&sname) {
            continue;
        }
        // 解析不出成员说明这不是结构体定义（比如撞到了 Class），继续试下一个候选
        if let Some(chain) = read_fields(r, p, names) {
            if !chain.fields.is_empty() {
                return Some((p, sname, chain));
            }
        }
    }
    None
}

fn ident_ok(s: &str) -> bool {    !s.is_empty()
        && s.len() <= 96
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        && s.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_') == Some(true)
}

/// 解析一个 FField 的类名（FFieldClass::Name 在 +0x00，个别版本在 +0x08）
fn field_class_name<R: MemoryReader>(
    r: &R,
    field: usize,
    layout: FieldLayout,
    names: &mut FNamePool<ArcProcess>,
) -> Option<String> {
    let cls = r.read_ptr(field + layout.class_off())?;
    if cls == 0 {
        return None;
    }
    for cand in [0usize, 8] {
        if let Some(comp) = r.read_u32(cls + cand) {
            if let Some(s) = names.decode(comp) {
                if ident_ok(&s) && (s.ends_with("Property") || s.ends_with("Field")) {
                    return Some(s);
                }
            }
        }
    }
    // 退化：读 cls 指向对象的名字（某些版本 FFieldClass 是 UObject 派生）
    let comp = r.read_u32(cls + crate::objects::OFF_NAME)?;
    let s = names.decode(comp)?;
    ident_ok(&s).then_some(s)
}

/// 子类型（结构体名 / 对象类名）：读 FProperty 尾部指针指向对象的类名
fn field_sub_type<R: MemoryReader>(
    r: &R,
    field: usize,
    layout: FieldLayout,
    names: &mut FNamePool<ArcProcess>,
) -> Option<String> {
    for cand in [layout.subclass_off(), layout.subclass_off() + 8] {
        let Some(p) = r.read_ptr(field + cand) else {
            continue;
        };
        if p == 0 || p < 0x10000 {
            continue;
        }
        let Some(cp) = r.read_ptr(p + crate::objects::OFF_CLASS) else {
            continue;
        };
        if cp == 0 {
            continue;
        }
        if let Some(comp) = r.read_u32(cp + crate::objects::OFF_NAME) {
            if let Some(cn) = names.decode(comp) {
                // StructProperty 指向 UStruct 实例，其类名是 ScriptStruct / Class 等
                if matches!(
                    cn.as_str(),
                    "Class" | "ScriptStruct" | "BlueprintGeneratedClass" | "Function"
                ) {
                    if let Some(nc) = r.read_u32(p + crate::objects::OFF_NAME) {
                        if let Some(n) = names.decode(nc) {
                            if ident_ok(&n) && !n.starts_with("Default__") {
                                return Some(n);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn read_one<T: MemoryReader>(
    r: &T,
    field: usize,
    layout: FieldLayout,
    names: &mut FNamePool<ArcProcess>,
) -> Option<Field> {
    let comp = r.read_u32(field + layout.name_off())?;
    let name = names.decode(comp)?;
    if !ident_ok(&name) {
        return None;
    }
    let type_name = field_class_name(r, field, layout, names).unwrap_or_else(|| "?".into());
    let (offset, elem_size, array_dim, flags);
    let off_v = r.read_i32(field + layout.offset_internal_off())?;
    let elem_v = r.read_i32(field + layout.elem_size_off())?;
    let dim_v = r.read_i32(field + layout.array_dim_off())?;
    offset = off_v;
    elem_size = elem_v;
    array_dim = dim_v;
    flags = r.read_u64(field + layout.flags_off()).unwrap_or(0);
    if offset < 0 || offset > 0x4000 || elem_size < 0 || elem_size > 0x4000 || array_dim < 0 {
        return None;
    }
    let sub_type = if type_name == "StructProperty"
        || type_name.ends_with("ObjectProperty")
        || type_name == "ClassProperty"
    {
        field_sub_type(r, field, layout, names)
    } else {
        None
    };
    Some(Field {
        addr: field,
        name,
        type_name,
        sub_type,
        offset,
        elem_size,
        array_dim,
        flags,
    })
}

type ArcProcess = std::sync::Arc<crate::mem::Process>;

/// 结果：链上解析出的字段 + 实际采用的头布局
#[derive(Clone, Debug)]
pub struct FieldChain {
    pub fields: Vec<Field>,
    pub layout: FieldLayout,
    pub child_off: usize,
    /// 尝试过的所有候选及各自解析出的字段数（诊断用）
    pub trials: Vec<(usize, FieldLayout, usize)>,
}

impl FieldChain {
    /// 能确认类型（`xxxProperty`）的字段数 —— 这才是可信度指标
    pub fn score(&self) -> usize {
        self.fields
            .iter()
            .filter(|f| f.type_name.ends_with("Property"))
            .count()
    }
}

/// 沿 `UStruct::ChildProperties` 解析整条字段链。
///
/// 对每个 (child 偏移, 头布局) 组合都试一遍，取「解析出的字段最多且偏移自洽」的那个。
/// 这样不同 UE 版本的小幅漂移不会让功能整体失效。
pub fn read_fields<T: MemoryReader>(
    r: &T,
    struc: usize,
    names: &mut FNamePool<ArcProcess>,
) -> Option<FieldChain> {
    let mut best: Option<FieldChain> = None;
    for child_off in CHILD_CANDIDATES {
        let Some(head) = r.read_ptr(struc + child_off) else {
            continue;
        };
        if head == 0 {
            continue;
        };
        for layout in [FieldLayout::NoVtable, FieldLayout::WithVtable] {
            let mut fields = Vec::new();
            let mut cur = head;
            let mut seen = std::collections::HashSet::new();
            while cur != 0 && seen.len() < 64 {
                // 字段链的 Next 完全可能指向更低地址（堆分配顺序），不能按大小判断，
                // 只能靠"地址不重复"来防环。
                if !seen.insert(cur) {
                    break;
                }
                let Some(f) = read_one(r, cur, layout, names) else {
                    break;
                };
                let next = r.read_ptr(cur + layout.next_off()).unwrap_or(0);
                fields.push(f);
                cur = next;
            }
            let score = fields
                .iter()
                .filter(|f| f.type_name.ends_with("Property"))
                .count();
            // 只有真正解析出「子类名是 xxxProperty」的链才算命中。
            // 否则 0x40/0x48 这些偏移上的 UField/垃圾指针也会凑出几个"字段"，
            // 把真正为空的类（字段都在祖先上）误判成有字段。
            if score == 0 {
                continue;
            }
            if best.as_ref().map(|b| b.score()).unwrap_or(0) < score {
                best = Some(FieldChain {
                    fields,
                    layout,
                    child_off,
                    trials: Vec::new(),
                });
            }
        }
    }
    let mut chain = best?;
    if chain.fields.is_empty() {
        return None;
    }
    chain.fields.sort_by_key(|f| f.offset);
    chain.trials.push((chain.child_off, chain.layout, chain.fields.len()));
    Some(chain)
}

/// UFunction 的返回值偏移（`ReturnValueOffset` @ +0xB8）
pub fn return_value_offset<T: MemoryReader>(r: &T, func: usize) -> Option<u16> {
    let d = r.read(func + OFF_RETURN_VALUE_OFFSET, 2)?;
    Some(u16::from_le_bytes([d[0], d[1]]))
}

/// 把字段链整理成「参数表」：按偏移排序，标注返回值/入参/out 参数
pub fn describe_params(chain: &FieldChain) -> Vec<String> {
    chain.fields.iter().map(|f| f.describe()).collect()
}

/// 逐跳追踪字段链的原始内存（字段数少于 NumParms 时用来定位断在哪一跳）
pub fn trace_chain<T: MemoryReader>(
    r: &T,
    struc: usize,
    names: &mut FNamePool<ArcProcess>,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(head) = r.read_ptr(struc + OFF_CHILD_PROPERTIES) else {
        return out;
    };
    out.push(format!("head = 0x{:X}", head));
    let mut cur = head;
    let mut hop = 0;
    while cur != 0 && hop < 12 {
        hop += 1;
        let Some(d) = r.read(cur, 0x50) else {
            out.push(format!("  hop{}: 0x{:X} 不可读", hop, cur));
            break;
        };
        let q = |o: usize| u64::from_le_bytes(d[o..o + 8].try_into().unwrap());
        let mut name_at = |off: usize| -> String {
            r.read_u32(cur + off)
                .and_then(|c| names.decode(c))
                .unwrap_or_else(|| "?".into())
        };
        out.push(format!(
            "  hop{} 0x{:X}  vt=0x{:X} cls=0x{:X} owner=0x{:X} next=0x{:X}  name@18={} name@20={}  off@3C={} off@44={} es@2C={} es@34={}",
            hop,
            cur,
            q(0x00),
            q(0x08),
            q(0x10),
            q(0x18),
            name_at(0x18),
            name_at(0x20),
            r.read_i32(cur + 0x3C).unwrap_or(-1),
            r.read_i32(cur + 0x44).unwrap_or(-1),
            r.read_i32(cur + 0x2C).unwrap_or(-1),
            r.read_i32(cur + 0x34).unwrap_or(-1),
        ));
        cur = q(0x18) as usize;
    }
    out
}
