//! 用到 lambda 或方法引用的求值：解释执行做不到（被调试的程序要拿到真正的对象），
//! 所以把整段代码编译成一个类，放进目标 JVM 里执行。只有监视和调试控制台的 `evaluate` 请求走这里。
//!
//! - 代码放进一个静态方法里。用到的局部变量、`this` 和外层实例是它的 final 参数，
//!   片段里没有限定的字段和方法按当前代码的词法作用域补上接收者。
//! - 类型来自调试信息里的泛型签名；编译用目标 JVM 自己的 JDK 和类路径。
//! - JDK 15 起定义成当前类的隐藏嵌套成员，可以访问私有成员。javac 不知道这层关系，
//!   给它的是去掉了 `private` 的副本。更早的 JDK 用类加载器定义，和同一个包里的普通类权限一样。
//! - 隐藏类不能按名字找到，而 JDK 23 之前 lambda 的函数对象正是按名字调用函数体。所以函数对象由
//!   这个类自己的 [`FUNCTIONS`] 生成，只经方法句柄到达函数体。

use std::{
    collections::{BTreeSet, HashMap},
    io::Read as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use base_db::{tr, trs};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    evaluator::{enclosing_classes, incomplete, outer_instances, Cx, Imports, Val},
    fragment::parse_block,
    jdwp::{tag, Invoke, Value, Vm},
    session::Session,
    variables::find_field,
};

/// 编译最多等这么久
const COMPILE_TIMEOUT: Duration = Duration::from_secs(20);
/// 从这个版本起有 `Lookup.defineHiddenClass`
const HIDDEN_CLASSES: u32 = 15;
const ACC_STATIC: i32 = 0x0008;
const LOOKUP: &str = "Ljava/lang/invoke/MethodHandles$Lookup;";
const LOOKUP_OPTION: &str = "Ljava/lang/invoke/MethodHandles$Lookup$ClassOption;";
/// 命令行太长时类路径写进参数文件（Windows 的上限约 32K）
const MAX_CLASS_PATH_ARG: usize = 20_000;

/// class 文件，或者编译错误。
type CompileResult = Result<Rc<Vec<u8>>, String>;

/// 编译求值在一个会话里的状态。
#[derive(Default)]
pub(crate) struct Compiled {
    /// 工程模型里的输出目录和库：目标 JVM 的类路径在本机找不到，或者是嵌套 jar 时用
    pub project_class_path: Vec<PathBuf>,
    toolchain: Option<Rc<Toolchain>>,
    /// (当前类, 源码) → 编译结果。监视每次停下都会重新求值
    classes: HashMap<(u64, String), CompileResult>,
    /// 用类加载器定义的类不会卸载，同一份源码只定义一次
    defined: HashMap<(u64, String), u64>,
}

impl Compiled {
    /// 换了目标 JVM。
    pub fn reset(&mut self) {
        self.toolchain = None;
        self.classes.clear();
        self.defined.clear();
    }
}

struct Toolchain {
    javac: PathBuf,
    /// 目标 JVM 的版本
    version: u32,
    /// javac 比目标 JVM 新
    newer: bool,
    class_path: Vec<PathBuf>,
}

/// 能编译的片段。
pub(crate) struct Snippet {
    source: String,
    body: ast::Block,
}

/// 文本里有 lambda 或方法引用、又没有语法错误时，返回可以编译的片段。
pub(crate) fn snippet(text: &str) -> Option<Snippet> {
    if !text.contains("->") && !text.contains("::") {
        return None;
    }
    ["", ";"].iter().find_map(|terminator| {
        let (source, body, error) = parse_block(text, terminator);
        let body = body.filter(|_| error.is_none())?;
        let compiled = body.syntax().descendants().any(|node| {
            matches!(
                node.kind(),
                SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_REF
            )
        });
        compiled.then_some(Snippet { source, body })
    })
}

/// 传给编译出的方法的一个参数。
struct Param {
    name: String,
    ty: String,
    value: Value,
}

/// 当前代码所在的类和它的外层类，由内到外。
struct Enclosing {
    class: u64,
    /// 源码里的名字；匿名类、局部类没有
    name: Option<String>,
    /// 实例和参数名；静态上下文里没有
    instance: Option<(u64, String)>,
}

struct Edit {
    range: TextRange,
    text: String,
}

/// 生成的方法体。
struct Body {
    text: String,
    has_value: bool,
}

impl Session {
    pub(crate) fn eval_compiled(&mut self, cx: &mut Cx, snippet: &Snippet) -> anyhow::Result<Val> {
        let vm = cx.vm.clone();
        check_supported(&snippet.body)?;
        let host = cx.frame.location.class;
        let loader = vm.class_loader(host)?;
        anyhow::ensure!(
            loader != 0,
            trs!(
                "JDK 自己的类里不能求值 lambda 和方法引用",
                "Lambdas and method references cannot be evaluated inside JDK classes"
            )
        );
        let enclosing = enclosing(&vm, cx)?;
        let mut edits = Vec::new();
        let mut params = Vec::new();
        self.resolve_names(cx, snippet, &enclosing, &mut edits, &mut params)?;
        let toolchain = self.toolchain(cx)?;
        let imports = self.imports(cx);

        // 最后的表达式先当作有值；调用的是 void 方法时再编译一次
        let mut failure = None;
        for with_value in [true, false] {
            let body = method_body(snippet, &edits, with_value);
            let source = class_source(&vm, host, &enclosing, &imports, &params, &body.text)?;
            match self.compile(&vm, host, &toolchain, &source) {
                Ok(bytes) => {
                    let class =
                        self.define(cx, host, loader, toolchain.version, &source, &bytes)?;
                    let value = self.run_compiled(cx, class, &params)?;
                    return Ok(if body.has_value {
                        Val::Jdwp(value, None)
                    } else {
                        Val::Jdwp(Value::Void, Some("V".to_owned()))
                    });
                }
                Err(error) => {
                    let retry = with_value && error.contains("void");
                    failure = Some(error);
                    if !retry {
                        break;
                    }
                }
            }
        }
        bail!(tr!(
            "编译失败：{}",
            "Compilation failed: {}",
            failure.unwrap_or_default()
        ))
    }

    /// 片段以外的名字：局部变量变成参数，字段和方法补上接收者。
    fn resolve_names(
        &mut self,
        cx: &mut Cx,
        snippet: &Snippet,
        enclosing: &[Enclosing],
        edits: &mut Vec<Edit>,
        params: &mut Vec<Param>,
    ) -> anyhow::Result<()> {
        let vm = cx.vm.clone();
        let root = snippet.body.syntax();
        let declared = declared_names(root);
        let locals = self.visible_locals(&vm, &cx.frame)?.unwrap_or_default();
        let mut used_locals = BTreeSet::new();
        let mut used_instances = BTreeSet::new();
        for node in root.descendants() {
            let range = node.text_range();
            if let Some(this) = ast::ThisExpr::cast(node.clone()) {
                let index = match this.qualifier() {
                    None => Some(0),
                    Some(outer) => {
                        let outer = outer.syntax().text().to_string();
                        enclosing.iter().position(|e| {
                            e.name.as_ref().is_some_and(|name| {
                                *name == outer || name.ends_with(&format!(".{outer}"))
                            })
                        })
                    }
                };
                let index = index.filter(|&i| enclosing[i].instance.is_some());
                let Some(index) = index else {
                    bail!(tr!(
                        "这里没有 `{}`",
                        "`{}` is not available here",
                        node.text()
                    ));
                };
                used_instances.insert(index);
                edits.push(Edit {
                    range,
                    text: this_name(index),
                });
                continue;
            }
            // `list::add` 里的 `list` 可能解析成类型
            let name = if let Some(name) = ast::NameExpr::cast(node.clone()) {
                if node
                    .parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::SWITCH_LABEL)
                {
                    continue;
                }
                name.name_ref().map(|n| n.text().to_string())
            } else if let Some(reference) = ast::MethodRef::cast(node.clone()) {
                reference
                    .receiver_type()
                    .map(|ty| ty.syntax().text().to_string())
            } else {
                None
            };
            if let Some(name) = name {
                let first = name.split('.').next().unwrap_or_default().trim().to_owned();
                if declared
                    .iter()
                    .any(|(d, scope)| *d == first && scope.contains_range(range))
                {
                    continue;
                }
                if locals.iter().any(|v| v.name == first) {
                    used_locals.insert(first);
                    continue;
                }
                for (i, outer) in enclosing.iter().enumerate() {
                    if let Some((_, field)) = find_field(&vm, outer.class, &first)? {
                        anyhow::ensure!(
                            cx.frame.location.method != 0,
                            crate::evaluator::obsolete_name(&first)
                        );
                        qualify(
                            enclosing,
                            i,
                            field.is_static(),
                            range,
                            edits,
                            &mut used_instances,
                        );
                        break;
                    }
                }
                continue;
            }
            if let Some(call) = ast::MethodCall::cast(node) {
                let (None, Some(name)) = (call.receiver(), call.name_ref()) else {
                    continue;
                };
                for (i, outer) in enclosing.iter().enumerate() {
                    let methods = self.methods_named(&vm, outer.class, name.text().as_str())?;
                    if !methods.is_empty() {
                        let is_static = methods.iter().all(|(_, m)| m.is_static());
                        qualify(enclosing, i, is_static, range, edits, &mut used_instances);
                        break;
                    }
                }
            }
        }
        for index in used_instances {
            if let Some((id, name)) = &enclosing[index].instance {
                params.push(Param {
                    name: name.clone(),
                    ty: instance_type(&vm, enclosing[index].class)?,
                    value: Value::Object {
                        tag: tag::OBJECT,
                        id: *id,
                    },
                });
            }
        }
        let generics = if used_locals.is_empty() {
            Vec::new()
        } else {
            let location = cx.frame.location;
            vm.generic_variables(location.class, location.method)
                .unwrap_or_default()
        };
        for name in used_locals {
            let Some(local) = locals.iter().rev().find(|v| v.name == name) else {
                continue;
            };
            let generic = generics
                .iter()
                .find(|(index, slot, _)| (*index, *slot) == (local.code_index, local.slot))
                .and_then(|(.., signature)| java_type(signature));
            let ty = generic
                .or_else(|| java_type(&local.signature))
                .unwrap_or_else(|| "java.lang.Object".to_owned());
            let value = match self.eval_name(cx, &name)? {
                Val::Jdwp(value, _) => value,
                _ => bail!(incomplete()),
            };
            params.push(Param { name, ty, value });
        }
        Ok(())
    }

    // ---------------------------------------------------------------
    // 编译
    // ---------------------------------------------------------------

    fn toolchain(&mut self, cx: &mut Cx) -> anyhow::Result<Rc<Toolchain>> {
        if let Some(toolchain) = &self.compiled.toolchain {
            return Ok(toolchain.clone());
        }
        let version = self
            .system_property(cx, "java.specification.version")?
            .and_then(|v| v.trim_start_matches("1.").parse::<u32>().ok())
            .context(trs!(
                "读不到目标 JVM 的版本",
                "Cannot read the version of the target JVM"
            ))?;
        let home = self.system_property(cx, "java.home")?.map(PathBuf::from);
        // JDK 8 的 `java.home` 是里面的 jre 目录
        let own = home
            .iter()
            .flat_map(|home| [Some(home.as_path()), home.parent()]);
        let jdk = own
            .flatten()
            .filter(|home| javac_in(home).is_file())
            .find_map(|home| project_model::select_jdk(Some(home), None))
            .filter(|jdk| jdk.version == version)
            .or_else(|| project_model::select_jdk(None, Some(version)))
            .filter(|jdk| jdk.version >= version && javac_in(&jdk.home).is_file());
        let Some(jdk) = jdk else {
            bail!(tr!(
                "求值 lambda 和方法引用需要 JDK {version} 或更高版本的 javac",
                "Evaluating lambdas and method references needs javac from JDK {version} or later"
            ));
        };
        let directory = self.system_property(cx, "user.dir")?.unwrap_or_default();
        let mut class_path = Vec::new();
        for property in ["java.class.path", "jdk.module.path"] {
            let value = self.system_property(cx, property)?.unwrap_or_default();
            class_path.extend(
                std::env::split_paths(&value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| Path::new(&directory).join(path)),
            );
        }
        class_path.extend(self.compiled.project_class_path.iter().cloned());
        class_path.retain(|path| path.exists());
        let toolchain = Rc::new(Toolchain {
            javac: javac_in(&jdk.home),
            version,
            newer: jdk.version > version,
            class_path,
        });
        self.compiled.toolchain = Some(toolchain.clone());
        Ok(toolchain)
    }

    fn system_property(&mut self, cx: &mut Cx, name: &str) -> anyhow::Result<Option<String>> {
        let name = self.new_string(cx, name)?;
        let value = self.call_jdk(
            cx,
            "Ljava/lang/System;",
            "getProperty",
            "(Ljava/lang/String;)Ljava/lang/String;",
            None,
            vec![name],
        )?;
        value
            .object_id()
            .map(|id| cx.vm.string_value(id))
            .transpose()
    }

    fn compile(
        &mut self,
        vm: &Vm,
        host: u64,
        toolchain: &Toolchain,
        source: &str,
    ) -> CompileResult {
        let key = (host, source.to_owned());
        if let Some(result) = self.compiled.classes.get(&key) {
            return result.clone();
        }
        let result = vm
            .class_signature(host)
            .and_then(|signature| {
                let binary = signature.trim_start_matches('L').trim_end_matches(';');
                run_javac(toolchain, binary, source)
            })
            .unwrap_or_else(|err| Err(format!("{err:#}")))
            .map(Rc::new);
        if self.compiled.classes.len() >= 64 {
            self.compiled.classes.clear();
        }
        self.compiled.classes.insert(key, result.clone());
        result
    }

    // ---------------------------------------------------------------
    // 在目标 JVM 里定义和执行
    // ---------------------------------------------------------------

    fn define(
        &mut self,
        cx: &mut Cx,
        host: u64,
        loader: u64,
        version: u32,
        source: &str,
        bytes: &[u8],
    ) -> anyhow::Result<u64> {
        let vm = cx.vm.clone();
        let key = (loader, source.to_owned());
        if let Some(&class) = self.compiled.defined.get(&key) {
            return Ok(class);
        }
        let array = self.new_array(cx, "[B", bytes.len() as i32)?;
        let array_id = array.object_id().context(incomplete())?;
        let values: Vec<Value> = bytes.iter().map(|b| Value::Byte(*b as i8)).collect();
        vm.set_array_values(array_id, 0, &values)?;

        if version >= HIDDEN_CLASSES {
            let lookup = self.jdk_constant(cx, LOOKUP, "IMPL_LOOKUP")?;
            let nestmate = self.jdk_constant(cx, LOOKUP_OPTION, "NESTMATE")?;
            let options = self.new_array(cx, &format!("[{LOOKUP_OPTION}"), 1)?;
            vm.set_array_values(options.object_id().context(incomplete())?, 0, &[nestmate])?;
            let host_object = class_value(vm.class_object(host)?);
            let lookup = self.call_jdk(
                cx,
                LOOKUP,
                "in",
                &format!("(Ljava/lang/Class;){LOOKUP}"),
                lookup.object_id(),
                vec![host_object],
            )?;
            let defined = self.call_jdk(
                cx,
                LOOKUP,
                "defineHiddenClass",
                &format!("([BZ[{LOOKUP_OPTION}){LOOKUP}"),
                lookup.object_id(),
                vec![array, Value::Boolean(true), options],
            )?;
            let class = self.call_jdk(
                cx,
                LOOKUP,
                "lookupClass",
                "()Ljava/lang/Class;",
                defined.object_id(),
                Vec::new(),
            )?;
            return vm.reflected_type(class.object_id().context(incomplete())?);
        }
        let defined = self.call_jdk(
            cx,
            "Ljava/lang/ClassLoader;",
            "defineClass",
            "(Ljava/lang/String;[BII)Ljava/lang/Class;",
            Some(loader),
            vec![
                Value::Object {
                    tag: tag::STRING,
                    id: 0,
                },
                array,
                Value::Int(0),
                Value::Int(bytes.len() as i32),
            ],
        )?;
        let object = defined.object_id().context(incomplete())?;
        self.link_class(cx, object)?;
        let class = vm.reflected_type(object)?;
        self.compiled.defined.insert(key, class);
        Ok(class)
    }

    fn run_compiled(&mut self, cx: &mut Cx, class: u64, params: &[Param]) -> anyhow::Result<Value> {
        let method = cx
            .vm
            .methods(class)?
            .iter()
            .find(|m| m.name == METHOD)
            .context(incomplete())?
            .id;
        let invoke = Invoke::Static {
            class,
            interface: false,
            thread: cx.frame.thread,
            method,
            args: params.iter().map(|p| p.value).collect(),
        };
        self.invoke(cx, invoke)
    }

    /// 已经初始化的 JDK 类。
    fn jdk_class(&mut self, cx: &mut Cx, signature: &str) -> anyhow::Result<u64> {
        let class = self
            .class_by_signature(cx, signature)?
            .with_context(|| tr!("找不到 {signature}", "Cannot find {signature}"))?;
        self.initialize_if_needed(cx, class)?;
        Ok(class)
    }

    fn jdk_constant(&mut self, cx: &mut Cx, class: &str, name: &str) -> anyhow::Result<Value> {
        let class = self.jdk_class(cx, class)?;
        let (_, field) = find_field(&cx.vm, class, name)?.context(incomplete())?;
        let values = cx.vm.static_values(class, &[field.id])?;
        values.first().copied().context(incomplete())
    }

    fn call_jdk(
        &mut self,
        cx: &mut Cx,
        class: &str,
        name: &str,
        signature: &str,
        object: Option<u64>,
        args: Vec<Value>,
    ) -> anyhow::Result<Value> {
        let class = self.jdk_class(cx, class)?;
        let method = cx
            .vm
            .methods(class)?
            .iter()
            .find(|m| m.name == name && m.signature == signature)
            .with_context(|| tr!("找不到方法 {name}", "Cannot find the method {name}"))?
            .id;
        let thread = cx.frame.thread;
        let invoke = match object {
            Some(object) => Invoke::Instance {
                object,
                class,
                thread,
                method,
                args,
                nonvirtual: false,
            },
            None => Invoke::Static {
                class,
                interface: false,
                thread,
                method,
                args,
            },
        };
        self.invoke(cx, invoke)
    }
}

// ---------------------------------------------------------------
// 生成源码
// ---------------------------------------------------------------

const METHOD: &str = "__eval";

fn this_name(index: usize) -> String {
    format!("__this{index}")
}

fn class_value(id: u64) -> Value {
    Value::Object {
        tag: tag::CLASS_OBJECT,
        id,
    }
}

fn check_supported(body: &ast::Block) -> anyhow::Result<()> {
    for node in body.syntax().descendants() {
        let what = match node.kind() {
            SyntaxKind::SUPER_EXPR => "`super`",
            SyntaxKind::CLASS_BODY => {
                trs!("匿名类和局部类型声明", "anonymous classes and local types")
            }
            _ => continue,
        };
        bail!(tr!(
            "用到 lambda 或方法引用的代码不支持{what}",
            "Code with lambdas or method references does not support {what}"
        ));
    }
    Ok(())
}

/// 片段里声明的名字和它的作用域。
fn declared_names(root: &SyntaxNode) -> Vec<(String, TextRange)> {
    root.descendants()
        .filter_map(ast::Name::cast)
        .filter_map(|name| {
            let scope = name.syntax().ancestors().find(|node| {
                matches!(
                    node.kind(),
                    SyntaxKind::BLOCK
                        | SyntaxKind::LAMBDA_EXPR
                        | SyntaxKind::FOR_STMT
                        | SyntaxKind::FOREACH_STMT
                        | SyntaxKind::TRY_STMT
                        | SyntaxKind::CATCH_CLAUSE
                        | SyntaxKind::SWITCH_BLOCK
                )
            })?;
            Some((name.text().to_string(), scope.text_range()))
        })
        .collect()
}

/// 在 `range` 前面补上第 `index` 层类的实例或类名。
fn qualify(
    enclosing: &[Enclosing],
    index: usize,
    is_static: bool,
    range: TextRange,
    edits: &mut Vec<Edit>,
    used_instances: &mut BTreeSet<usize>,
) {
    let outer = &enclosing[index];
    let receiver = match (&outer.instance, &outer.name) {
        (Some((_, name)), _) if !is_static => {
            used_instances.insert(index);
            name.clone()
        }
        (_, Some(name)) => name.clone(),
        _ => return,
    };
    edits.push(Edit {
        range: TextRange::empty(range.start()),
        text: format!("{receiver}."),
    });
}

fn enclosing(vm: &Vm, cx: &Cx) -> anyhow::Result<Vec<Enclosing>> {
    let mut objects = Vec::new();
    if let Some(this) = vm.this_object(cx.frame.thread, cx.frame.frame)?.object_id() {
        objects.push(this);
        objects.extend(outer_instances(vm, this));
    }
    let mut chains = Vec::new();
    for object in objects {
        chains.push((object, vm.class_chain(vm.object_type(object)?)?));
    }
    enclosing_classes(vm, cx.frame.location.class)
        .into_iter()
        .enumerate()
        .map(|(i, class)| {
            Ok(Enclosing {
                class,
                name: java_type(&vm.class_signature(class)?),
                instance: chains
                    .iter()
                    .find(|(_, chain)| chain.contains(&class))
                    .map(|(object, _)| (*object, this_name(i))),
            })
        })
        .collect()
}

/// 实例参数的类型：泛型类用通配符，否则字段的类型实参会被擦除。匿名类用它的父类型。
fn instance_type(vm: &Vm, class: u64) -> anyhow::Result<String> {
    let Some(name) = java_type(&vm.class_signature(class)?) else {
        let parent = match vm.superclass(class)? {
            Some(parent) if vm.class_signature(parent)? != "Ljava/lang/Object;" => Some(parent),
            _ => vm.interfaces(class)?.first().copied(),
        };
        return match parent {
            Some(parent) => instance_type(vm, parent),
            None => Ok("java.lang.Object".to_owned()),
        };
    };
    let mut arguments = Vec::new();
    for class in enclosing_classes(vm, class) {
        arguments.push(wildcards(&vm.class_generic_signature(class)?));
        if vm.class_modifiers(class)? & ACC_STATIC != 0 {
            break;
        }
    }
    let mut segments: Vec<String> = name.split('.').map(str::to_owned).collect();
    for (segment, arguments) in segments.iter_mut().rev().zip(arguments) {
        segment.push_str(&arguments);
    }
    Ok(segments.join("."))
}

/// `<K:Ljava/lang/Object;V:Ljava/lang/Object;>…` → `<?, ?>`；不是泛型类时为空。
fn wildcards(class_signature: &str) -> String {
    let Some(rest) = class_signature.strip_prefix('<') else {
        return String::new();
    };
    let mut count = 0;
    let mut depth = 0;
    let mut in_name = true;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if in_name {
            if bytes[i] == b'>' {
                break;
            }
            if bytes[i] == b':' {
                count += 1;
                in_name = false;
            }
            i += 1;
            continue;
        }
        // 上界：一个类型签名（接口上界前面还有一个 `:`）
        match bytes[i] {
            b':' | b'[' => {
                i += 1;
                continue;
            }
            b'L' | b'T' => {
                while i < bytes.len() {
                    match bytes[i] {
                        b'<' => depth += 1,
                        b'>' => depth -= 1,
                        b';' if depth == 0 => break,
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
                in_name = bytes.get(i) != Some(&b':');
            }
            _ => in_name = true,
        }
    }
    if count == 0 {
        return String::new();
    }
    format!("<{}>", vec!["?"; count].join(", "))
}

/// 类型签名在源码里的写法。类型变量、匿名类和局部类写不出来，返回 `None`；作为类型实参时写成 `?`。
fn java_type(signature: &str) -> Option<String> {
    let mut rest = signature;
    let ty = read_type(&mut rest);
    ty.filter(|_| rest.is_empty())
}

/// 读一个类型签名；写不出来的也读完。
fn read_type(rest: &mut &str) -> Option<String> {
    let first = rest.chars().next()?;
    *rest = &rest[first.len_utf8()..];
    let primitive = match first {
        'B' => "byte",
        'C' => "char",
        'D' => "double",
        'F' => "float",
        'I' => "int",
        'J' => "long",
        'S' => "short",
        'Z' => "boolean",
        '[' => return read_type(rest).map(|element| format!("{element}[]")),
        'T' => {
            let end = rest.find(';')?;
            *rest = &rest[end + 1..];
            return None;
        }
        'L' => {
            let mut name = Some(String::new());
            loop {
                let end = rest.find(['<', '.', ';'])?;
                let part = source_name(&rest[..end]);
                if let (Some(name), Some(part)) = (&mut name, &part) {
                    name.push_str(part);
                } else {
                    name = None;
                }
                let mut stop = rest.as_bytes()[end];
                *rest = &rest[end + 1..];
                if stop == b'<' {
                    let mut arguments = Vec::new();
                    while !rest.starts_with('>') {
                        arguments.push(read_argument(rest)?);
                    }
                    if let Some(name) = &mut name {
                        name.push_str(&format!("<{}>", arguments.join(", ")));
                    }
                    stop = *rest.as_bytes().get(1)?;
                    *rest = &rest[2..];
                }
                if stop == b';' {
                    return name;
                }
                if let Some(name) = &mut name {
                    name.push('.');
                }
            }
        }
        _ => return None,
    };
    Some(primitive.to_owned())
}

/// 一个类型实参；签名不完整时返回 `None`。
fn read_argument(rest: &mut &str) -> Option<String> {
    let bound = match rest.as_bytes().first()? {
        b'*' => {
            *rest = &rest[1..];
            return Some("?".to_owned());
        }
        b'+' => "? extends ",
        b'-' => "? super ",
        _ => "",
    };
    if !bound.is_empty() {
        *rest = &rest[1..];
    }
    Some(match read_type(rest) {
        Some(ty) => format!("{bound}{ty}"),
        None => "?".to_owned(),
    })
}

/// `java/util/Map$Entry` → `java.util.Map.Entry`；匿名类和局部类返回 `None`。
fn source_name(binary: &str) -> Option<String> {
    let (package, class) = match binary.rsplit_once('/') {
        Some((package, class)) => (package.replace('/', ".") + ".", class),
        None => (String::new(), binary),
    };
    class
        .split('$')
        .all(|part| part.starts_with(|c: char| !c.is_ascii_digit()))
        .then(|| package + &class.replace('$', "."))
}

/// 方法体的文本。`with_value`：最后一个表达式是结果。
fn method_body(snippet: &Snippet, edits: &[Edit], with_value: bool) -> Body {
    let mut before: Vec<(TextRange, &str)> = Vec::new();
    let mut has_value = false;
    let last = snippet
        .body
        .statements()
        .filter(|s| !matches!(s, ast::Stmt::EmptyStmt(_)))
        .last();
    let result = match last {
        Some(ast::Stmt::ExprStmt(statement)) if with_value => statement.expr(),
        _ => None,
    };
    if let Some(expr) = &result {
        let range = expr.syntax().text_range();
        before.push((TextRange::empty(range.start()), "return ("));
        before.push((TextRange::empty(range.end()), ")"));
        has_value = true;
    }
    for statement in snippet
        .body
        .syntax()
        .descendants()
        .filter_map(ast::ReturnStmt::cast)
    {
        let in_lambda = statement
            .syntax()
            .ancestors()
            .any(|node| node.kind() == SyntaxKind::LAMBDA_EXPR);
        if in_lambda {
            continue;
        }
        if statement.expr().is_some() {
            has_value = true;
        } else {
            before.push((statement.syntax().text_range(), "return null;"));
        }
    }
    before.extend(edits.iter().map(|e| (e.range, e.text.as_str())));
    before.sort_by_key(|(range, _)| range.start());

    let whole = snippet.body.syntax().text_range();
    let mut position = usize::from(whole.start()) + 1;
    let mut text = String::new();
    for (range, replacement) in before {
        text.push_str(&snippet.source[position..usize::from(range.start())]);
        text.push_str(replacement);
        position = usize::from(range.end());
    }
    text.push_str(&snippet.source[position..usize::from(whole.end()) - 1]);
    Body { text, has_value }
}

fn class_source(
    vm: &Vm,
    host: u64,
    enclosing: &[Enclosing],
    imports: &Imports,
    params: &[Param],
    body: &str,
) -> anyhow::Result<String> {
    let signature = vm.class_signature(host)?;
    let package = signature
        .trim_start_matches('L')
        .rsplit_once('/')
        .map(|(package, _)| package.replace('/', "."));
    let mut text = String::new();
    if let Some(package) = &package {
        text.push_str(&format!("package {package};\n"));
        // 成员类型在当前代码里可以直接用简单名
        for name in enclosing.iter().filter_map(|e| e.name.as_ref()) {
            text.push_str(&format!("import {name}.*;\n"));
        }
    }
    for name in &imports.single {
        text.push_str(&format!("import {name};\n"));
    }
    for name in &imports.on_demand {
        text.push_str(&format!("import {name}.*;\n"));
    }
    for (class, member) in &imports.static_single {
        text.push_str(&format!("import static {class}.{member};\n"));
    }
    for name in &imports.static_on_demand {
        text.push_str(&format!("import static {name}.*;\n"));
    }
    let params: Vec<String> = params
        .iter()
        .map(|p| format!("final {} {}", p.ty, p.name))
        .collect();
    // `if (true)`：片段以 return 结束时，后面的语句也不算不可达（JLS 14.22）
    text.push_str(&format!(
        "final class {CLASS_MARK} {{\nstatic java.lang.Object {METHOD}({}) throws java.lang.Throwable {{ if (true) {{{body}\n}} return null; }}\n{FUNCTIONS}}}\n",
        params.join(", ")
    ));
    // 普通加载的类不能重名：名字由内容决定
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    Ok(text.replacen(CLASS_MARK, &format!("Eval__{hash:016x}"), 1))
}

const CLASS_MARK: &str = "Eval__CLASS";

/// 代替 `LambdaMetafactory` 的两个引导方法（见 [`own_metafactory`]），参数和结果都一样。真正交给
/// `LambdaMetafactory` 的函数体是 `MethodHandle.invokeExact`，原来的函数体的句柄是函数对象捕获的第一个
/// 值，后面是原来捕获的变量。句柄每处代码只准备一次，不是每个函数对象一次。这里不能用 lambda 和字符串拼接。
const FUNCTIONS: &str = r#"
static java.lang.invoke.CallSite metafactory(java.lang.invoke.MethodHandles.Lookup caller, java.lang.String name, java.lang.invoke.MethodType factory, java.lang.invoke.MethodType erased, java.lang.invoke.MethodHandle body, java.lang.invoke.MethodType type) throws java.lang.Throwable {
    return altMetafactory(caller, name, factory, erased, body, type, 0);
}
static java.lang.invoke.CallSite altMetafactory(java.lang.invoke.MethodHandles.Lookup caller, java.lang.String name, java.lang.invoke.MethodType factory, java.lang.Object... args) throws java.lang.Throwable {
    java.lang.invoke.MethodHandle body = (java.lang.invoke.MethodHandle) args[1];
    body = body.asType(body.type().dropParameterTypes(0, factory.parameterCount()).insertParameterTypes(0, factory.parameterList()));
    args[1] = java.lang.invoke.MethodHandles.exactInvoker(body.type());
    java.lang.invoke.MethodHandle create = ((java.lang.invoke.CallSite) caller.findStatic(java.lang.invoke.LambdaMetafactory.class, "altMetafactory", java.lang.invoke.MethodType.methodType(java.lang.invoke.CallSite.class, java.lang.invoke.MethodHandles.Lookup.class, java.lang.String.class, java.lang.invoke.MethodType.class, java.lang.Object[].class))
        .invoke(caller, name, factory.insertParameterTypes(0, java.lang.invoke.MethodHandle.class), args)).getTarget();
    return new java.lang.invoke.ConstantCallSite(create.bindTo(body));
}
"#;

// ---------------------------------------------------------------
// 运行 javac
// ---------------------------------------------------------------

fn javac_in(home: &Path) -> PathBuf {
    home.join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX))
}

/// 用完就删的目录。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<TempDir> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "java-analyzer-eval-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // 上一个同进程号的会话异常退出时可能留下目录
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        create_private_dir(&path)?;
        Ok(TempDir(path))
    }
}

/// 建一个别的用户进不去的目录。
#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

/// Windows 上临时目录本来就在用户自己的目录里。
#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 编译。外层的错误是运行不了 javac，里层是编译错误。
fn run_javac(
    toolchain: &Toolchain,
    host: &str,
    source: &str,
) -> anyhow::Result<Result<Vec<u8>, String>> {
    let dir = TempDir::new()?;
    let opened = dir.0.join("opened");
    let out = dir.0.join("out");
    std::fs::create_dir(&opened)?;
    std::fs::create_dir(&out)?;
    let found = copy_nest(toolchain, host, &opened)?;
    anyhow::ensure!(
        found,
        tr!(
            "在本机的类路径里找不到 {}",
            "Cannot find {} on the class path of this machine",
            host.replace('/', ".")
        )
    );
    let file = dir.0.join("Eval.java");
    std::fs::write(&file, source)?;
    let class_path = std::env::join_paths(
        std::iter::once(opened.as_path()).chain(toolchain.class_path.iter().map(PathBuf::as_path)),
    )?;
    let log = dir.0.join("log");
    let output = std::fs::File::create(&log)?;
    let mut command = Command::new(&toolchain.javac);
    // 编译错误要按内容判断，固定用英文
    command
        .args(["-J-Duser.language=en", "-J-Duser.country=US"])
        .args(["-J-Xshare:auto", "-J-XX:TieredStopAtLevel=1"])
        .args(["-proc:none", "-nowarn", "-Xlint:none", "-g:none"])
        .args(["-encoding", "UTF-8"]);
    if toolchain.newer {
        command.args(["--release", &toolchain.version.to_string()]);
    }
    if class_path.len() > MAX_CLASS_PATH_ARG {
        let quoted = class_path
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let arguments = dir.0.join("arguments");
        std::fs::write(&arguments, format!("-cp \"{quoted}\"\n"))?;
        command.arg(format!("@{}", arguments.display()));
    } else {
        command.arg("-cp").arg(&class_path);
    }
    let mut child = command
        .arg("-d")
        .arg(&out)
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .spawn()
        .with_context(|| tr!("无法启动 {}", "Cannot start {}", toolchain.javac.display()))?;
    let deadline = Instant::now() + COMPILE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(trs!("编译超时", "The compilation timed out"));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !status.success() {
        let log = std::fs::read(&log)?;
        return Ok(Err(first_error(&String::from_utf8_lossy(&log))));
    }
    let package = host.rsplit_once('/').map_or("", |(package, _)| package);
    let mut classes = Vec::new();
    for entry in std::fs::read_dir(out.join(package))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "class") {
            classes.push(path);
        }
    }
    // 枚举的 `switch` 会多生成一个类
    let [class] = classes.as_slice() else {
        bail!(trs!(
            "不支持会生成多个类的代码（例如对枚举的 `switch`）",
            "Code that compiles to several classes, such as a `switch` on an enum, is not supported"
        ));
    };
    let mut bytes = std::fs::read(class)?;
    if toolchain.version >= HIDDEN_CLASSES {
        own_metafactory(&mut bytes).context(incomplete())?;
    }
    Ok(Ok(bytes))
}

/// javac 输出里的第一个错误，连同 `symbol:` 那一行。
fn first_error(log: &str) -> String {
    let mut lines = log.lines();
    let error = lines.find_map(|line| line.split_once("error: ").map(|(_, message)| message));
    let Some(error) = error else {
        return log.lines().next().unwrap_or_default().to_owned();
    };
    let symbol = lines
        .take_while(|line| !line.contains("error: "))
        .find_map(|line| line.trim().strip_prefix("symbol:"));
    match symbol {
        Some(symbol) => format!(
            "{error}: {}",
            symbol.split_whitespace().collect::<Vec<_>>().join(" ")
        ),
        None => error.to_owned(),
    }
}

/// 把 `host` 所在的顶层类和它的全部成员类复制到 `to`；能定义成嵌套成员时去掉 `private`。
fn copy_nest(toolchain: &Toolchain, host: &str, to: &Path) -> anyhow::Result<bool> {
    let (package, class) = host.rsplit_once('/').unwrap_or(("", host));
    let top = class.split('$').next().unwrap_or(class);
    let in_nest = |file: &str| {
        file.strip_suffix(".class")
            .and_then(|name| name.strip_prefix(top))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('$'))
    };
    let target = to.join(package);
    std::fs::create_dir_all(&target)?;
    let save = |name: &str, mut bytes: Vec<u8>| -> anyhow::Result<()> {
        if toolchain.version >= HIDDEN_CLASSES {
            open_members(&mut bytes).context(incomplete())?;
        }
        Ok(std::fs::write(target.join(name), bytes)?)
    };
    let top_entry = format!(
        "{}{top}.class",
        if package.is_empty() {
            String::new()
        } else {
            format!("{package}/")
        }
    );
    for entry in &toolchain.class_path {
        if entry.is_dir() {
            if !entry.join(&top_entry).is_file() {
                continue;
            }
            for file in std::fs::read_dir(entry.join(package))? {
                let file = file?;
                let name = file.file_name().to_string_lossy().into_owned();
                if in_nest(&name) {
                    save(&name, std::fs::read(file.path())?)?;
                }
            }
            return Ok(true);
        }
        let Ok(file) = std::fs::File::open(entry) else {
            continue;
        };
        let Ok(mut archive) = zip::ZipArchive::new(std::io::BufReader::new(file)) else {
            continue;
        };
        if archive.index_for_name(&top_entry).is_none() {
            continue;
        }
        let names: Vec<String> = archive
            .file_names()
            .map(|name| Ok(name?.into_owned()))
            .collect::<Result<_, zip::result::ZipError>>()?;
        for name in names {
            let (dir, simple) = name.rsplit_once('/').unwrap_or(("", &name));
            if dir == package && in_nest(simple) {
                let mut bytes = Vec::new();
                archive.by_name(&name)?.read_to_end(&mut bytes)?;
                save(simple, bytes)?;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn u2(bytes: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes(
        bytes.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn u4(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?)).ok()
}

/// class 文件的常量池：每一项的位置（没有用到的下标是 0），和常量池后面第一个字节的位置。
fn constants(bytes: &[u8]) -> Option<(Vec<usize>, usize)> {
    let mut entries = vec![0; u2(bytes, 8)?];
    let mut at = 10;
    let mut index = 1;
    while index < entries.len() {
        entries[index] = at;
        at += match *bytes.get(at)? {
            1 => 3 + u2(bytes, at + 1)?,
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => 5,
            5 | 6 => {
                index += 1;
                9
            }
            7 | 8 | 16 | 19 | 20 => 3,
            15 => 4,
            _ => return None,
        };
        index += 1;
    }
    Some((entries, at))
}

/// 常量池里位于 `at` 的一项是不是文本 `text`。
fn is_text(bytes: &[u8], at: usize, text: &str) -> bool {
    bytes.get(at) == Some(&1)
        && u2(bytes, at + 1) == Some(text.len())
        && bytes.get(at + 3..at + 3 + text.len()) == Some(text.as_bytes())
}

/// 把对 `LambdaMetafactory` 的方法的引用改成对这个类自己的同名方法（[`FUNCTIONS`]）的引用。
/// 格式不对时返回 `None`。
fn own_metafactory(bytes: &mut [u8]) -> Option<()> {
    const METHOD_REF: u8 = 10;
    let (entries, end) = constants(bytes)?;
    let this_class = [*bytes.get(end + 2)?, *bytes.get(end + 3)?];
    for &method in entries.iter().filter(|&&at| at != 0) {
        if bytes[method] != METHOD_REF {
            continue;
        }
        let class = *entries.get(u2(bytes, method + 1)?)?;
        let name = *entries.get(u2(bytes, class + 1)?)?;
        if is_text(bytes, name, "java/lang/invoke/LambdaMetafactory") {
            bytes[method + 1..method + 3].copy_from_slice(&this_class);
        }
    }
    Some(())
}

/// 把 class 文件里的类、字段、方法和成员类都改成 public。格式不对时返回 `None`。
fn open_members(bytes: &mut [u8]) -> Option<()> {
    fn open(bytes: &mut [u8], at: usize) -> Option<()> {
        // 去掉 private、protected，加上 public
        let low = bytes.get_mut(at + 1)?;
        *low = (*low & !0x06) | 0x01;
        Some(())
    }
    let (entries, mut at) = constants(bytes)?;
    open(bytes, at)?;
    at += 6;
    at += 2 + 2 * u2(bytes, at)?;
    for _ in 0..2 {
        let members = u2(bytes, at)?;
        at += 2;
        for _ in 0..members {
            open(bytes, at)?;
            let attributes = u2(bytes, at + 6)?;
            at += 8;
            for _ in 0..attributes {
                at += 6 + u4(bytes, at + 2)?;
            }
        }
    }
    let attributes = u2(bytes, at)?;
    at += 2;
    for _ in 0..attributes {
        if is_text(bytes, *entries.get(u2(bytes, at)?)?, "InnerClasses") {
            for i in 0..u2(bytes, at + 6)? {
                open(bytes, at + 8 + 8 * i + 6)?;
            }
        }
        at += 6 + u4(bytes, at + 2)?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_become_source_types() {
        for (signature, expected) in [
            ("I", Some("int")),
            ("[[J", Some("long[][]")),
            ("Ljava/util/Map$Entry;", Some("java.util.Map.Entry")),
            (
                "Ljava/util/Map<Ljava/lang/String;Ljava/util/List<+Ldemo/A;>;>;",
                Some("java.util.Map<java.lang.String, java.util.List<? extends demo.A>>"),
            ),
            (
                "Ldemo/Outer<Ljava/lang/String;>.Inner<*-[I>;",
                Some("demo.Outer<java.lang.String>.Inner<?, ? super int[]>"),
            ),
            // 类型变量和局部类写不出来
            ("Ljava/util/List<TT;>;", Some("java.util.List<?>")),
            ("Ljava/util/List<+[TT;>;", Some("java.util.List<?>")),
            ("Ljava/util/List<Ldemo/A$1;>;", Some("java.util.List<?>")),
            ("TT;", None),
            ("Ldemo/A$1Local;", None),
            ("Ljava/util/List<", None),
        ] {
            assert_eq!(java_type(signature).as_deref(), expected, "{signature}");
        }
    }

    #[test]
    fn type_parameters_become_wildcards() {
        for (signature, expected) in [
            ("", ""),
            ("Ljava/lang/Object;", ""),
            ("<T:Ljava/lang/Object;>Ljava/lang/Object;", "<?>"),
            (
                "<K::Ljava/lang/Comparable<-TK;>;V:Ljava/util/List<TK;>;:Ljava/io/Closeable;>Ljava/lang/Object;",
                "<?, ?>",
            ),
        ] {
            assert_eq!(wildcards(signature), expected, "{signature}");
        }
    }

    #[test]
    fn only_code_with_lambdas_is_compiled() {
        assert!(snippet("list.stream().map(x -> x + 1).count()").is_some());
        assert!(snippet("Runnable r = Main::touch; r.run();").is_some());
        for text in [
            "a - b",
            "\"a -> b\"",
            "x ->",
            "int a = 1; a",
            "switch (a) { default -> 1; }",
        ] {
            assert!(snippet(text).is_none(), "{text}");
        }
    }

    #[test]
    fn the_first_compiler_error_is_reported() {
        let log = "Eval.java:4: error: cannot find symbol\n  foo\n  ^\n  symbol:   variable foo\n  location: class Eval\nEval.java:5: error: other\n2 errors\n";
        assert_eq!(first_error(log), "cannot find symbol: variable foo");
        assert_eq!(first_error("Eval.java:4: error: bad\n"), "bad");
    }
}
