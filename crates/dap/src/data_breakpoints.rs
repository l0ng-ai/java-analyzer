//! DAP data breakpoints for real JVM fields in the variables view.
//! Data IDs are opaque and stop-scoped until installed. Active watchpoints
//! hold their field/object identity across resumes, not a variable's name or slot.

use std::collections::HashMap;

use base_db::{tr, trs};
use serde_json::{json, Value};

use crate::{
    eval,
    jdwp::{event_kind, suspend_policy, FieldInfo, Modifier, Vm},
    session::{Session, VarRef},
};

#[derive(Clone, Copy, Default)]
struct WatchCapabilities {
    read: bool,
    write: bool,
    instance: bool,
}

impl WatchCapabilities {
    fn from_bits(bits: &[bool], vm_name: &str) -> Self {
        let bit = |n| bits.get(n).copied().unwrap_or(false);
        Self {
            write: bit(0),
            read: bit(1),
            // JDWP describes InstanceOnly in terms of active this. HotSpot
            // actually filters watchpoint field targets, including accesses from
            // static methods and other receivers. Be conservative elsewhere.
            instance: bit(11)
                && (vm_name.starts_with("Java HotSpot(TM)")
                    || matches!(
                        vm_name,
                        "OpenJDK 64-Bit Server VM" | "OpenJDK Server VM" | "OpenJDK Client VM"
                    )),
        }
    }

    fn access_types(self, object: Option<u64>) -> Vec<&'static str> {
        if object.is_some() && !self.instance {
            return Vec::new();
        }
        let mut types = Vec::new();
        if self.read {
            types.push("read");
        }
        if self.write {
            types.push("write");
        }
        if self.read && self.write {
            types.push("readWrite");
        }
        types
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldTarget {
    owner: u64,
    owner_name: String,
    field: u64,
    name: String,
    signature: String,
    // None for a static field; otherwise the actual object, not its local's
    // storage nor the object executing the accessing bytecode.
    object: Option<u64>,
}

impl FieldTarget {
    fn from_field(
        vm: &Vm,
        owner: u64,
        field: FieldInfo,
        object: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            owner,
            owner_name: vm.class_name(owner)?,
            field: field.id,
            name: field.name,
            signature: field.signature,
            object,
        })
    }

    fn resolve(&mut self, vm: &Vm) -> anyhow::Result<bool> {
        if vm.class_name(self.owner)? != self.owner_name {
            return Ok(false);
        }
        if let Some(object) = self.object {
            if !vm
                .class_chain(vm.object_type(object)?)?
                .contains(&self.owner)
            {
                return Ok(false);
            }
        }
        let fields = vm.fields(self.owner)?;
        let Some(field) = fields.iter().find(|f| {
            f.name == self.name
                && f.signature == self.signature
                && f.is_static() == self.object.is_none()
        }) else {
            return Ok(false);
        };
        self.field = field.id;
        Ok(true)
    }
}

fn field_target(vm: &Vm, container: &VarRef, name: &str) -> anyhow::Result<Option<FieldTarget>> {
    let (classes, object) = match container {
        VarRef::Statics(class) => (vec![*class], None),
        VarRef::Object(object) => (vm.class_chain(vm.object_type(*object)?)?, Some(*object)),
        // Locals, array slots, lazy values and logical collection elements are
        // not real field children of this container.
        _ => return Ok(None),
    };
    let mut target = None;
    for class in classes {
        let fields = vm.fields(class)?;
        for f in fields
            .iter()
            .filter(|f| f.name == name && f.is_static() == object.is_none())
        {
            // The adapter can display hidden fields with the same child name.
            // DAP supplies only that name, so do not guess which one was chosen.
            if target.is_some() {
                return Ok(None);
            }
            target = Some(FieldTarget::from_field(vm, class, f.clone(), object)?);
        }
    }
    Ok(target)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    fn parse(text: Option<&str>) -> Option<Self> {
        match text.unwrap_or("write") {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "readWrite" => Some(Self::ReadWrite),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::ReadWrite => "readWrite",
        }
    }
    fn event_kinds(self) -> &'static [u8] {
        match self {
            Self::Read => &[event_kind::FIELD_ACCESS],
            Self::Write => &[event_kind::FIELD_MODIFICATION],
            Self::ReadWrite => &[event_kind::FIELD_ACCESS, event_kind::FIELD_MODIFICATION],
        }
    }
}

struct Watchpoint {
    id: i64,
    data_id: String,
    target: Option<FieldTarget>,
    access: Option<Access>,
    condition: Option<String>,
    hit_condition: Option<String>,
    hits: u64,
    requests: Vec<(u8, i32)>,
    message: Option<String>,
}

impl Watchpoint {
    fn json(&self) -> Value {
        let mut json = json!({"id":self.id,"verified":!self.requests.is_empty()});
        if let Some(message) = &self.message {
            json["message"] = json!(message);
        }
        json
    }

    fn clear(&mut self, vm: &Vm) {
        for (kind, request) in self.requests.drain(..) {
            let _ = vm.clear_event(kind, request);
        }
    }

    fn install(&mut self, vm: &Vm, caps: WatchCapabilities) {
        self.message = None;
        let (Some(target), Some(access)) = (&mut self.target, self.access) else {
            self.message = Some(
                trs!(
                    "数据断点标识已失效或访问方式无效",
                    "Expired data breakpoint ID or invalid access type"
                )
                .to_owned(),
            );
            return;
        };
        if !caps.access_types(target.object).contains(&access.name()) {
            self.message = Some(
                trs!(
                    "目标 JVM 不支持这种字段监视",
                    "Target JVM does not support this field watchpoint"
                )
                .to_owned(),
            );
            return;
        }
        if !target.resolve(vm).unwrap_or(false) {
            self.message =
                Some(trs!("字段或对象已失效", "Field or object is no longer available").to_owned());
            return;
        }
        let mut modifiers = vec![Modifier::FieldOnly {
            declaring: target.owner,
            field: target.field,
        }];
        if let Some(object) = target.object {
            modifiers.push(Modifier::InstanceOnly(object));
        }
        for &kind in access.event_kinds() {
            match vm.set_event(kind, suspend_policy::ALL, &modifiers) {
                Ok(request) => self.requests.push((kind, request)),
                Err(err) => {
                    // A failed readWrite request must not silently become read-only.
                    self.clear(vm);
                    self.message = Some(tr!(
                        "无法设置字段监视: {err:#}",
                        "Could not install field watchpoint: {err:#}"
                    ));
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct DataBreakpoints {
    /// Uninstalled IDs are valid only until the next handle invalidation.
    issued: HashMap<String, FieldTarget>,
    entries: Vec<Watchpoint>,
    caps: Option<WatchCapabilities>,
    next_data_id: u64,
}

impl DataBreakpoints {
    fn capabilities(&mut self, vm: &Vm) -> WatchCapabilities {
        *self.caps.get_or_insert_with(|| {
            vm.capabilities().map_or_else(
                |_| WatchCapabilities::default(),
                |bits| WatchCapabilities::from_bits(&bits, &vm.vm_name().unwrap_or_default()),
            )
        })
    }
    pub(crate) fn invalidate_issued(&mut self) {
        self.issued.clear();
    }
    pub(crate) fn reset(&mut self) {
        self.invalidate_issued();
        self.entries.clear();
        self.caps = None;
    }
    fn issue(&mut self, target: FieldTarget) -> String {
        if let Some((id, _)) = self.issued.iter().find(|(_, old)| **old == target) {
            return id.clone();
        }
        if let Some(bp) = self
            .entries
            .iter()
            .find(|bp| !bp.requests.is_empty() && bp.target.as_ref() == Some(&target))
        {
            let id = bp.data_id.clone();
            self.issued.insert(id.clone(), target);
            return id;
        }
        self.next_data_id += 1;
        let id = format!("field:{}", self.next_data_id);
        self.issued.insert(id.clone(), target);
        id
    }
}

fn unavailable(description: &str) -> Value {
    json!({"dataId":null,"description":description,"canPersist":false})
}

impl Session {
    pub(crate) fn data_breakpoint_info(&mut self, args: &Value) -> anyhow::Result<Value> {
        let unsupported = || {
            unavailable(trs!(
                "请选择变量视图中唯一的 JVM 字段",
                "Select an unambiguous JVM field in the variables view"
            ))
        };
        let (Some(reference), Some(name)) = (
            args.get("variablesReference").and_then(Value::as_i64),
            args.get("name").and_then(Value::as_str),
        ) else {
            return Ok(unsupported());
        };
        if !self.is_stopped()
            || args.get("asAddress").and_then(Value::as_bool) == Some(true)
            || args.get("bytes").is_some()
        {
            return Ok(unsupported());
        }
        let Some(container) = self.vars.get(&reference) else {
            return Ok(unsupported());
        };
        let vm = self.vm()?;
        let Some(target) = field_target(&vm, container, name).unwrap_or_default() else {
            return Ok(unsupported());
        };
        let modes = self
            .data_breakpoints
            .capabilities(&vm)
            .access_types(target.object);
        if modes.is_empty() {
            return Ok(unavailable(trs!(
                "目标 JVM 不支持这种字段监视",
                "Target JVM does not support this field watchpoint"
            )));
        }
        let description = format!("{}.{}", target.owner_name, target.name);
        let data_id = self.data_breakpoints.issue(target);
        Ok(
            json!({"dataId":data_id,"description":description,"accessTypes":modes,"canPersist":false}),
        )
    }

    pub(crate) fn set_data_breakpoints(&mut self, args: &Value) -> anyhow::Result<Value> {
        let input = args
            .get("breakpoints")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!(trs!("缺少数据断点列表", "Missing data breakpoint list"))
            })?;
        let vm = self.vm.clone();
        if input.is_empty() {
            if let Some(vm) = &vm {
                for bp in &mut self.data_breakpoints.entries {
                    bp.clear(vm);
                }
            }
            self.data_breakpoints.entries.clear();
            return Ok(json!({"breakpoints": []}));
        }
        let caps = vm
            .as_ref()
            .map(|vm| self.data_breakpoints.capabilities(vm))
            .unwrap_or_default();
        let active: HashMap<_, _> = self
            .data_breakpoints
            .entries
            .iter()
            .filter(|bp| !bp.requests.is_empty())
            .filter_map(|bp| Some((bp.data_id.clone(), bp.target.clone()?)))
            .collect();
        let mut requested = Vec::with_capacity(input.len());
        for entry in input {
            let data_id = entry
                .get("dataId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let target = self
                .data_breakpoints
                .issued
                .get(&data_id)
                .or_else(|| active.get(&data_id))
                .cloned();
            let access = match entry.get("accessType") {
                None => Access::parse(None),
                Some(v) => v.as_str().and_then(|s| Access::parse(Some(s))),
            };
            let text = |key| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            self.next_breakpoint_id += 1;
            requested.push(Watchpoint {
                id: self.next_breakpoint_id,
                data_id,
                target,
                access,
                condition: text("condition"),
                hit_condition: text("hitCondition"),
                hits: 0,
                requests: Vec::new(),
                message: None,
            });
        }
        if let Some(vm) = &vm {
            for bp in &mut self.data_breakpoints.entries {
                bp.clear(vm);
            }
            for bp in &mut requested {
                bp.install(vm, caps);
            }
        } else {
            for bp in &mut requested {
                bp.message = Some(
                    trs!("还没有连接到目标 JVM", "Not connected to the target JVM").to_owned(),
                );
            }
        }
        let breakpoints: Vec<_> = requested.iter().map(Watchpoint::json).collect();
        self.data_breakpoints.entries = requested;
        Ok(json!({"breakpoints":breakpoints}))
    }

    pub(crate) fn reinstall_data_breakpoints(&mut self, classes: &[u64]) {
        let Some(vm) = self.vm.clone() else { return };
        self.data_breakpoints.invalidate_issued();
        if !self.data_breakpoints.entries.iter().any(|bp| {
            !bp.requests.is_empty()
                && bp
                    .target
                    .as_ref()
                    .is_some_and(|t| classes.contains(&t.owner))
        }) {
            return;
        }
        let caps = self.data_breakpoints.capabilities(&vm);
        for bp in &mut self.data_breakpoints.entries {
            if bp.requests.is_empty()
                || !bp
                    .target
                    .as_ref()
                    .is_some_and(|t| classes.contains(&t.owner))
            {
                continue;
            }
            bp.clear(&vm);
            bp.install(&vm, caps);
            self.out.event(
                "breakpoint",
                json!({"reason":"changed","breakpoint":bp.json()}),
            );
        }
    }

    pub(crate) fn on_data_breakpoint(
        &mut self,
        request: i32,
        kind: u8,
        thread: u64,
        owner: u64,
        field: u64,
        object: Option<u64>,
    ) -> Option<i64> {
        let index = self
            .data_breakpoints
            .entries
            .iter()
            .position(|bp| bp.requests.contains(&(kind, request)))?;
        let bp = &self.data_breakpoints.entries[index];
        let target = bp.target.as_ref()?;
        // The JVM instance filter handles ordinary HotSpot field watchpoints.
        // Check the actual event target as well: never stop for another object,
        // even if a VM interprets its instance filter differently.
        if target.owner != owner || target.field != field || target.object != object {
            return None;
        }
        if let Some(condition) = bp.condition.clone() {
            match self.eval_condition(thread, &condition) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(err) => self.out.output(
                    "console",
                    &tr!(
                        "条件断点 `{condition}` 求值失败: {err:#}\n",
                        "Failed to evaluate the breakpoint condition `{condition}`: {err:#}\n"
                    ),
                ),
            }
        }
        let bp = &mut self.data_breakpoints.entries[index];
        bp.hits += 1;
        if let Some(condition) = &bp.hit_condition {
            match eval::hit_condition_met(condition, bp.hits) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(err) => self.out.output("console", &format!("{err}\n")),
            }
        }
        Some(bp.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn data_ids_are_stop_scoped_unless_installed() {
        let mut state = DataBreakpoints::default();
        let target = FieldTarget {
            owner: 1,
            owner_name: "demo.Main".into(),
            field: 2,
            name: "field".into(),
            signature: "I".into(),
            object: Some(3),
        };
        let id = state.issue(target.clone());
        assert_eq!(state.issue(target.clone()), id);
        state.invalidate_issued();
        assert!(!state.issued.contains_key(&id));
        state.entries.push(Watchpoint {
            id: 1,
            data_id: id.clone(),
            target: Some(target.clone()),
            access: Some(Access::Write),
            condition: None,
            hit_condition: None,
            hits: 0,
            requests: vec![(event_kind::FIELD_MODIFICATION, 4)],
            message: None,
        });
        assert_eq!(state.issue(target.clone()), id);
        // Re-querying an installed watchpoint also makes it valid for the
        // remainder of this suspension, even if the client removes it.
        state.entries.clear();
        assert_eq!(state.issued.get(&id), Some(&target));
        state.invalidate_issued();
        assert!(!state.issued.contains_key(&id));
        assert_ne!(state.issue(target), id);
    }
    #[test]
    fn watch_capability_bits_and_modes() {
        let mut caps = vec![false; 32];
        assert!(
            WatchCapabilities::from_bits(&caps, "OpenJDK 64-Bit Server VM")
                .access_types(None)
                .is_empty()
        );
        caps[0] = true;
        assert_eq!(
            WatchCapabilities::from_bits(&caps, "OpenJDK 64-Bit Server VM").access_types(None),
            ["write"]
        );
        caps[1] = true;
        assert_eq!(
            WatchCapabilities::from_bits(&caps, "OpenJDK 64-Bit Server VM").access_types(None),
            ["read", "write", "readWrite"]
        );
        assert!(
            WatchCapabilities::from_bits(&caps, "OpenJDK 64-Bit Server VM")
                .access_types(Some(1))
                .is_empty()
        );
        caps[11] = true;
        assert_eq!(
            WatchCapabilities::from_bits(&caps, "OpenJDK 64-Bit Server VM").access_types(Some(1)),
            ["read", "write", "readWrite"]
        );
        assert!(WatchCapabilities::from_bits(&[], "")
            .access_types(None)
            .is_empty());
        assert!(WatchCapabilities::from_bits(&caps, "Eclipse OpenJ9 VM")
            .access_types(Some(1))
            .is_empty());
        assert_eq!(
            WatchCapabilities::from_bits(&caps, "Eclipse OpenJ9 VM").access_types(None),
            ["read", "write", "readWrite"]
        );
        assert!(Access::parse(Some("invalid")).is_none());
        assert_eq!(
            Access::parse(None).unwrap().event_kinds(),
            [event_kind::FIELD_MODIFICATION]
        );
    }
}
