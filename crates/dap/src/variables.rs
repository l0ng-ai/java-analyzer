//! 变量的显示、展开和修改，`evaluate` 请求、条件断点和日志断点的入口（求值本身在 `evaluator.rs`）。

use std::rc::Rc;

use anyhow::{bail, Context};
use base_db::{tr, trs};
use serde_json::{json, Value as Json};
use syntax::{ast, SyntaxKind};

use crate::{
    big_numbers, eval,
    evaluator::{incomplete, is_subtype, Cx, Val, OBJECT},
    hibernate::{self, Lazy},
    jdwp::{self, signature_to_type_name, simple_name, tag, FieldInfo, Value, Vm},
    session::{FrameRef, Session, VarRef},
};

/// 一次最多返回的数组元素（客户端没有分页时）
const MAX_ARRAY_ELEMENTS: i64 = 1000;

const BOXED: &[&str] = &[
    "java.lang.Integer",
    "java.lang.Long",
    "java.lang.Short",
    "java.lang.Byte",
    "java.lang.Character",
    "java.lang.Boolean",
    "java.lang.Float",
    "java.lang.Double",
];

const COLLECTION: &str = "Ljava/util/Collection;";
const MAP: &str = "Ljava/util/Map;";
const MAP_ENTRY: &str = "Ljava/util/Map$Entry;";

/// 包装别的集合的字段：`HashSet.map`、`TreeSet.m`、`Collections.unmodifiableList` 的 `c`、
/// Hibernate 的 `PersistentSet.set` 等。集合自己没有 `size` 字段时从这里读大小
const DELEGATES: &[&str] = &["map", "m", "c", "set", "list", "bag"];

/// 范围视图（`TreeMap.subMap`、`TreeSet.subSet` 等）：包装的是整个集合，大小不一样
const RANGE_VIEWS: &[&str] = &[
    "Ljava/util/TreeMap$NavigableSubMap;",
    "Ljava/util/concurrent/ConcurrentSkipListMap$SubMap;",
];

/// 只相信 JDK 和 Hibernate 声明的 `size` 和包装字段：应用自己的类可以声明同名字段，意思不一样
fn trusted(vm: &Vm, class: u64) -> anyhow::Result<bool> {
    let signature = vm.class_signature(class)?;
    Ok(
        (signature.starts_with("Ljava/") && vm.class_loader(class).is_ok_and(|loader| loader == 0))
            || signature.starts_with("Lorg/hibernate/"),
    )
}

/// 不调用方法能读出的集合大小：`size` 字段，或者被包装的集合（最多 `depth` 层）的大小。
/// 读不出可靠的大小时返回 `None`。
fn field_size(vm: &Vm, id: u64, depth: u32) -> anyhow::Result<Option<i32>> {
    let class = vm.object_type(id)?;
    let signature = vm.class_signature(class)?;
    // Even an inherited JDK field can describe only the backing storage
    // when an application subclass overrides the collection contract.
    if !trusted(vm, class)? {
        return Ok(None);
    }
    for view in RANGE_VIEWS {
        if is_subtype(vm, class, &signature, view)? {
            return Ok(None);
        }
    }
    if let Some((owner, field)) = find_field(vm, class, "size")? {
        if !trusted(vm, owner)? {
            return Ok(None);
        }
        if field.signature == "I" && !field.is_static() {
            if let Some(Value::Int(size)) = vm.object_values(id, &[field.id])?.first() {
                return Ok(Some(*size));
            }
        }
    }
    if depth == 0 {
        return Ok(None);
    }
    for name in DELEGATES {
        let Some((owner, field)) = find_field(vm, class, name)? else {
            continue;
        };
        if field.is_static() || !field.signature.starts_with('L') || !trusted(vm, owner)? {
            continue;
        }
        let inner = vm.object_values(id, &[field.id])?;
        if let Some(inner) = inner.first().and_then(Value::object_id) {
            if let Some(size) = field_size(vm, inner, depth - 1)? {
                return Ok(Some(size));
            }
        }
    }
    Ok(None)
}

/// 值在界面上的样子。
pub(crate) struct Described {
    pub(crate) value: String,
    type_name: String,
    reference: Option<VarRef>,
    indexed: Option<i64>,
    /// 值还没算出来（DAP 的 `presentationHint.lazy`）：客户端要值时用 `reference` 取
    lazy: bool,
}

pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn char_display(unit: u16) -> String {
    match char::from_u32(unit as u32) {
        Some('\n') => "'\\n'".to_owned(),
        Some('\t') => "'\\t'".to_owned(),
        Some('\'') => "'\\''".to_owned(),
        Some(c) if !c.is_control() => format!("'{c}'"),
        _ => format!("'\\u{unit:04x}'"),
    }
}

pub(crate) fn primitive_display(value: &Value) -> Option<(String, &'static str)> {
    Some(match *value {
        Value::Byte(v) => (v.to_string(), "byte"),
        Value::Char(v) => (char_display(v), "char"),
        Value::Short(v) => (v.to_string(), "short"),
        Value::Int(v) => (v.to_string(), "int"),
        Value::Long(v) => (v.to_string(), "long"),
        Value::Float(v) => (format!("{v:?}"), "float"),
        Value::Double(v) => (format!("{v:?}"), "double"),
        Value::Boolean(v) => (v.to_string(), "boolean"),
        Value::Void => ("void".to_owned(), "void"),
        Value::Object { .. } => return None,
    })
}

/// 在类和它的父类里按名字找字段：`(声明它的类, 字段)`。
pub(crate) fn find_field(
    vm: &Vm,
    class: u64,
    name: &str,
) -> anyhow::Result<Option<(u64, FieldInfo)>> {
    for class in vm.class_chain(class)? {
        if let Some(field) = vm.fields(class)?.iter().find(|f| f.name == name) {
            return Ok(Some((class, field.clone())));
        }
    }
    Ok(None)
}

/// 局部变量读不到的原因。
fn no_locals(frame: &FrameRef) -> &'static str {
    if frame.location.method == 0 {
        trs!(
            "无法读取旧方法的局部变量",
            "Unavailable in an obsolete method"
        )
    } else {
        trs!(
            "没有局部变量信息（编译时加上 -g）",
            "No local variable information (compile with -g)"
        )
    }
}

impl Session {
    pub(crate) fn describe(&self, vm: &Vm, value: &Value, declared: Option<&str>) -> Described {
        match self.try_describe(vm, value, declared) {
            Ok(described) => described,
            Err(err) => Described {
                value: format!("<{err:#}>"),
                type_name: declared.map(signature_to_type_name).unwrap_or_default(),
                reference: None,
                indexed: None,
                lazy: false,
            },
        }
    }

    fn try_describe(
        &self,
        vm: &Vm,
        value: &Value,
        declared: Option<&str>,
    ) -> anyhow::Result<Described> {
        if let Some((text, type_name)) = primitive_display(value) {
            return Ok(Described {
                value: text,
                type_name: type_name.to_owned(),
                reference: None,
                indexed: None,
                lazy: false,
            });
        }
        let Value::Object { tag: value_tag, id } = *value else {
            unreachable!("基本类型已经处理过")
        };
        if id == 0 {
            return Ok(Described {
                value: "null".to_owned(),
                type_name: declared.map(signature_to_type_name).unwrap_or_default(),
                reference: None,
                indexed: None,
                lazy: false,
            });
        }
        if value_tag == tag::STRING {
            return Ok(Described {
                value: quote(&vm.string_value(id)?),
                type_name: "java.lang.String".to_owned(),
                reference: None,
                indexed: None,
                lazy: false,
            });
        }
        let class = vm.object_type(id)?;
        let signature = vm.class_signature(class)?;
        if crate::temporal_values::supports(&signature) {
            let type_name = signature_to_type_name(&signature);
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = crate::temporal_values::summary(vm, id, class, &signature) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        let type_name = signature_to_type_name(&signature);
        // Local ISO date/time summaries are passive and always retain raw fields.
        if crate::local_datetime::supports(&signature) {
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = crate::local_datetime::summary(vm, id, class, &signature) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        if value_tag == tag::ARRAY || signature.starts_with('[') {
            let len = vm.array_length(id)?;
            let display = type_name.replacen("[]", &format!("[{len}]"), 1);
            return Ok(Described {
                value: simple_name(&display).to_owned(),
                type_name,
                reference: Some(VarRef::Array { id, signature }),
                indexed: Some(len as i64),
                lazy: false,
            });
        }
        // Read the fields of exact JDK UUIDs and atomic holders without invoking
        // target code. Even if the layout is unknown, keep raw-field expansion.
        if crate::jdk_value_summaries::supported(&signature) {
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = crate::jdk_value_summaries::summary(vm, id, class, &signature) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        if BOXED.contains(&type_name.as_str()) {
            if let Some((_, field)) = find_field(vm, class, "value")? {
                let inner = vm.object_values(id, &[field.id])?;
                if let Some((text, _)) = inner.first().and_then(primitive_display) {
                    return Ok(Described {
                        value: text,
                        type_name,
                        reference: None,
                        indexed: None,
                        lazy: false,
                    });
                }
            }
        }
        // Big-number summaries are exclusively passive; even unsupported values
        // stay expandable and do not fall through to method-based collection views.
        if matches!(
            signature.as_str(),
            "Ljava/math/BigDecimal;" | "Ljava/math/BigInteger;"
        ) {
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = big_numbers::summary(vm, id, class, &signature) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        let not_initialized = match hibernate::classify(vm, id, class, &signature)? {
            // 加载过的代理显示成它代理的实体
            Some(Lazy::Proxy {
                target: Some(target),
                ..
            }) => {
                let target = Value::Object {
                    tag: tag::OBJECT,
                    id: target,
                };
                return self.try_describe(vm, &target, declared);
            }
            Some(Lazy::Proxy {
                id: entity,
                loadable,
                ..
            }) => Some((
                match entity.is_null() {
                    true => trs!("未加载", "not initialized").to_owned(),
                    false => tr!(
                        "未加载，id={}",
                        "not initialized, id={}",
                        self.describe(vm, &entity, None).value
                    ),
                },
                loadable,
            )),
            Some(Lazy::Collection {
                initialized: false,
                loadable,
            }) => Some((trs!("未加载", "not initialized").to_owned(), loadable)),
            _ => None,
        };
        if let Some((mut state, loadable)) = not_initialized {
            if !loadable {
                state.push_str(trs!("，没有会话", ", no session"));
            }
            // 加载要查询数据库：等客户端要值。悬停时、或者没有会话可用来加载时只显示字段
            let lazy = loadable && !self.hovering;
            return Ok(Described {
                value: format!("{}@{id} {state}", simple_name(&type_name)),
                type_name,
                reference: Some(match lazy {
                    true => VarRef::Load(id),
                    false => VarRef::Object(id),
                }),
                indexed: None,
                lazy,
            });
        }
        if crate::text_builder_summary::supported(&signature) {
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = crate::text_builder_summary::summary(vm, id, class) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        if signature == crate::optional_summary::SIGNATURE {
            let mut display = format!("{}@{id}", simple_name(&type_name));
            if let Some(summary) = crate::optional_summary::summary(vm, id, class) {
                display.push(' ');
                display.push_str(&summary);
            }
            return Ok(Described {
                value: display,
                type_name,
                reference: Some(VarRef::Object(id)),
                indexed: None,
                lazy: false,
            });
        }
        let chain = vm.class_chain(class)?;
        let mut display = format!("{}@{id}", simple_name(&type_name));
        let mut reference = VarRef::Object(id);
        let is_enum = chain
            .iter()
            .skip(1)
            .any(|&c| vm.class_signature(c).is_ok_and(|s| s == "Ljava/lang/Enum;"));
        if is_enum {
            if let Some((_, field)) = find_field(vm, class, "name")? {
                if let Some(name) = vm
                    .object_values(id, &[field.id])?
                    .first()
                    .and_then(Value::object_id)
                {
                    display = vm.string_value(name)?;
                }
            }
        } else {
            // 集合按元素展开（和 IntelliJ IDEA 一样），摘要带上大小：`ArrayList@12 size=3`
            // 空集合不能展开（IntelliJ IDEA 用 `!isEmpty()` 判断）
            let collection = is_subtype(vm, class, &signature, COLLECTION)?
                || is_subtype(vm, class, &signature, MAP)?;
            let mut size = None;
            if collection || type_name.starts_with("java.util.") {
                size = field_size(vm, id, 3)?;
                if let Some(size) = size {
                    display = format!("{display} size={size}");
                }
            }
            if collection && !self.hovering {
                if size == Some(0) {
                    return Ok(Described {
                        value: display,
                        type_name,
                        reference: None,
                        indexed: None,
                        lazy: false,
                    });
                }
                reference = VarRef::Collection(id);
            }
        }
        Ok(Described {
            value: display,
            type_name,
            reference: Some(reference),
            indexed: None,
            lazy: false,
        })
    }

    fn variable_json(
        &mut self,
        vm: &Vm,
        name: &str,
        value: &Value,
        declared: Option<&str>,
        evaluate_name: Option<String>,
    ) -> Json {
        let described = self.describe(vm, value, declared);
        let mut json = json!({
            "name": name,
            "value": described.value,
            "type": described.type_name,
            "variablesReference": 0,
        });
        if let Some(reference) = described.reference {
            let handle = self.new_handle();
            self.vars.insert(handle, reference);
            json["variablesReference"] = json!(handle);
        }
        if let Some(indexed) = described.indexed {
            json["indexedVariables"] = json!(indexed);
        }
        if let Some(evaluate_name) = evaluate_name {
            json["evaluateName"] = json!(evaluate_name);
        }
        if described.lazy {
            json["presentationHint"] = json!({ "lazy": true });
        }
        json
    }

    pub(crate) fn frame_arg(&self, args: &Json) -> anyhow::Result<FrameRef> {
        let id = args
            .get("frameId")
            .and_then(Json::as_i64)
            .context(trs!("缺少 frameId", "Missing frameId"))?;
        self.frames.get(&id).copied().context(trs!(
            "栈帧已经失效（程序已经继续运行）",
            "The stack frame is no longer valid (the program has resumed)"
        ))
    }

    /// 线程的栈顶帧。
    pub(crate) fn top_frame(&self, vm: &Vm, thread: u64) -> anyhow::Result<FrameRef> {
        let (frame, location) = vm
            .frames(thread, 0, 1)?
            .into_iter()
            .next()
            .context(trs!("线程没有栈帧", "The thread has no stack frames"))?;
        Ok(FrameRef {
            thread,
            frame,
            location,
            depth: 0,
        })
    }

    pub(crate) fn scopes(&mut self, args: &Json) -> anyhow::Result<Json> {
        let vm = self.vm()?;
        let frame = self.frame_arg(args)?;
        let locals = self.new_handle();
        self.vars.insert(locals, VarRef::Locals(frame));
        let mut scopes = vec![json!({
            "name": "Locals",
            "presentationHint": "locals",
            "variablesReference": locals,
            "expensive": false,
        })];
        let class = frame.location.class;
        if vm
            .fields(class)
            .is_ok_and(|fields| fields.iter().any(FieldInfo::is_static))
        {
            let statics = self.new_handle();
            self.vars.insert(statics, VarRef::Statics(class));
            scopes.push(json!({
                "name": "Static",
                "variablesReference": statics,
                "expensive": false,
            }));
        }
        Ok(json!({ "scopes": scopes }))
    }

    /// 栈帧里当前可见的局部变量 `(名字, 签名, 槽位)`；没有局部变量表时返回 `None`。
    pub(crate) fn visible_locals(
        &self,
        vm: &Vm,
        frame: &FrameRef,
    ) -> anyhow::Result<Option<Vec<jdwp::Variable>>> {
        let location = frame.location;
        let table = match vm.variable_table(location.class, location.method) {
            Ok(table) => table,
            Err(err) if jdwp::is_error(&err, jdwp::error_code::ABSENT_INFORMATION) => {
                return Ok(None)
            }
            Err(err) => return Err(err),
        };
        let mut vars: Vec<jdwp::Variable> = table
            .iter()
            .filter(|v| v.visible_at(location.index) && v.name != "this")
            .cloned()
            .collect();
        vars.sort_by_key(|v| (v.code_index, v.slot));
        Ok(Some(vars))
    }

    pub(crate) fn variables(&mut self, args: &Json) -> anyhow::Result<Json> {
        let vm = self.vm()?;
        let reference = args
            .get("variablesReference")
            .and_then(Json::as_i64)
            .context(trs!(
                "缺少 variablesReference",
                "Missing variablesReference"
            ))?;
        let mut target = self.vars.get(&reference).cloned().context(trs!(
            "变量已经失效（程序已经继续运行）",
            "The variable is no longer valid (the program has resumed)"
        ))?;
        let mut result = Vec::new();
        if let VarRef::Collection(id) = target {
            // 取不到元素（比如 Hibernate 的延迟加载集合抛出异常）时显示原因和字段
            target = match self.collection_elements(&vm, id) {
                Ok(elements) => {
                    self.vars.insert(reference, elements.clone());
                    elements
                }
                Err(err) => {
                    result.push(json!({
                        "name": trs!("<元素>", "<elements>"),
                        "value": format!("<{err:#}>"),
                        "variablesReference": 0,
                    }));
                    VarRef::Object(id)
                }
            };
        }
        match target {
            VarRef::Locals(frame) => {
                let this = vm.this_object(frame.thread, frame.frame)?;
                if !this.is_null() {
                    result.push(self.variable_json(&vm, "this", &this, None, Some("this".into())));
                }
                match self.visible_locals(&vm, &frame)? {
                    Some(vars) => {
                        let slots: Vec<(i32, u8)> = vars
                            .iter()
                            .map(|v| (v.slot, v.signature.as_bytes()[0]))
                            .collect();
                        let values = if slots.is_empty() {
                            Vec::new()
                        } else {
                            vm.frame_values(frame.thread, frame.frame, &slots)?
                        };
                        for (var, value) in vars.iter().zip(values) {
                            result.push(self.variable_json(
                                &vm,
                                &var.name,
                                &value,
                                Some(&var.signature),
                                Some(var.name.clone()),
                            ));
                        }
                    }
                    None => result.push(json!({
                        "name": trs!("<局部变量>", "<local variables>"),
                        "value": no_locals(&frame),
                        "variablesReference": 0,
                    })),
                }
            }
            VarRef::Statics(class) => {
                let fields: Vec<FieldInfo> = vm
                    .fields(class)?
                    .iter()
                    .filter(|f| f.is_static())
                    .cloned()
                    .collect();
                let ids: Vec<u64> = fields.iter().map(|f| f.id).collect();
                let values = if ids.is_empty() {
                    Vec::new()
                } else {
                    vm.static_values(class, &ids)?
                };
                for (field, value) in fields.iter().zip(values) {
                    result.push(self.variable_json(
                        &vm,
                        &field.name,
                        &value,
                        Some(&field.signature),
                        None,
                    ));
                }
            }
            VarRef::Load(id) => {
                // lazy 变量的值：加载后的对象本身
                self.load_lazy(&vm, id)?;
                let object = Value::Object {
                    tag: tag::OBJECT,
                    id,
                };
                result.push(self.variable_json(&vm, "value", &object, None, None));
            }
            VarRef::Object(id) | VarRef::Collection(id) | VarRef::RawEntry(id) => {
                let class = vm.object_type(id)?;
                for class in vm.class_chain(class)? {
                    let fields: Vec<FieldInfo> = vm
                        .fields(class)?
                        .iter()
                        .filter(|f| !f.is_static())
                        .cloned()
                        .collect();
                    if fields.is_empty() {
                        continue;
                    }
                    let ids: Vec<u64> = fields.iter().map(|f| f.id).collect();
                    let values = vm.object_values(id, &ids)?;
                    for (field, value) in fields.iter().zip(values) {
                        result.push(self.variable_json(
                            &vm,
                            &field.name,
                            &value,
                            Some(&field.signature),
                            None,
                        ));
                    }
                }
            }
            VarRef::Array { id, signature } => {
                let element = signature.strip_prefix('[').unwrap_or(OBJECT).to_owned();
                for (index, value) in array_slice(&vm, id, args)? {
                    let name = format!("[{index}]");
                    result.push(self.variable_json(&vm, &name, &value, Some(&element), None));
                }
            }
            VarRef::Elements {
                array,
                entries,
                start,
            } => {
                // 客户端不分页时一次显示 MAX_ARRAY_ELEMENTS 个，剩下的放进最后一行，展开再显示
                let paged = args
                    .get("count")
                    .and_then(Json::as_i64)
                    .is_some_and(|count| count > 0);
                let window = match paged {
                    true => args.clone(),
                    false => json!({ "start": start }),
                };
                for (index, value) in array_slice(&vm, array, &window)? {
                    let name = format!("[{index}]");
                    let json = match value.object_id() {
                        Some(entry) if entries => self.entry_json(&vm, &name, entry)?,
                        _ => self.variable_json(&vm, &name, &value, Some(OBJECT), None),
                    };
                    result.push(json);
                }
                let len = vm.array_length(array)? as i64;
                let next = start + MAX_ARRAY_ELEMENTS;
                if !paged && next < len {
                    let handle = self.new_handle();
                    self.vars.insert(
                        handle,
                        VarRef::Elements {
                            array,
                            entries,
                            start: next,
                        },
                    );
                    result.push(json!({
                        "name": format!("[{next}…{}]", len - 1),
                        "value": tr!("还有 {} 个元素", "{} more elements", len - next),
                        "variablesReference": handle,
                    }));
                }
            }
            VarRef::Entry { key, value } => {
                result.push(self.variable_json(&vm, "key", &key, Some(OBJECT), None));
                result.push(self.variable_json(&vm, "value", &value, Some(OBJECT), None));
            }
        }
        Ok(json!({ "variables": result }))
    }

    /// 加载 Hibernate 的集合（`forceInitialization()`）或代理（`LazyInitializer.initialize()`）。
    fn load_lazy(&mut self, vm: &Rc<Vm>, id: u64) -> anyhow::Result<()> {
        let class = vm.object_type(id)?;
        let signature = vm.class_signature(class)?;
        let (object, method) = match hibernate::classify(vm, id, class, &signature)? {
            Some(Lazy::Collection {
                initialized: false, ..
            }) => (id, "forceInitialization"),
            Some(Lazy::Proxy {
                initializer,
                target: None,
                ..
            }) => (initializer, "initialize"),
            _ => return Ok(()),
        };
        let frame = self.last_frame(vm).context(trs!(
            "程序没有停下，不能调用方法",
            "The program is not stopped; cannot call methods"
        ))?;
        let mut cx = Cx::new(vm.clone(), frame, true);
        self.call_no_arg(&mut cx, object, method, "()V")?;
        Ok(())
    }

    /// 集合的元素：`toArray()`，`Map` 是 `entrySet().toArray()`。在最近停下的线程上调用。
    fn collection_elements(&mut self, vm: &Rc<Vm>, id: u64) -> anyhow::Result<VarRef> {
        let frame = self.last_frame(vm).context(trs!(
            "程序没有停下，不能调用方法",
            "The program is not stopped; cannot call methods"
        ))?;
        let mut cx = Cx::new(vm.clone(), frame, true);
        let class = vm.object_type(id)?;
        let entries = is_subtype(vm, class, &vm.class_signature(class)?, MAP)?;
        let source = if entries {
            self.call_no_arg(&mut cx, id, "entrySet", "()Ljava/util/Set;")?
                .object_id()
                .context(trs!("entrySet() 返回了 null", "entrySet() returned null"))?
        } else {
            id
        };
        let array = self
            .call_no_arg(&mut cx, source, "toArray", "()[Ljava/lang/Object;")?
            .object_id()
            .context(trs!("toArray() 返回了 null", "toArray() returned null"))?;
        Ok(VarRef::Elements {
            array,
            entries,
            start: 0,
        })
    }

    /// `Map` 的条目，像调试器写 `Map.Entry` 那样显示：`HashMap$Node@12 "k":42`。
    fn entry_json(&mut self, vm: &Rc<Vm>, name: &str, entry: u64) -> anyhow::Result<Json> {
        let class = vm.object_type(entry)?;
        let signature = vm.class_signature(class)?;
        let type_name = signature_to_type_name(&signature);
        let handle = self.new_handle();
        let (shown, reference) = match self.entry_parts(vm, entry, class, &signature) {
            Ok((key, value)) => (
                format!(
                    "{}@{entry} {}:{}",
                    simple_name(&type_name),
                    self.describe(vm, &key, None).value,
                    self.describe(vm, &value, None).value
                ),
                VarRef::Entry { key, value },
            ),
            Err(err) => (
                format!(
                    "{}@{entry} {} <{err:#}>",
                    simple_name(&type_name),
                    trs!(
                        "无法读取条目，显示原始字段",
                        "Entry unavailable; showing raw fields"
                    )
                ),
                VarRef::RawEntry(entry),
            ),
        };
        self.vars.insert(handle, reference);
        Ok(json!({
            "name": name,
            "value": shown,
            "type": type_name,
            "variablesReference": handle,
        }))
    }

    /// Only exact bootstrap JDK entries whose getters are direct field
    /// reads may bypass invocation. Application fields named key/value
    /// (including inherited SimpleEntry storage) need not match getters.
    fn entry_parts(
        &mut self,
        vm: &Rc<Vm>,
        entry: u64,
        class: u64,
        signature: &str,
    ) -> anyhow::Result<(Value, Value)> {
        let layout = match signature {
            "Ljava/util/HashMap$Node;"
            | "Ljava/util/HashMap$TreeNode;"
            | "Ljava/util/LinkedHashMap$Entry;" => Some(("Ljava/util/HashMap$Node;", "value")),
            "Ljava/util/TreeMap$Entry;"
            | "Ljava/util/Hashtable$Entry;"
            | "Ljava/util/AbstractMap$SimpleEntry;"
            | "Ljava/util/AbstractMap$SimpleImmutableEntry;"
            | "Ljava/util/KeyValueHolder;" => Some((signature, "value")),
            "Ljava/util/concurrent/ConcurrentHashMap$MapEntry;" => Some((signature, "val")),
            _ => None,
        };
        if let Some((owner, value_name)) =
            layout.filter(|_| vm.class_loader(class).is_ok_and(|id| id == 0))
        {
            let declaring = if owner == signature {
                Some(class)
            } else {
                vm.class_chain(class)?
                    .into_iter()
                    .find(|&candidate| vm.class_signature(candidate).is_ok_and(|sig| sig == owner))
            };
            if let Some(declaring) = declaring {
                let fields = vm.fields(declaring)?;
                let direct = |name| {
                    fields.iter().find(|field| {
                        field.name == name && field.signature == OBJECT && !field.is_static()
                    })
                };
                if let (Some(key), Some(value)) = (direct("key"), direct(value_name)) {
                    if let [key, value] = vm.object_values(entry, &[key.id, value.id])?[..] {
                        return Ok((key, value));
                    }
                }
            }
        }
        anyhow::ensure!(
            is_subtype(vm, class, signature, MAP_ENTRY)?,
            trs!("元素不是 Map.Entry", "Element is not a Map.Entry")
        );
        let frame = self.last_frame(vm).context(trs!(
            "程序没有停下，不能调用方法",
            "The program is not stopped; cannot call methods"
        ))?;
        let mut cx = Cx::new(vm.clone(), frame, true);
        let key = self.call_no_arg(&mut cx, entry, "getKey", "()Ljava/lang/Object;")?;
        let value = self.call_no_arg(&mut cx, entry, "getValue", "()Ljava/lang/Object;")?;
        Ok((key, value))
    }

    // ---------------------------------------------------------------
    // 修改变量
    // ---------------------------------------------------------------

    pub(crate) fn set_variable(&mut self, args: &Json) -> anyhow::Result<Json> {
        let vm = self.vm()?;
        let reference = args
            .get("variablesReference")
            .and_then(Json::as_i64)
            .context(trs!(
                "缺少 variablesReference",
                "Missing variablesReference"
            ))?;
        let name = args
            .get("name")
            .and_then(Json::as_str)
            .context(trs!("缺少 name", "Missing name"))?;
        let text = args
            .get("value")
            .and_then(Json::as_str)
            .context(trs!("缺少 value", "Missing value"))?;
        let target = self.vars.get(&reference).cloned().context(trs!(
            "变量已经失效（程序已经继续运行）",
            "The variable is no longer valid (the program has resumed)"
        ))?;
        let context_frame = match &target {
            VarRef::Locals(frame) => Some(*frame),
            _ => self.last_frame(&vm),
        };
        let (new_value, signature) = match target {
            VarRef::Locals(frame) => {
                let var = self
                    .visible_locals(&vm, &frame)?
                    .context(no_locals(&frame))?
                    .into_iter()
                    .find(|v| v.name == name)
                    .with_context(|| tr!("不能修改 `{name}`", "Cannot modify `{name}`"))?;
                let value = self.parse_new_value(&vm, context_frame, text, &var.signature)?;
                // 求值时调用过方法的话帧 ID 换过了，用刷新后的
                let frame = match self.vars.get(&reference) {
                    Some(VarRef::Locals(frame)) => *frame,
                    _ => frame,
                };
                vm.set_frame_value(frame.thread, frame.frame, var.slot, &value)?;
                (value, var.signature)
            }
            VarRef::Object(id) | VarRef::Collection(id) | VarRef::Load(id) => {
                let class = vm.object_type(id)?;
                let (declaring, field) = find_field(&vm, class, name)?
                    .with_context(|| tr!("找不到字段 `{name}`", "Cannot find field `{name}`"))?;
                let value = self.parse_new_value(&vm, context_frame, text, &field.signature)?;
                if field.is_static() {
                    vm.set_static_value(declaring, field.id, &value)?;
                } else {
                    vm.set_object_value(id, field.id, &value)?;
                }
                (value, field.signature)
            }
            VarRef::Statics(class) => {
                let field = vm
                    .fields(class)?
                    .iter()
                    .find(|f| f.name == name && f.is_static())
                    .cloned()
                    .with_context(|| {
                        tr!(
                            "找不到静态字段 `{name}`",
                            "Cannot find static field `{name}`"
                        )
                    })?;
                let value = self.parse_new_value(&vm, context_frame, text, &field.signature)?;
                vm.set_static_value(class, field.id, &value)?;
                (value, field.signature)
            }
            VarRef::Array { id, signature } => {
                let index: i32 = name
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse()
                    .with_context(|| {
                        tr!("`{name}` 不是数组下标", "`{name}` is not an array index")
                    })?;
                let element = signature
                    .strip_prefix('[')
                    .unwrap_or("Ljava/lang/Object;")
                    .to_owned();
                let value = self.parse_new_value(&vm, context_frame, text, &element)?;
                vm.set_array_value(id, index, &value)?;
                (value, element)
            }
            VarRef::Elements { .. } | VarRef::Entry { .. } | VarRef::RawEntry(_) => bail!(tr!(
                "不能修改集合元素 `{name}`",
                "Cannot modify the collection element `{name}`"
            )),
        };
        let described = self.describe(&vm, &new_value, Some(&signature));
        let mut result = json!({
            "value": described.value,
            "type": described.type_name,
            "variablesReference": 0,
        });
        if let Some(reference) = described.reference {
            let handle = self.new_handle();
            self.vars.insert(handle, reference);
            result["variablesReference"] = json!(handle);
        }
        Ok(result)
    }

    /// 最近停下的线程的栈顶帧。
    pub(crate) fn last_frame(&self, vm: &Vm) -> Option<FrameRef> {
        self.last_stopped_thread
            .and_then(|thread| self.top_frame(vm, thread).ok())
    }

    /// 把用户输入的文本转成声明类型为 `signature` 的值：基本类型的字面量、带引号的字符串和
    /// `null` 直接转换，别的按表达式在栈帧上求值。
    fn parse_new_value(
        &mut self,
        vm: &Rc<Vm>,
        frame: Option<FrameRef>,
        text: &str,
        signature: &str,
    ) -> anyhow::Result<Value> {
        let text = text.trim();
        if let Some(value) = self.quick_value(vm, text, signature)? {
            return Ok(value);
        }
        let frame = frame.with_context(|| {
            tr!(
                "`{text}` 不是 {} 类型的值",
                "`{text}` is not a value of type {}",
                signature_to_type_name(signature)
            )
        })?;
        let mut cx = Cx::new(vm.clone(), frame, true);
        self.eval_for_assignment(&mut cx, text, signature)
    }

    /// 不用求值就能直接转换的输入。
    fn quick_value(&self, vm: &Vm, text: &str, signature: &str) -> anyhow::Result<Option<Value>> {
        // An explicit Java numeric suffix or octal integer spelling carries
        // type/radix information. Do not parse it as the destination type.
        if let Some(target) = signature
            .as_bytes()
            .first()
            .copied()
            .filter(|tag| b"BSIJFD".contains(tag))
        {
            let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
            let octal_spelling = unsigned.len() > 1
                && unsigned.starts_with('0')
                && unsigned.bytes().all(|b| b.is_ascii_digit() || b == b'_');
            if octal_spelling || unsigned.ends_with(['L', 'l', 'f', 'F', 'd', 'D']) {
                return Ok(typed_numeric_literal(text, target));
            }
        }
        // Keep the existing convenience for directly entered plain values
        // (e.g. typing 1.5 in a float watch without an f suffix).
        let number = text;
        Ok(match signature.as_bytes().first() {
            Some(b'I') => number.parse().ok().map(Value::Int),
            Some(b'J') => number.parse().ok().map(Value::Long),
            Some(b'S') => number.parse().ok().map(Value::Short),
            Some(b'B') => number.parse().ok().map(Value::Byte),
            Some(b'F') => number.parse().ok().map(Value::Float),
            Some(b'D') => number.parse().ok().map(Value::Double),
            Some(b'Z') => text.parse().ok().map(Value::Boolean),
            Some(b'C') => {
                let inner = text
                    .strip_prefix('\'')
                    .and_then(|t| t.strip_suffix('\''))
                    .unwrap_or(text);
                match inner.encode_utf16().collect::<Vec<u16>>().as_slice() {
                    [unit] => Some(Value::Char(*unit)),
                    _ => None,
                }
            }
            _ if text == "null" => Some(Value::Object {
                tag: tag::OBJECT,
                id: 0,
            }),
            _ if signature == "Ljava/lang/String;"
                || signature == "Ljava/lang/Object;"
                || signature == "Ljava/lang/CharSequence;" =>
            {
                match text
                    .strip_prefix('"')
                    .and_then(|t| t.strip_suffix('"'))
                    .filter(|inner| !inner.contains('"'))
                    .and_then(eval::unescape)
                {
                    Some(decoded) => Some(Value::Object {
                        tag: tag::STRING,
                        id: vm.create_string(&decoded)?,
                    }),
                    _ => None,
                }
            }
            _ => None,
        })
    }

    // ---------------------------------------------------------------
    // 求值
    // ---------------------------------------------------------------

    pub(crate) fn evaluate(&mut self, args: &Json) -> anyhow::Result<Json> {
        let vm = self.vm()?;
        let expression = args
            .get("expression")
            .and_then(Json::as_str)
            .context(trs!("缺少 expression", "Missing expression"))?;
        let frame = match args.get("frameId").and_then(Json::as_i64) {
            Some(_) => self.frame_arg(args)?,
            None => self.last_frame(&vm).context(trs!(
                "程序没有停下，不能求值",
                "The program is not stopped; cannot evaluate"
            ))?,
        };
        // 悬停时只读：不调用方法、不新建对象，也不执行代码片段
        let context = args.get("context").and_then(Json::as_str);
        let allow_invoke = context != Some("hover");
        let mut cx = Cx::new(vm.clone(), frame, allow_invoke);
        let val = if allow_invoke {
            self.eval_source(&mut cx, expression, context == Some("repl"))?
        } else {
            self.eval_text(&mut cx, expression)?
        };
        let (value, signature) = match val {
            Val::Str(text) => {
                return Ok(json!({
                    "result": quote(&text),
                    "type": "java.lang.String",
                    "variablesReference": 0,
                }))
            }
            val => self.materialize(&cx, val)?,
        };
        self.hovering = !allow_invoke;
        let mut json = self.variable_json(&vm, expression, &value, signature.as_deref(), None);
        self.hovering = false;
        let mut result = json!({
            "result": json["value"].take(),
            "type": json["type"].take(),
            "variablesReference": json["variablesReference"].take(),
        });
        if let Some(indexed) = json.get("indexedVariables") {
            result["indexedVariables"] = indexed.clone();
        }
        if let Some(hint) = json.get("presentationHint") {
            result["presentationHint"] = hint.clone();
        }
        Ok(result)
    }

    pub(crate) fn eval_condition(&mut self, thread: u64, condition: &str) -> anyhow::Result<bool> {
        let vm = self.vm()?;
        let frame = self.top_frame(&vm, thread)?;
        let mut cx = Cx::new(vm, frame, true);
        let value = self.eval_text(&mut cx, condition)?;
        self.truthy(&cx, &value)
    }

    /// 日志断点消息里的一个 `{表达式}`：`目标 = 值` 写回程序，其余照常求值。
    fn eval_log_expression(&mut self, cx: &mut Cx, expression: &str) -> anyhow::Result<Val> {
        let mut expr = eval::parse(expression).map_err(anyhow::Error::msg)?;
        while let ast::Expr::ParenExpr(paren) = &expr {
            expr = paren.expr().context(incomplete())?;
        }
        match &expr {
            ast::Expr::AssignExpr(assignment)
                if assignment
                    .op_token()
                    .is_some_and(|op| op.kind() == SyntaxKind::EQ) =>
            {
                self.assign_in_program(cx, assignment)
            }
            _ => self.eval_value(cx, &expr),
        }
    }

    /// 日志断点的消息：`{表达式}` 换成求值结果。
    pub(crate) fn interpolate_log_message(&mut self, thread: u64, message: &str) -> String {
        let Ok(vm) = self.vm() else {
            return message.to_owned();
        };
        let mut cx = self
            .top_frame(&vm, thread)
            .ok()
            .map(|frame| Cx::new(vm.clone(), frame, true));
        let mut out = String::new();
        let mut rest = message;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let Some(len) = rest[start..].find('}') else {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let expression = &rest[start + 1..start + len];
            let text = match cx.as_mut() {
                Some(cx) => match self
                    .eval_log_expression(cx, expression)
                    .and_then(|val| match val {
                        Val::Str(text) => Ok(quote(&text)),
                        val => {
                            let (value, signature) = self.materialize(cx, val)?;
                            Ok(self.describe(&vm, &value, signature.as_deref()).value)
                        }
                    }) {
                    Ok(text) => text,
                    Err(err) => format!("<{err:#}>"),
                },
                None => format!("{{{expression}}}"),
            };
            out.push_str(&text);
            rest = &rest[start + len + 1..];
        }
        out.push_str(rest);
        out
    }

    /// 异常对象的 `detailMessage`。
    pub(crate) fn throwable_message(&self, exception: u64) -> Option<String> {
        let vm = self.vm.as_ref()?;
        let class = vm.object_type(exception).ok()?;
        let (_, field) = find_field(vm, class, "detailMessage").ok()??;
        let value = *vm.object_values(exception, &[field.id]).ok()?.first()?;
        vm.string_value(value.object_id()?).ok()
    }
}

/// Interpret only a literal (optionally signed), without reading a frame or
/// running a method. Explicit suffixes must participate in Java widening;
/// an int constant can narrow to a representable byte or short.
fn typed_numeric_literal(text: &str, target: u8) -> Option<Value> {
    fn literal(expr: ast::Expr) -> Option<Value> {
        match expr {
            ast::Expr::Literal(literal) => match eval::literal(&literal.token()?).ok()? {
                eval::Lit::Value(value) => Some(value),
                _ => None,
            },
            ast::Expr::UnaryExpr(unary) => {
                let op = unary.op_token()?.kind();
                if !matches!(op, SyntaxKind::PLUS | SyntaxKind::MINUS) {
                    return None;
                }
                eval::unary(op, literal(unary.operand()?)?).ok()
            }
            _ => None,
        }
    }
    let value = literal(eval::parse(text).ok()?)?;
    if eval::widens_to(eval::primitive_tag(&value)?, target) {
        return eval::convert_primitive(value, target).ok();
    }
    if let Value::Int(value) = value {
        return match target {
            b'B' => i8::try_from(value).ok().map(Value::Byte),
            b'S' => i16::try_from(value).ok().map(Value::Short),
            _ => None,
        };
    }
    None
}

/// 数组里客户端要的那一段 `(下标, 值)`：`start`、`count`，没有分页时最多 `MAX_ARRAY_ELEMENTS` 个。
fn array_slice(vm: &Vm, id: u64, args: &Json) -> anyhow::Result<Vec<(i64, Value)>> {
    let len = vm.array_length(id)? as i64;
    let start = args
        .get("start")
        .and_then(Json::as_i64)
        .unwrap_or(0)
        .clamp(0, len);
    let count = args
        .get("count")
        .and_then(Json::as_i64)
        .filter(|&c| c > 0)
        .unwrap_or(MAX_ARRAY_ELEMENTS)
        .min(len - start);
    if count <= 0 {
        return Ok(Vec::new());
    }
    let values = vm.array_values(id, start as i32, count as i32)?;
    Ok((start..).zip(values).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays() {
        assert_eq!(quote("a\"b\n"), "\"a\\\"b\\n\"");
        assert_eq!(char_display('x' as u16), "'x'");
        assert_eq!(char_display(0), "'\\u0000'");
        assert_eq!(eval::unescape("a\\nb\\\\").as_deref(), Some("a\nb\\"));
        assert_eq!(primitive_display(&Value::Double(1.0)).unwrap().0, "1.0");
    }
}
