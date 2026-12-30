//! Method-entry function breakpoints. Use location-only requests at bytecode
//! index zero instead of global MethodEntry events (which slow every call).

use std::collections::BTreeMap;

use base_db::{tr, trs};
use serde_json::{json, Value};

use crate::{
    eval,
    jdwp::{
        event_kind, suspend_policy, type_name_to_signature, Location, Modifier, Vm,
        CLASS_STATUS_PREPARED,
    },
    session::Session,
};

#[derive(Debug, PartialEq, Eq)]
struct Target {
    class: String,
    method: String,
    /// JVM parameter descriptor without the parentheses; `None` means all overloads.
    parameters: Option<String>,
}

fn identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

fn class_name(s: &str) -> bool {
    s.split('.').all(identifier)
}

fn parameter_descriptor(mut text: &str) -> Option<String> {
    text = text.trim();
    let mut dims = 0;
    while let Some(element) = text.strip_suffix("[]") {
        dims += 1;
        text = element.trim_end();
    }
    let element = match text {
        "boolean" => "Z".to_owned(),
        "byte" => "B".to_owned(),
        "char" => "C".to_owned(),
        "short" => "S".to_owned(),
        "int" => "I".to_owned(),
        "long" => "J".to_owned(),
        "float" => "F".to_owned(),
        "double" => "D".to_owned(),
        "void" => return None,
        name if class_name(name) => type_name_to_signature(name),
        _ => return None,
    };
    Some(format!("{}{element}", "[".repeat(dims)))
}

fn parse_target(text: &str) -> Option<Target> {
    let text = text.trim();
    let (name, parameters) = if let Some((name, rest)) = text.split_once('(') {
        let params = rest.strip_suffix(')')?.trim();
        let mut descriptor = String::new();
        if !params.is_empty() {
            for param in params.split(',') {
                descriptor.push_str(&parameter_descriptor(param)?);
            }
        }
        (name.trim_end(), Some(descriptor))
    } else {
        (text, None)
    };
    let (class, method) = name.rsplit_once('.')?;
    if !class_name(class) || !(identifier(method) || matches!(method, "<init>" | "<clinit>")) {
        return None;
    }
    Some(Target {
        class: class.to_owned(),
        method: method.to_owned(),
        parameters,
    })
}

impl Target {
    fn matches(&self, name: &str, signature: &str) -> bool {
        name == self.method
            && self.parameters.as_ref().is_none_or(|params| {
                signature
                    .strip_prefix('(')
                    .and_then(|s| s.split_once(')'))
                    .is_some_and(|(actual, _)| actual == params)
            })
    }
}

#[derive(Debug)]
struct FunctionBreakpoint {
    id: i64,
    target: Option<Target>,
    condition: Option<String>,
    hit_condition: Option<String>,
    hits: u64,
    examined: Vec<u64>,
    // The owning class is used to reinstall only the requests invalidated by hot swap.
    requests: Vec<(u64, i32)>,
}

impl FunctionBreakpoint {
    fn json(&self) -> Value {
        let mut body = json!({"id": self.id, "verified": !self.requests.is_empty()});
        if self.requests.is_empty() {
            let message = if self.target.is_none() {
                trs!(
                    "函数断点需要完整的类名和方法名",
                    "Function breakpoint requires a qualified class and method name"
                )
            } else if self.examined.is_empty() {
                trs!("等待类加载", "Waiting for the class to be prepared")
            } else {
                trs!("没有匹配的可执行方法", "No matching executable method")
            };
            body["message"] = json!(message);
        }
        body
    }

    fn install(&mut self, vm: &Vm, class: u64, name: &str) {
        let Some(target) = &self.target else {
            return;
        };
        if target.class != name || self.examined.contains(&class) {
            return;
        }
        self.examined.push(class);
        let type_tag = match vm.is_interface(class) {
            Ok(true) => 2,
            Ok(false) => 1,
            Err(err) => {
                tracing::debug!("Function breakpoint class failed: {err:#}");
                return;
            }
        };
        let methods = match vm.methods(class) {
            Ok(methods) => methods,
            Err(err) => {
                tracing::debug!("Function breakpoint methods failed: {err:#}");
                return;
            }
        };
        for method in methods.iter() {
            if !target.matches(&method.name, &method.signature)
                || method.is_native()
                || method.is_abstract()
                || method.is_synthetic()
                || method.is_bridge()
            {
                continue;
            }
            let location = Location {
                type_tag,
                class,
                method: method.id,
                index: 0,
            };
            match vm.set_event(
                event_kind::BREAKPOINT,
                suspend_policy::ALL,
                &[Modifier::LocationOnly(location)],
            ) {
                Ok(request) => self.requests.push((class, request)),
                Err(err) => tracing::warn!("Function breakpoint installation failed: {err:#}"),
            }
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct FunctionBreakpoints {
    entries: Vec<FunctionBreakpoint>,
    prepare_requests: BTreeMap<String, i32>,
}

impl FunctionBreakpoints {
    pub(crate) fn reset(&mut self) {
        self.prepare_requests.clear();
        for bp in &mut self.entries {
            bp.examined.clear();
            bp.requests.clear();
            bp.hits = 0;
        }
    }

    fn clear(&mut self, vm: &Vm) {
        for &request in self.prepare_requests.values() {
            let _ = vm.clear_event(event_kind::CLASS_PREPARE, request);
        }
        for bp in &self.entries {
            for &(_, request) in &bp.requests {
                let _ = vm.clear_event(event_kind::BREAKPOINT, request);
            }
        }
        self.reset();
    }
}

impl Session {
    pub(crate) fn set_function_breakpoints(&mut self, args: &Value) -> anyhow::Result<Value> {
        // Validate the complete request before replacing existing breakpoints.
        let entries = args
            .get("breakpoints")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!(trs!("缺少函数断点列表", "Missing function breakpoint list"))
            })?;
        let mut requested = Vec::with_capacity(entries.len());
        for entry in entries {
            let text = |key| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            self.next_breakpoint_id += 1;
            requested.push(FunctionBreakpoint {
                id: self.next_breakpoint_id,
                target: text("name").and_then(|s| parse_target(&s)),
                condition: text("condition"),
                hit_condition: text("hitCondition"),
                hits: 0,
                examined: Vec::new(),
                requests: Vec::new(),
            });
        }
        if let Some(vm) = &self.vm {
            self.function_breakpoints.clear(vm);
        }
        self.function_breakpoints.entries = requested;
        self.install_function_breakpoints(false);
        let breakpoints: Vec<_> = self
            .function_breakpoints
            .entries
            .iter()
            .map(FunctionBreakpoint::json)
            .collect();
        Ok(json!({"breakpoints": breakpoints}))
    }

    pub(crate) fn install_function_breakpoints(&mut self, notify: bool) {
        let Some(vm) = self.vm.clone() else { return };
        // Register one prepare request per class before querying loaded classes,
        // so a class loading concurrently is observed by at least one path.
        let names: std::collections::BTreeSet<_> = self
            .function_breakpoints
            .entries
            .iter()
            .filter_map(|bp| bp.target.as_ref().map(|target| target.class.clone()))
            .collect();
        for name in names {
            if let std::collections::btree_map::Entry::Vacant(entry) = self
                .function_breakpoints
                .prepare_requests
                .entry(name.clone())
            {
                match vm.set_event(
                    event_kind::CLASS_PREPARE,
                    suspend_policy::EVENT_THREAD,
                    &[Modifier::ClassMatch(name.clone())],
                ) {
                    Ok(request) => {
                        entry.insert(request);
                    }
                    Err(err) => tracing::warn!("Function breakpoint class prepare failed: {err:#}"),
                }
            }
            let signature = type_name_to_signature(&name);
            if let Ok(classes) = vm.classes_by_signature(&signature) {
                for (_, class, status) in classes {
                    if status & CLASS_STATUS_PREPARED == 0 {
                        continue;
                    }
                    vm.remember_signature(class, &signature);
                    for bp in &mut self.function_breakpoints.entries {
                        let examined = bp.examined.len();
                        bp.install(&vm, class, &name);
                        if notify && examined != bp.examined.len() {
                            self.out.event(
                                "breakpoint",
                                json!({"reason":"changed", "breakpoint":bp.json()}),
                            );
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn on_function_class_prepare(&mut self, class: u64, name: &str) {
        let Some(vm) = self.vm.clone() else { return };
        for bp in &mut self.function_breakpoints.entries {
            let before = bp.requests.is_empty();
            let examined = bp.examined.len();
            bp.install(&vm, class, name);
            if before && examined != bp.examined.len() {
                self.out.event(
                    "breakpoint",
                    json!({"reason":"changed", "breakpoint":bp.json()}),
                );
            }
        }
    }

    pub(crate) fn reinstall_function_breakpoints(&mut self, classes: &[u64]) {
        let Some(vm) = self.vm.clone() else { return };
        for &class in classes {
            let Ok(name) = vm.class_name(class) else {
                continue;
            };
            for bp in &mut self.function_breakpoints.entries {
                if !bp.examined.contains(&class) {
                    continue;
                }
                bp.examined.retain(|&examined| examined != class);
                bp.requests.retain(|&(owner, request)| {
                    if owner == class {
                        let _ = vm.clear_event(event_kind::BREAKPOINT, request);
                        false
                    } else {
                        true
                    }
                });
                bp.install(&vm, class, &name);
                self.out.event(
                    "breakpoint",
                    json!({"reason":"changed", "breakpoint":bp.json()}),
                );
            }
        }
    }

    pub(crate) fn on_function_breakpoint(&mut self, request: i32, thread: u64) -> Option<i64> {
        let index = self
            .function_breakpoints
            .entries
            .iter()
            .position(|bp| bp.requests.iter().any(|&(_, id)| id == request))?;
        let condition = self.function_breakpoints.entries[index].condition.clone();
        if let Some(condition) = condition {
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
        let bp = &mut self.function_breakpoints.entries[index];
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
    fn parse_method_targets() {
        let target =
            parse_target("demo.Outer$Inner.run(int, java.lang.String[], long[][])").unwrap();
        assert_eq!(target.class, "demo.Outer$Inner");
        assert_eq!(target.method, "run");
        assert!(target.matches("run", "(I[Ljava/lang/String;[[J)V"));
        assert!(!target.matches("run", "(I[Ljava/lang/String;[J)V"));
        assert!(parse_target("demo.Main.run")
            .unwrap()
            .matches("run", "(I)V"));
        assert!(parse_target("Main.<init>()")
            .unwrap()
            .matches("<init>", "()V"));
        assert!(!parse_target("Main.run()").unwrap().matches("run", "(I)V"));
        for bad in [
            "run",
            "demo..Main.run",
            "Main.run(",
            "Main.run(void)",
            "*.run",
            "Main.run(int,)",
            "Main.run()V",
        ] {
            assert!(parse_target(bad).is_none(), "{bad}");
        }
    }
}
