//! 在目标 JVM 的一个栈帧上求值 Java 表达式：`evaluate`、条件断点和日志断点共用。
//! 多条语句的代码片段在 `fragment.rs`，其中的表达式也在这里求值。
//!
//! 表达式用仓库自己的语法分析器解析，按语法树求值：
//! - 名字依次在局部变量、`this`（和外层实例）的字段、当前类的静态字段里找，找不到时当作类型名
//!   （当前类和外层类的成员类、源文件的 import、同一个包、`java.lang`）；
//! - 字段访问、数组下标和 `length`、`.class`；
//! - 方法调用：实例方法按运行时类型分派，静态方法、`super.m()`；按实参的运行时类型选重载
//!   （先不装箱、再装箱拆箱、最后变长参数），实参按形参类型拓宽、装箱拆箱、打包成变长数组；
//! - `new` 对象和数组（含初始化器）；
//! - 算术、位运算、移位、比较、字符串连接（对象调 `toString()`）、`&& || !` 短路、三元、
//!   `instanceof`、强制转换。字符串之间的 `==` 比较内容。
//!
//! 方法调用用 `INVOKE_SINGLE_THREADED` 在当前挂起的线程上执行：期间这个线程碰到的断点、单步和
//! 异常事件不停下；别的线程的事件留到调用结束后处理。超时后用 `ThreadReference.Stop` 让被调用的
//! 方法抛出异常退出，会话不会卡住。线程恢复过之后帧 ID 失效，按位置重新取。

use std::{
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use base_db::{tr, trs};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind,
};

use crate::{
    eval::{self, Lit},
    fragment::{
        check_unboxing, fragment_timeout, is_constant, narrows_to, variable_name, Fragment,
    },
    jdwp::{
        self, event_kind, reply_result, signature_to_type_name, suspend_policy, tag, FieldInfo,
        Invoke, JdwpEvent, MethodInfo, Modifier, Value, Vm,
    },
    session::{FrameRef, Session, VarRef},
    sources::{relative_source_path, FoundSource},
    variables::find_field,
};

/// 一次方法调用最多等这么久，超时后打断它
pub(crate) const INVOKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 打断之后再等多久
const ABORT_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) const OBJECT: &str = "Ljava/lang/Object;";
pub(crate) const STRING: &str = "Ljava/lang/String;";
const CLASS: &str = "Ljava/lang/Class;";

/// 求值的中间结果。
#[derive(Debug, Clone)]
pub(crate) enum Val {
    /// 目标 JVM 里的值，带静态类型的签名（知道时）
    Jdwp(Value, Option<String>),
    /// 求值过程中得到、还没放进目标 JVM 的字符串（字面量、字符串连接的结果）
    Str(String),
    /// 类型名：静态成员的接收者
    Type { class: u64, signature: String },
    /// 还没认出来的限定名前缀（可能是包名）
    Package(String),
}

fn null() -> Value {
    Value::Object {
        tag: tag::OBJECT,
        id: 0,
    }
}

/// 一次求值的上下文。
pub(crate) struct Cx {
    pub vm: Rc<Vm>,
    pub frame: FrameRef,
    /// 能不能调用方法、新建对象。悬停求值不能：鼠标划过不该改变程序状态
    pub allow_invoke: bool,
    /// 正在执行代码片段时：它的局部变量和时限
    pub fragment: Option<Fragment>,
    passive_type_lookup: bool,
    imports: Option<Rc<Imports>>,
}

/// 没能打断、不再等的方法调用：异常和单步请求还留在目标 JVM 里，返回之后要收尾。
pub(crate) struct AbandonedCall {
    pending: jdwp::PendingReply,
    thread: u64,
    step: i32,
}

/// 让 `thread` 在下一条字节码指令上发生一次单步事件，不停下。返回请求号。
fn request_step(vm: &Vm, thread: u64) -> anyhow::Result<i32> {
    vm.set_event(
        event_kind::SINGLE_STEP,
        suspend_policy::NONE,
        &[Modifier::Count(1), Modifier::NextInstruction(thread)],
    )
}

impl Cx {
    pub fn new(vm: Rc<Vm>, frame: FrameRef, allow_invoke: bool) -> Cx {
        Cx {
            vm,
            frame,
            allow_invoke,
            fragment: None,
            passive_type_lookup: false,
            imports: None,
        }
    }
}

/// 当前栈帧所在源文件的 import。
#[derive(Default)]
pub(crate) struct Imports {
    pub single: Vec<String>,
    pub on_demand: Vec<String>,
    pub static_single: Vec<(String, String)>,
    pub static_on_demand: Vec<String>,
}

/// 实参的类型，选重载用。
#[derive(Debug, Clone)]
enum ArgType {
    Primitive(u8),
    Null,
    Ref {
        class: Option<u64>,
        signature: String,
    },
}

/// Keep an explicit cast's reference type separately from the value. Runtime
/// class tags are useful for ordinary debugger expressions with erased or
/// missing source types, but must not override a cast written by the user.
struct Argument {
    value: Val,
    explicit_reference: Option<String>,
}

impl ArgType {
    fn describe(&self) -> String {
        match self {
            ArgType::Primitive(tag) => signature_to_type_name(&(*tag as char).to_string()),
            ArgType::Null => "null".to_owned(),
            ArgType::Ref { signature, .. } => signature_to_type_name(signature),
        }
    }
}

pub(crate) fn is_primitive_signature(signature: &str) -> bool {
    signature.len() == 1 && signature != "V"
}

fn operand(expr: Option<ast::Expr>) -> anyhow::Result<ast::Expr> {
    expr.context(incomplete())
}

/// 语法树缺了一部分（表达式没写完）。
pub(crate) fn incomplete() -> &'static str {
    trs!("表达式不完整", "The expression is incomplete")
}

fn unknown_name(name: &str) -> String {
    tr!("找不到名字 `{name}`", "Cannot find name `{name}`")
}

/// 旧方法的局部变量读不到，同名的字段不能冒充它。
pub(crate) fn obsolete_name(name: &str) -> String {
    tr!(
        "旧方法的局部变量读不到，`{name}` 可能是局部变量；读写字段请写 `this.{name}` 或 `类名.{name}`",
        "`{name}` may be a local variable of the obsolete method, which is unavailable; for a field, use `this.{name}` or `ClassName.{name}`"
    )
}

fn type_not_value(signature: &str) -> String {
    tr!(
        "`{}` 是类型，不是值",
        "`{}` is a type, not a value",
        signature_to_type_name(signature)
    )
}

fn no_field_value() -> &'static str {
    trs!("JVM 没有返回字段值", "The JVM returned no field value")
}

/// 字段的值：静态字段读 `declaring` 类，实例字段读 `object`。
fn field_value(vm: &Vm, declaring: u64, field: FieldInfo, object: u64) -> anyhow::Result<Val> {
    let values = if field.is_static() {
        vm.static_values(declaring, &[field.id])?
    } else {
        vm.object_values(object, &[field.id])?
    };
    let value = *values.first().context(no_field_value())?;
    Ok(Val::Jdwp(value, Some(field.signature)))
}

pub(crate) fn null_pointer(expr: impl std::fmt::Display) -> String {
    tr!(
        "java.lang.NullPointerException: `{expr}` 是 null",
        "java.lang.NullPointerException: `{expr}` is null"
    )
}

/// 程序里能读写的位置。
enum Place {
    Local {
        slot: i32,
        signature: String,
    },
    /// 静态字段在 `declaring` 类里，实例字段在 `object` 里
    Field {
        declaring: u64,
        field: FieldInfo,
        object: u64,
    },
    Element {
        array: u64,
        index: i32,
        /// 数组的静态类型和运行时类型的元素类型
        declared: String,
        runtime: String,
    },
}

/// 字段访问的结果：字段，或者不是字段的值、类型、包名。
enum Access {
    Place(Place),
    Val(Val),
}

/// 方法调用的接收者。
enum Target {
    /// 静态方法（类型名、静态上下文）
    Static,
    /// 实例方法：对象；`nonvirtual` 时不按运行时类型分派
    Object { id: u64, nonvirtual: bool },
    /// A lexical direct-superinterface invocation; it cannot dispatch virtually.
    InterfaceSuper {
        id: u64,
        interface: u64,
        lexical: u64,
    },
    /// A null receiver with a reliably resolved declared type. Keep it
    /// until argument evaluation and method selection have finished.
    NullObject { expression: String },
}

impl Session {
    /// 解析并求值。结果不会是类型名或包名。
    pub(crate) fn eval_text(&mut self, cx: &mut Cx, text: &str) -> anyhow::Result<Val> {
        let expr = eval::parse(text).map_err(anyhow::Error::msg)?;
        self.eval_value(cx, &expr)
    }

    /// 求值，结果必须是值。
    pub(crate) fn eval_value(&mut self, cx: &mut Cx, expr: &ast::Expr) -> anyhow::Result<Val> {
        match self.eval(cx, expr)? {
            Val::Type { signature, .. } => {
                bail!(type_not_value(&signature))
            }
            Val::Package(name) => bail!(unknown_name(&name)),
            val => Ok(val),
        }
    }

    /// 把结果放进目标 JVM（字符串要先创建）。
    pub(crate) fn materialize(
        &mut self,
        cx: &Cx,
        val: Val,
    ) -> anyhow::Result<(Value, Option<String>)> {
        match val {
            Val::Jdwp(value, signature) => Ok((value, signature)),
            Val::Str(text) => Ok((self.new_string(cx, &text)?, Some(STRING.to_owned()))),
            Val::Type { signature, .. } => {
                bail!(type_not_value(&signature))
            }
            Val::Package(name) => bail!(unknown_name(&name)),
        }
    }

    /// 求值并转换成要赋给 `signature` 类型变量的值：基本类型只做拓宽，引用类型按需装箱。
    pub(crate) fn eval_for_assignment(
        &mut self,
        cx: &mut Cx,
        text: &str,
        signature: &str,
    ) -> anyhow::Result<Value> {
        let val = self.eval_text(cx, text)?;
        if is_primitive_signature(signature) {
            let to = signature.as_bytes()[0];
            let primitive = self.primitive(cx, &val)?;
            let fits = primitive
                .as_ref()
                .and_then(eval::primitive_tag)
                .is_some_and(|from| from == to || eval::widens_to(from, to));
            // Java assignment conversion also permits a representable
            // integral constant expression to narrow to byte/short/char.
            // Reuse the fragment assignment proof; parsing here does not
            // evaluate the expression a second time or invoke any methods.
            if !fits {
                if let Some(value) = primitive
                    .and_then(|value| narrows_to(value, to))
                    .filter(|_| eval::parse(text).is_ok_and(|expr| is_constant(cx, &expr)))
                {
                    return Ok(value);
                }
            }
            anyhow::ensure!(
                fits,
                tr!(
                    "`{text}` 不是 {} 类型的值",
                    "`{text}` is not a value of type {}",
                    signature_to_type_name(signature)
                )
            );
        }
        self.convert_arg(cx, val, signature)
    }

    pub(crate) fn truthy(&mut self, cx: &Cx, val: &Val) -> anyhow::Result<bool> {
        match self.primitive(cx, val)? {
            Some(Value::Boolean(b)) => Ok(b),
            _ => bail!(trs!("结果不是 boolean", "The result is not a boolean")),
        }
    }

    pub(crate) fn eval(&mut self, cx: &mut Cx, expr: &ast::Expr) -> anyhow::Result<Val> {
        self.check_deadline(cx)?;
        use ast::Expr as E;
        match expr {
            E::Literal(literal) => {
                let token = literal
                    .token()
                    .context(trs!("字面量不完整", "The literal is incomplete"))?;
                Ok(match eval::literal(&token).map_err(anyhow::Error::msg)? {
                    Lit::Value(value) => Val::Jdwp(value, None),
                    Lit::Str(text) => Val::Str(text),
                    Lit::Null => Val::Jdwp(null(), None),
                })
            }
            E::ParenExpr(paren) => self.eval(cx, &operand(paren.expr())?),
            E::NameExpr(name) => {
                let name = name.name_ref().context(incomplete())?.text();
                self.eval_name(cx, &name)
            }
            E::ThisExpr(this) => self.eval_this(cx, this.qualifier()),
            E::FieldAccess(access) => self.eval_field_access(cx, access),
            E::MethodCall(call) => self.eval_call(cx, call),
            E::NewExpr(new) => self.eval_new(cx, new),
            E::ArrayCreationExpr(creation) => self.eval_new_array(cx, creation),
            E::ArrayAccess(access) => self.eval_array_access(cx, access),
            E::UnaryExpr(unary) => {
                let op = unary.op_token().map(|t| t.kind()).context(incomplete())?;
                if matches!(op, SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS) {
                    if cx.fragment.is_some() {
                        return self.eval_increment(cx, unary.operand(), op, false);
                    }
                    bail!(trs!(
                        "不支持自增自减",
                        "Increment and decrement are not supported"
                    ));
                }
                let expression = operand(unary.operand())?;
                let value = self.eval(cx, &expression)?;
                check_unboxing(&value, &expression)?;
                let value = self.primitive(cx, &value)?.with_context(|| {
                    tr!(
                        "运算符 `{}` 只能用在基本类型上",
                        "Operator `{}` can only be applied to primitive types",
                        eval::op_text(op)
                    )
                })?;
                Ok(Val::Jdwp(
                    eval::unary(op, value).map_err(anyhow::Error::msg)?,
                    None,
                ))
            }
            E::BinaryExpr(binary) => self.eval_binary(cx, binary),
            E::ConditionalExpr(conditional) => {
                let condition = self.eval(cx, &operand(conditional.condition())?)?;
                let (then, other) = (
                    operand(conditional.then_expr())?,
                    operand(conditional.else_expr())?,
                );
                let chosen = if self.truthy(cx, &condition)? {
                    &then
                } else {
                    &other
                };
                let promotion = eval::conditional_literal_promotion(&then, &other).or_else(|| {
                    let a = self.conditional_numeric_tag(cx, &then)?;
                    let b = self.conditional_numeric_tag(cx, &other)?;
                    eval::conditional_primitive_promotion(&then, a, &other, b)
                });
                let value = self.eval(cx, chosen)?;
                match (promotion, value) {
                    (Some(tag), Val::Jdwp(value, _)) => Ok(Val::Jdwp(
                        eval::convert_primitive(value, tag).map_err(anyhow::Error::msg)?,
                        None,
                    )),
                    (_, value) => Ok(value),
                }
            }
            E::InstanceofExpr(instanceof) => self.eval_instanceof(cx, instanceof),
            E::CastExpr(cast) => self.eval_cast(cx, cast),
            E::ClassLiteral(literal) => self.eval_class_literal(cx, literal),
            E::PostfixExpr(postfix) if cx.fragment.is_some() => {
                let op = postfix.op_token().map(|t| t.kind()).context(incomplete())?;
                self.eval_increment(cx, postfix.operand(), op, true)
            }
            E::AssignExpr(assignment) if cx.fragment.is_some() => {
                self.eval_assignment(cx, assignment)
            }
            E::PostfixExpr(_) => bail!(trs!(
                "不支持自增自减",
                "Increment and decrement are not supported"
            )),
            E::AssignExpr(_) => bail!(trs!(
                "不支持赋值（修改变量请在变量视图里改）",
                "Assignment is not supported (change variables in the Variables view)"
            )),
            E::LambdaExpr(_) | E::MethodRef(_) => bail!(trs!(
                "不支持 lambda 和方法引用",
                "Lambdas and method references are not supported"
            )),
            E::SwitchExpr(_) => bail!(trs!(
                "不支持 switch 表达式",
                "Switch expressions are not supported"
            )),
            other => bail!(tr!(
                "不支持的表达式 `{}`",
                "Unsupported expression `{}`",
                other.syntax().text()
            )),
        }
    }

    // ---------------------------------------------------------------
    // 名字、字段、数组
    // ---------------------------------------------------------------

    /// 名字依次在片段的局部变量、栈帧的局部变量、`this` 和外层实例的字段、当前类的静态字段里找，
    /// 然后当作类型名。
    pub(crate) fn eval_name(&mut self, cx: &mut Cx, name: &str) -> anyhow::Result<Val> {
        if let Some(value) = cx.fragment.as_ref().and_then(|f| f.read(name)) {
            return value;
        }
        if let Some(place) = self.name_place(cx, name)? {
            return self.read_place(cx, &place);
        }
        match self.resolve_simple_type(cx, name)? {
            Some((class, signature)) => Ok(Val::Type { class, signature }),
            None => Ok(Val::Package(name.to_owned())),
        }
    }

    /// Obtain a definite numeric primitive static type without evaluating
    /// the branch. Literals, explicit primitive casts, primitive stack-frame
    /// local metadata and pure primitive constant expressions are sufficient
    /// for the conditional rules. Boxed types, unknown field/method results
    /// and fragment-local shadowing stay conservative.
    fn conditional_numeric_tag(&self, cx: &Cx, expr: &ast::Expr) -> Option<u8> {
        let tag = match expr {
            ast::Expr::Literal(literal) => match literal.token()?.kind() {
                SyntaxKind::CHAR_LITERAL => b'C',
                SyntaxKind::INT_LITERAL => b'I',
                SyntaxKind::LONG_LITERAL => b'J',
                SyntaxKind::FLOAT_LITERAL => b'F',
                SyntaxKind::DOUBLE_LITERAL => b'D',
                _ => return None,
            },
            ast::Expr::ParenExpr(paren) => self.conditional_numeric_tag(cx, &paren.expr()?)?,
            ast::Expr::UnaryExpr(unary) => {
                let op = unary.op_token()?.kind();
                if !matches!(op, SyntaxKind::PLUS | SyntaxKind::MINUS | SyntaxKind::TILDE) {
                    return None;
                }
                let tag = self.conditional_numeric_tag(cx, &unary.operand()?)?;
                if matches!(tag, b'B' | b'S' | b'C') {
                    b'I' // Unary numeric promotion.
                } else if op == SyntaxKind::TILDE && matches!(tag, b'F' | b'D') {
                    return None;
                } else {
                    tag
                }
            }
            ast::Expr::CastExpr(cast) => eval::numeric_cast_tag(&cast.ty()?)?,
            ast::Expr::BinaryExpr(_) => {
                eval::primitive_tag(&eval::conditional_primitive_constant(expr)?)?
            }
            ast::Expr::NameExpr(name) if cx.fragment.is_none() => {
                let name = name.name_ref()?.text();
                let locals = self.visible_locals(&cx.vm, &cx.frame).ok().flatten()?;
                let local = locals
                    .iter()
                    .rev()
                    .find(|local| local.name == name.as_str())?;
                let [tag] = local.signature.as_bytes() else {
                    return None;
                };
                *tag
            }
            _ => return None,
        };
        matches!(tag, b'B' | b'S' | b'C' | b'I' | b'J' | b'F' | b'D').then_some(tag)
    }

    /// 名字指的局部变量或字段。
    fn name_place(&mut self, cx: &Cx, name: &str) -> anyhow::Result<Option<Place>> {
        let vm = cx.vm.clone();
        let frame = cx.frame;
        let place = |(declaring, field), object| {
            anyhow::ensure!(frame.location.method != 0, obsolete_name(name));
            Ok(Some(Place::Field {
                declaring,
                field,
                object,
            }))
        };
        if let Some(vars) = self.visible_locals(&vm, &frame)? {
            if let Some(var) = vars.iter().rev().find(|v| v.name == name) {
                return Ok(Some(Place::Local {
                    slot: var.slot,
                    signature: var.signature.clone(),
                }));
            }
        }
        let this = vm.this_object(frame.thread, frame.frame)?;
        let mut objects = Vec::new();
        if let Some(this) = this.object_id() {
            objects.push(this);
            objects.extend(outer_instances(&vm, this));
        }
        let lexical = enclosing_classes(&vm, frame.location.class);
        // 先按词法作用域找：从包着当前代码的那个类开始，字段不按运行时类型分派
        for &object in &objects {
            let chain = vm.class_chain(vm.object_type(object)?)?;
            if let Some(&class) = lexical.iter().find(|c| chain.contains(c)) {
                if let Some(found) = find_field(&vm, class, name)? {
                    return place(found, object);
                }
            }
        }
        for &class in &lexical {
            if let Some(found) = find_field(&vm, class, name)? {
                if found.1.is_static() {
                    return place(found, 0);
                }
            }
        }
        // 词法上都找不到，才退回对象的运行时类型：子类才有的字段在监视里仍然读得到
        for &object in &objects {
            if let Some(found) = find_field(&vm, vm.object_type(object)?, name)? {
                return place(found, object);
            }
        }
        Ok(None)
    }

    fn read_place(&self, cx: &Cx, place: &Place) -> anyhow::Result<Val> {
        let vm = &cx.vm;
        match place {
            Place::Local { slot, signature } => {
                let values = vm.frame_values(
                    cx.frame.thread,
                    cx.frame.frame,
                    &[(*slot, signature.as_bytes()[0])],
                )?;
                let value = *values.first().context(trs!(
                    "JVM 没有返回变量值",
                    "The JVM returned no variable value"
                ))?;
                Ok(Val::Jdwp(value, Some(signature.clone())))
            }
            Place::Field {
                declaring,
                field,
                object,
            } => field_value(vm, *declaring, field.clone(), *object),
            Place::Element {
                array,
                index,
                declared,
                ..
            } => {
                let value = *vm.array_values(*array, *index, 1)?.first().context(trs!(
                    "JVM 没有返回数组元素",
                    "The JVM returned no array element"
                ))?;
                Ok(Val::Jdwp(value, Some(declared.clone())))
            }
        }
    }

    /// `目标 = 值`：写回程序的局部变量、字段或数组元素，结果是写入后的值。
    /// 目标里的子表达式先求值，而且只求值一次（JLS 15.26.1）。
    pub(crate) fn assign_in_program(
        &mut self,
        cx: &mut Cx,
        assignment: &ast::AssignExpr,
    ) -> anyhow::Result<Val> {
        let mut target = operand(assignment.lhs())?;
        while let ast::Expr::ParenExpr(paren) = &target {
            target = operand(paren.expr())?;
        }
        let place = match &target {
            ast::Expr::NameExpr(name) => {
                let name = name.name_ref().context(incomplete())?.text();
                Some(
                    self.name_place(cx, &name)?
                        .with_context(|| unknown_name(&name))?,
                )
            }
            ast::Expr::FieldAccess(access) => {
                // Resolving the final assignment target is not an active use
                // of its declaring class. Other receiver subexpressions are
                // evaluated normally (a field read or method invocation can
                // still initialize its own declaring class).
                match self
                    .with_passive_type_lookup(cx, |this, cx| this.field_access(cx, access, true))?
                {
                    Access::Place(place) => Some(place),
                    Access::Val(_) => None,
                }
            }
            ast::Expr::ArrayAccess(access) => Some(self.element_place(cx, access, true)?),
            _ => None,
        }
        .with_context(|| {
            tr!(
                "不能给 `{}` 赋值",
                "Cannot assign a value to `{}`",
                target.syntax().text()
            )
        })?;
        if let Place::Field { field, .. } = &place {
            anyhow::ensure!(
                !field.is_final(),
                tr!(
                    "不能给 final 字段 `{}` 赋值",
                    "Cannot assign a value to the final field `{}`",
                    field.name
                )
            );
        }
        let rhs = operand(assignment.rhs())?;
        let value = self.eval_value(cx, &rhs)?;
        let constant = is_constant(cx, &rhs);
        let signature = match &place {
            Place::Local { signature, .. } => signature,
            Place::Field { field, .. } => &field.signature,
            Place::Element { declared, .. } => declared,
        };
        let value = self.convert_for_assignment(cx, value, signature, constant)?;
        // 求值和装箱会调用方法，栈帧 ID 随之更换：这里才取 `cx.frame`
        match &place {
            Place::Local { slot, .. } => {
                cx.vm
                    .set_frame_value(cx.frame.thread, cx.frame.frame, *slot, &value)?
            }
            Place::Field {
                declaring, field, ..
            } if field.is_static() => {
                // JLS 12.4.1 / 15.26.1: the write, not target resolution,
                // initializes the declaring class, after RHS evaluation and
                // assignment conversion. JDWP's SetValues does not do so.
                self.initialize_if_needed(cx, *declaring)?;
                cx.vm.set_static_value(*declaring, field.id, &value)?;
            }
            Place::Field { field, object, .. } => {
                // Simple assignment evaluates and converts the RHS before
                // the null check of the final instance-field receiver.
                if *object == 0 {
                    let ast::Expr::FieldAccess(access) = &target else {
                        bail!(incomplete());
                    };
                    bail!(null_pointer(operand(access.receiver())?.syntax().text()));
                }
                cx.vm.set_object_value(*object, field.id, &value)?
            }
            Place::Element {
                array,
                index,
                declared,
                runtime,
            } => {
                // JLS 15.26.1: RHS conversion precedes null/bounds checks;
                // a covariant reference array's store check comes last.
                if *array == 0 {
                    let ast::Expr::ArrayAccess(access) = &target else {
                        bail!(incomplete());
                    };
                    bail!(null_pointer(operand(access.array())?.syntax().text()));
                }
                check_array_bounds(&cx.vm, *array, *index)?;
                if let Some(id) = value.object_id().filter(|_| runtime != declared) {
                    let class = cx.vm.object_type(id)?;
                    let signature = cx.vm.class_signature(class)?;
                    anyhow::ensure!(
                        is_subtype(&cx.vm, class, &signature, runtime)?,
                        tr!(
                            "java.lang.ArrayStoreException: {} 不能存入 {} 数组",
                            "java.lang.ArrayStoreException: {} cannot be stored in an array of {}",
                            signature_to_type_name(&signature),
                            signature_to_type_name(runtime)
                        )
                    );
                }
                cx.vm.set_array_value(*array, *index, &value)?;
            }
        }
        self.read_place(cx, &place)
    }

    /// An explicit REPL compound write is supported only for a primitive
    /// frame local. In particular, do not evaluate an object/array receiver
    /// or a boxed/String left operand, whose read/conversion order differs.
    pub(crate) fn compound_assign_local(
        &mut self,
        cx: &mut Cx,
        assignment: &ast::AssignExpr,
        op: SyntaxKind,
    ) -> anyhow::Result<Val> {
        let lhs = operand(assignment.lhs())?;
        let unsupported = || {
            trs!(
                "复合赋值只支持基本类型的栈帧局部变量",
                "Compound assignment is supported only for primitive frame locals"
            )
        };
        let name = variable_name(&lhs).with_context(unsupported)?;
        let locals = self
            .visible_locals(&cx.vm, &cx.frame)?
            .with_context(unsupported)?;
        let local = locals
            .iter()
            .rev()
            .find(|local| local.name == name)
            .with_context(unsupported)?;
        anyhow::ensure!(is_primitive_signature(&local.signature), unsupported());
        let target = local.signature.as_bytes()[0];
        let bit = matches!(op, SyntaxKind::AMP | SyntaxKind::PIPE | SyntaxKind::CARET);
        let shift = matches!(op, SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR);
        // Impossible from the known left type alone: reject before RHS
        // effects, rather than running a Java-invalid operation.
        anyhow::ensure!(
            (target != b'Z' || bit) && (!matches!(target, b'F' | b'D') || !(bit || shift)),
            trs!(
                "运算符与局部变量类型不兼容",
                "Operator is incompatible with the local type"
            )
        );
        let rhs = operand(assignment.rhs())?;
        // The evaluator's conditional promotion handles definite numeric
        // int/long/float/double branches. Do not silently guess a mixed
        // or target-dependent conditional's result type in a program write.
        for conditional in rhs
            .syntax()
            .descendants()
            .filter_map(ast::ConditionalExpr::cast)
        {
            anyhow::ensure!(
                conditional
                    .then_expr()
                    .is_some_and(|expr| self.conditional_numeric_tag(cx, &expr).is_some())
                    && conditional
                        .else_expr()
                        .is_some_and(|expr| self.conditional_numeric_tag(cx, &expr).is_some()),
                trs!(
                    "无法确定条件表达式的类型",
                    "Cannot determine the conditional expression type"
                )
            );
        }
        let place = Place::Local {
            slot: local.slot,
            signature: local.signature.clone(),
        };
        let Val::Jdwp(left, _) = self.read_place(cx, &place)? else {
            bail!(incomplete())
        };
        anyhow::ensure!(eval::primitive_tag(&left) == Some(target), incomplete());
        // JLS 15.26.2: remember the old value, evaluate RHS once, then
        // binary promotion followed by a narrowing conversion back.
        let right = self.eval_value(cx, &rhs)?;
        let right_tag = match &right {
            Val::Jdwp(value, None) => eval::primitive_tag(value),
            Val::Jdwp(_, Some(signature)) if is_primitive_signature(signature) => {
                Some(signature.as_bytes()[0])
            }
            Val::Jdwp(_, Some(signature)) => eval::unboxed_tag(signature),
            _ => None,
        }
        .context(trs!(
            "右侧操作数必须有基本类型或包装类型",
            "Right operand must have a primitive or wrapper type"
        ))?;
        check_unboxing(&right, &rhs)?;
        let right = self.primitive(cx, &right)?.context(incomplete())?;
        anyhow::ensure!(eval::primitive_tag(&right) == Some(right_tag), incomplete());
        let result = eval::binary(op, left, right).map_err(anyhow::Error::msg)?;
        let value = eval::convert_primitive(result, target).map_err(anyhow::Error::msg)?;
        // A RHS call may have refreshed frame IDs; use the current frame
        // but the slot and signature captured before evaluating the RHS.
        cx.vm
            .set_frame_value(cx.frame.thread, cx.frame.frame, local.slot, &value)?;
        Ok(Val::Jdwp(value, Some(local.signature.clone())))
    }

    /// `this` 或 `Outer.this`。
    fn eval_this(&mut self, cx: &mut Cx, qualifier: Option<ast::Expr>) -> anyhow::Result<Val> {
        let vm = cx.vm.clone();
        let this = vm.this_object(cx.frame.thread, cx.frame.frame)?;
        let this = this.object_id().context(trs!(
            "静态方法里没有 this",
            "There is no `this` in a static method"
        ))?;
        let Some(qualifier) = qualifier else {
            // `this` 的静态类型是当前方法所在的类，不是对象的运行时类型
            return Ok(Val::Jdwp(
                Value::Object {
                    tag: tag::OBJECT,
                    id: this,
                },
                Some(vm.class_signature(cx.frame.location.class)?),
            ));
        };
        let Val::Type { signature, .. } = self.eval(cx, &qualifier)? else {
            bail!(tr!(
                "`{}.this` 里的限定符不是类型",
                "The qualifier of `{}.this` is not a type",
                qualifier.syntax().text()
            ));
        };
        let mut objects = vec![this];
        objects.extend(outer_instances(&vm, this));
        for object in objects {
            let class = vm.object_type(object)?;
            if vm.class_signature(class)? == signature {
                return Ok(Val::Jdwp(
                    Value::Object {
                        tag: tag::OBJECT,
                        id: object,
                    },
                    Some(signature),
                ));
            }
        }
        bail!(tr!(
            "找不到外层实例 `{}.this`",
            "Cannot find the enclosing instance `{}.this`",
            signature_to_type_name(&signature)
        ))
    }

    /// 表达式的静态类型（签名）对应的类。同名的类可以由不同的 ClassLoader 各载入一份，只按签名
    /// 找会选错：对象不是 null 时从对象自己的类层次（含接口）里找；是 null 时只在这个类已经载入、
    /// 同名的类又只有一份时才认。
    fn declared_class(
        &mut self,
        cx: &mut Cx,
        object: u64,
        signature: &str,
    ) -> anyhow::Result<Option<u64>> {
        let vm = cx.vm.clone();
        if object != 0 {
            let mut types = vm.class_chain(vm.object_type(object)?)?;
            let mut i = 0;
            while i < types.len() {
                if vm.class_signature(types[i])? == signature {
                    return Ok(Some(types[i]));
                }
                for &interface in vm.interfaces(types[i])?.iter() {
                    if !types.contains(&interface) {
                        types.push(interface);
                    }
                }
                i += 1;
            }
        }
        // 接收者是 null：只能按签名找。没载入过（不为了读字段去载入、初始化它，Java 里 `f.x` 不会）
        // 或者同名的类不止一份时认不出是哪一份，不猜（按报错处理）
        match vm.classes_by_signature(signature)?.as_slice() {
            [(_, class, _)] => Ok(Some(*class)),
            _ => Ok(None),
        }
    }

    /// A cast written by the user constrains method lookup; ordinary watches
    /// without a cast keep their runtime-type lookup for erased source types.
    fn cast_receiver_signature(
        &mut self,
        cx: &mut Cx,
        expr: &ast::Expr,
        receiver: &Val,
    ) -> anyhow::Result<Option<String>> {
        let mut expression = match expr {
            ast::Expr::CastExpr(_) | ast::Expr::ParenExpr(_) => expr.clone(),
            _ => return Ok(None),
        };
        while let ast::Expr::ParenExpr(paren) = expression {
            expression = operand(paren.expr())?;
        }
        let ast::Expr::CastExpr(cast) = expression else {
            return Ok(None);
        };
        let signature = match receiver {
            Val::Jdwp(_, Some(signature)) => signature.clone(),
            // Synthetic strings retain only their text after a cast. Resolve
            // its type passively; never evaluate the operand a second time.
            Val::Str(_) => {
                let ty = cast.ty().context(incomplete())?;
                self.with_passive_type_lookup(cx, |this, cx| this.resolve_type(cx, &ty))?
            }
            _ => return Ok(None),
        };
        Ok((signature.starts_with('L') || signature.starts_with('[')).then_some(signature))
    }

    fn receiver_lookup_class(
        &mut self,
        cx: &mut Cx,
        object: u64,
        cast: Option<&str>,
    ) -> anyhow::Result<u64> {
        let Some(signature) = cast else {
            return cx.vm.object_type(object);
        };
        if signature.starts_with('[') {
            return loaded_class(&cx.vm, OBJECT)?.context(trs!(
                "找不到 java.lang.Object",
                "Cannot find java.lang.Object"
            ));
        }
        self.declared_class(cx, object, signature)?
            .with_context(|| {
                tr!(
                    "找不到接收者的声明类型 `{}`",
                    "Cannot find the declared receiver type `{}`",
                    signature_to_type_name(signature)
                )
            })
    }

    fn eval_field_access(&mut self, cx: &mut Cx, access: &ast::FieldAccess) -> anyhow::Result<Val> {
        match self.field_access(cx, access, false)? {
            Access::Place(place) => self.read_place(cx, &place),
            Access::Val(val) => Ok(val),
        }
    }

    /// Prove the named lexical enclosing receiver without invoking code in
    /// the debuggee. Require a direct JDWP nested-type identity and a unique
    /// synthetic outer reference at each hop, not just a binary-name prefix.
    fn qualified_super_field_receiver(
        &mut self,
        cx: &mut Cx,
        mut object: u64,
        qualifier: &ast::Expr,
    ) -> anyhow::Result<(u64, u64)> {
        fn name_path(expr: &ast::Expr, out: &mut Vec<String>) -> Option<()> {
            match expr {
                ast::Expr::NameExpr(name) => out.push(name.name_ref()?.text().to_string()),
                ast::Expr::FieldAccess(field) => {
                    name_path(&field.receiver()?, out)?;
                    out.push(field.name_ref()?.text().to_string());
                }
                _ => return None,
            }
            Some(())
        }
        let unsupported = || {
            trs!(
                "找不到可验证的限定 super 字段接收者",
                "Cannot prove the enclosing receiver of qualified super field access"
            )
        };
        let mut segments = Vec::new();
        name_path(qualifier, &mut segments).with_context(unsupported)?;
        let (first, rest) = segments.split_first().context(incomplete())?;
        let vm = cx.vm.clone();
        let previous = std::mem::replace(&mut cx.allow_invoke, false);
        let resolved = self.resolve_simple_type_in_scope(cx, first, false);
        cx.allow_invoke = previous;
        let resolved = match resolved? {
            Some(found) if rest.is_empty() => Some(found),
            Some((_, signature)) => self.loaded_class_by_name(
                &vm,
                &format!(
                    "{}{}{}",
                    signature_to_type_name(&signature),
                    '$',
                    rest.join("$")
                ),
            )?,
            None if !rest.is_empty() => self.loaded_class_by_name(&vm, &segments.join("."))?,
            None => None,
        };
        let (target, _) = resolved.context(unsupported())?;
        anyhow::ensure!(!vm.is_interface(target)?, unsupported());
        let mut lexical = cx.frame.location.class;
        for _ in 0..16 {
            if lexical == target {
                return Ok((lexical, object));
            }
            let signature = vm.class_signature(lexical)?;
            let (outer_name, member_name) = signature
                .strip_suffix(';')
                .and_then(|name| name.rsplit_once('$'))
                .context(unsupported())?;
            anyhow::ensure!(
                !member_name.is_empty() && !member_name.starts_with(|ch: char| ch.is_ascii_digit()),
                unsupported()
            );
            let outer_signature = format!("{outer_name};");
            let loader = vm.class_loader(lexical)?;
            let mut outer = None;
            for (_, candidate, status) in vm.classes_by_signature(&outer_signature)? {
                if status & jdwp::CLASS_STATUS_PREPARED != 0
                    && vm.class_loader(candidate)? == loader
                    && vm.is_directly_nested_type(candidate, lexical)?
                {
                    anyhow::ensure!(outer.replace(candidate).is_none(), unsupported());
                }
            }
            let outer = outer.context(unsupported())?;
            let fields = vm.fields(lexical)?;
            let mut references = fields.iter().filter(|field| {
                field.name.starts_with("this$")
                    && field.is_synthetic()
                    && field.is_final()
                    && !field.is_static()
                    && field.signature == outer_signature
            });
            let field = references.next().context(unsupported())?;
            anyhow::ensure!(references.next().is_none(), unsupported());
            let values = vm.object_values(object, &[field.id])?;
            object = values
                .first()
                .and_then(Value::object_id)
                .context(unsupported())?;
            anyhow::ensure!(
                has_supertype_id(&vm, vm.object_type(object)?, outer)?,
                unsupported()
            );
            lexical = outer;
        }
        bail!(unsupported())
    }

    /// Resolve a super field strictly in the lexical
    /// superclass chain and inherited interfaces. A nearer class declaration
    /// hides interface fields; a more distant class declaration competing
    /// with an interface candidate is uncertain. Only a unique, already
    /// initialized interface field may be read without executing target code.
    /// Return the same lexical place for reads and explicit logpoint writes.
    fn super_field_place(
        &mut self,
        cx: &mut Cx,
        name: &str,
        qualifier: Option<ast::Expr>,
    ) -> anyhow::Result<Place> {
        let vm = cx.vm.clone();
        let this = vm
            .this_object(cx.frame.thread, cx.frame.frame)?
            .object_id()
            .context(trs!(
                "静态方法里没有 super",
                "There is no super in a static method"
            ))?;
        let (lexical, this) = match qualifier {
            Some(qualifier) => self.qualified_super_field_receiver(cx, this, &qualifier)?,
            None => (cx.frame.location.class, this),
        };
        let superclass = vm.superclass(lexical)?.context(trs!(
            "当前类没有父类",
            "The current class has no superclass"
        ))?;
        let chain = vm.class_chain(superclass)?;
        let unsupported_interface = || {
            trs!(
                "不支持解析 super 的接口字段",
                "Super field lookup with an interface candidate is not supported"
            )
        };
        let mut interfaces_seen = HashSet::new();
        let mut interface_field: Option<(u64, FieldInfo)> = None;
        for (i, &class) in chain.iter().enumerate() {
            let fields = vm.fields(class)?;
            let mut matches = fields.iter().filter(|field| field.name == name);
            if let Some(field) = matches.next() {
                // An interface inherited by a nearer superclass can compete
                // with this more distant class declaration. Keep rejecting
                // such cases instead of guessing a winner.
                anyhow::ensure!(interface_field.is_none(), unsupported_interface());
                anyhow::ensure!(
                    matches.next().is_none() && !field.is_synthetic(),
                    trs!("super 字段不明确", "Ambiguous super field")
                );
                anyhow::ensure!(
                    !field.is_private(),
                    trs!(
                        "不支持访问 private super 字段",
                        "Private super field access is not supported"
                    )
                );
                if field.is_package_private() {
                    // Do not walk a package-private candidate through a
                    // class outside its runtime package. Same binary
                    // package names in different loaders are not enough.
                    let lexical_signature = vm.class_signature(lexical)?;
                    let lexical_package = lexical_signature.rsplit_once('/').map(|(pkg, _)| pkg);
                    let lexical_loader = vm.class_loader(lexical)?;
                    for &ancestor in &chain[..=i] {
                        let signature = vm.class_signature(ancestor)?;
                        anyhow::ensure!(
                            signature.rsplit_once('/').map(|(pkg, _)| pkg) == lexical_package
                                && vm.class_loader(ancestor)? == lexical_loader,
                            trs!(
                                "super 字段不在同一包中",
                                "Package-private super field is not accessible"
                            )
                        );
                    }
                }
                // The instance already exists. Reading the field through
                // JDWP needs no method call or extra class initialization.
                return Ok(Place::Field {
                    declaring: class,
                    field: field.clone(),
                    object: this,
                });
            }
            // A declaration in an interface hides same-named declarations
            // inherited by that interface. Deduplicate by loaded identity so
            // a diamond reaching the same actual declaration is still unique.
            // Distinct candidates across paths remain conservatively ambiguous.
            let mut interfaces = vm.interfaces(class)?.as_ref().clone();
            while let Some(interface) = interfaces.pop() {
                if !interfaces_seen.insert(interface) {
                    continue;
                }
                let fields = vm.fields(interface)?;
                let mut matches = fields.iter().filter(|field| field.name == name);
                if let Some(field) = matches.next() {
                    anyhow::ensure!(
                        matches.next().is_none()
                            && field.is_public()
                            && field.is_static()
                            && field.is_final()
                            && !field.is_synthetic()
                            && interface_field.is_none(),
                        unsupported_interface()
                    );
                    interface_field = Some((interface, field.clone()));
                } else {
                    interfaces.extend(vm.interfaces(interface)?.iter().copied());
                }
            }
        }
        if let Some((declaring, field)) = interface_field {
            // Reading an uninitialized interface through JDWP may return a
            // default value rather than its Java value. Do not initialize it
            // just for inspection, even in a watch or logpoint.
            anyhow::ensure!(vm.is_initialized(declaring)?, unsupported_interface());
            // The existing final-field assignment guard still rejects writes
            // before evaluating their RHS.
            return Ok(Place::Field {
                declaring,
                field,
                object: this,
            });
        }
        bail!(tr!(
            "父类没有字段 `{name}`",
            "Superclass has no field `{name}`"
        ))
    }

    fn field_access(
        &mut self,
        cx: &mut Cx,
        access: &ast::FieldAccess,
        defer_null_check: bool,
    ) -> anyhow::Result<Access> {
        let name = access.name_ref().context(incomplete())?.text();
        let receiver_expr = operand(access.receiver())?;
        if let ast::Expr::SuperExpr(receiver) = &receiver_expr {
            // Never fall back to the receiver's runtime class for super.
            anyhow::ensure!(
                !defer_null_check || receiver.qualifier().is_none(),
                trs!(
                    "不支持限定的 super 字段赋值",
                    "Qualified super field assignment is not supported"
                )
            );
            let place = self.super_field_place(cx, &name, receiver.qualifier())?;
            if defer_null_check {
                let Place::Field {
                    declaring, field, ..
                } = &place
                else {
                    unreachable!("super lookup always returns a field");
                };
                // Erasure is sufficient for reading a field value but not
                // for proving assignment compatibility to e.g. Base<T>.value.
                // Query generic metadata only for new reference writes, not
                // the existing hot read path. Final fields are rejected by
                // assign_in_program before evaluating their RHS.
                if !field.is_final() && !is_primitive_signature(&field.signature) {
                    anyhow::ensure!(
                        !cx.vm.field_has_generic_signature(*declaring, field.id)?,
                        trs!(
                            "不支持给泛型 super 字段赋值",
                            "Generic super field assignment is not supported"
                        )
                    );
                }
            }
            return Ok(Access::Place(place));
        }
        let receiver = self.eval(cx, &receiver_expr)?;
        let vm = cx.vm.clone();
        match receiver {
            Val::Package(prefix) => {
                let qualified = format!("{prefix}.{name}");
                Ok(Access::Val(match self.class_by_name(cx, &qualified)? {
                    Some((class, signature)) => Val::Type { class, signature },
                    None => Val::Package(qualified),
                }))
            }
            Val::Type { class, signature } => {
                if let Some((declaring, field)) = find_field(&vm, class, &name)? {
                    anyhow::ensure!(
                        field.is_static(),
                        tr!("`{name}` 不是静态字段", "`{name}` is not a static field")
                    );
                    if !defer_null_check {
                        self.ensure_initialized(cx, declaring)?;
                    }
                    return Ok(Access::Place(Place::Field {
                        declaring,
                        field,
                        object: 0,
                    }));
                }
                let nested = format!("{}${name}", signature_to_type_name(&signature));
                match self.class_by_name(cx, &nested)? {
                    Some((class, signature)) => Ok(Access::Val(Val::Type { class, signature })),
                    None => bail!(tr!(
                        "类型 `{}` 没有静态字段 `{name}`",
                        "Type `{}` has no static field `{name}`",
                        signature_to_type_name(&signature)
                    )),
                }
            }
            Val::Str(_) => bail!(tr!(
                "String 没有可访问的字段 `{name}`",
                "String has no accessible field `{name}`"
            )),
            Val::Jdwp(value, declared) => {
                let Value::Object { id, .. } = value else {
                    bail!(tr!(
                        "`{}` 是基本类型，没有字段 `{name}`",
                        "`{}` is a primitive and has no field `{name}`",
                        receiver_expr.syntax().text()
                    ));
                };
                if id != 0
                    && name == "length"
                    && vm.class_signature(vm.object_type(id)?)?.starts_with('[')
                {
                    return Ok(Access::Val(Val::Jdwp(
                        Value::Int(vm.array_length(id)?),
                        Some("I".to_owned()),
                    )));
                }
                // 字段不按运行时类型分派：先在表达式的静态类型里找，找不到才退回运行时类型
                let mut found = None;
                if let Some(signature) = declared.as_deref().filter(|s| s.starts_with('L')) {
                    if let Some(class) = self.declared_class(cx, id, signature)? {
                        found = find_field(&vm, class, &name)?;
                    }
                }
                if found.is_none() && id != 0 {
                    found = find_field(&vm, vm.object_type(id)?, &name)?;
                }
                let Some((declaring, field)) = found else {
                    if id == 0 {
                        bail!(null_pointer(receiver_expr.syntax().text()));
                    }
                    bail!(tr!(
                        "`{}` 没有字段 `{name}`",
                        "`{}` has no field `{name}`",
                        receiver_expr.syntax().text()
                    ));
                };
                // 静态字段不读接收者，接收者是 null 也合法
                if id == 0 && !field.is_static() && !defer_null_check {
                    bail!(null_pointer(receiver_expr.syntax().text()));
                }
                if field.is_static() && !defer_null_check {
                    self.ensure_initialized(cx, declaring)?;
                }
                Ok(Access::Place(Place::Field {
                    declaring,
                    field,
                    object: id,
                }))
            }
        }
    }

    fn eval_array_access(&mut self, cx: &mut Cx, access: &ast::ArrayAccess) -> anyhow::Result<Val> {
        let place = self.element_place(cx, access, false)?;
        self.read_place(cx, &place)
    }

    fn element_place(
        &mut self,
        cx: &mut Cx,
        access: &ast::ArrayAccess,
        defer_checks: bool,
    ) -> anyhow::Result<Place> {
        let array_expr = operand(access.array())?;
        let array = self.eval(cx, &array_expr)?;
        let index = self.eval(cx, &operand(access.index())?)?;
        let index = match self.primitive(cx, &index)? {
            Some(v @ (Value::Byte(_) | Value::Short(_) | Value::Char(_) | Value::Int(_))) => {
                match eval::convert_primitive(v, b'I') {
                    Ok(Value::Int(i)) => i,
                    _ => bail!(trs!("数组下标不是 int", "The array index is not an int")),
                }
            }
            _ => bail!(trs!("数组下标不是 int", "The array index is not an int")),
        };
        let vm = cx.vm.clone();
        let (id, declared) = match array {
            Val::Jdwp(Value::Object { id: 0, .. }, signature) => {
                // A known array type is enough to perform the assignment
                // conversion even though its value is null.
                if let Some(component) = signature
                    .as_deref()
                    .filter(|_| defer_checks)
                    .and_then(|s| s.strip_prefix('['))
                {
                    return Ok(Place::Element {
                        array: 0,
                        index,
                        declared: component.to_owned(),
                        runtime: component.to_owned(),
                    });
                }
                bail!(null_pointer(array_expr.syntax().text()))
            }
            Val::Jdwp(Value::Object { id, .. }, signature) => (id, signature),
            _ => bail!(tr!(
                "`{}` 不是数组",
                "`{}` is not an array",
                array_expr.syntax().text()
            )),
        };
        let runtime = vm.class_signature(vm.object_type(id)?)?;
        anyhow::ensure!(
            runtime.starts_with('['),
            tr!(
                "`{}` 不是数组",
                "`{}` is not an array",
                array_expr.syntax().text()
            )
        );
        if !defer_checks {
            check_array_bounds(&vm, id, index)?;
        }
        let runtime = runtime[1..].to_owned();
        let declared = declared
            .as_deref()
            .and_then(|s| s.strip_prefix('['))
            .unwrap_or(&runtime)
            .to_owned();
        Ok(Place::Element {
            array: id,
            index,
            declared,
            runtime,
        })
    }

    fn eval_class_literal(
        &mut self,
        cx: &mut Cx,
        literal: &ast::ClassLiteral,
    ) -> anyhow::Result<Val> {
        let signature =
            self.with_passive_type_lookup(cx, |this, cx| match (literal.ty(), literal.expr()) {
                (Some(ty), _) => this.resolve_type(cx, &ty),
                (None, Some(expr)) => match this.eval(cx, &expr)? {
                    Val::Type { signature, .. } => Ok(signature),
                    _ => bail!(tr!(
                        "`{}` 不是类型",
                        "`{}` is not a type",
                        expr.syntax().text()
                    )),
                },
                (None, None) => bail!(incomplete()),
            })?;
        let id = self.class_object_of(cx, &signature)?;
        Ok(Val::Jdwp(
            Value::Object {
                tag: tag::CLASS_OBJECT,
                id,
            },
            Some(CLASS.to_owned()),
        ))
    }

    /// 签名对应的 `java.lang.Class` 对象；基本类型取包装类的 `TYPE` 字段。
    fn class_object_of(&mut self, cx: &mut Cx, signature: &str) -> anyhow::Result<u64> {
        let vm = cx.vm.clone();
        if is_primitive_signature(signature) || signature == "V" {
            let box_signature = if signature == "V" {
                "Ljava/lang/Void;"
            } else {
                eval::box_signature(signature.as_bytes()[0])
                    .context(trs!("未知的基本类型", "Unknown primitive type"))?
            };
            let class = self.class_by_signature(cx, box_signature)?.context(trs!(
                "包装类型还没有加载",
                "The wrapper class is not loaded yet"
            ))?;
            let (declaring, field) = find_field(&vm, class, "TYPE")?.context(trs!(
                "包装类型没有 TYPE 字段",
                "The wrapper class has no TYPE field"
            ))?;
            self.ensure_initialized(cx, declaring)?;
            let value = *vm
                .static_values(declaring, &[field.id])?
                .first()
                .context(no_field_value())?;
            return value
                .object_id()
                .context(trs!("TYPE 字段是 null", "The TYPE field is null"));
        }
        if let Some(class) = self.class_by_signature(cx, signature)? {
            return vm.class_object(class);
        }
        // A not-yet-loaded array class has no JDWP reference type ID.
        // Resolve its binary descriptor without initializing the component.
        if signature.starts_with('[') && cx.allow_invoke {
            let loader = vm.class_loader(cx.frame.location.class)?;
            let binary = signature.replace('/', ".");
            if let Some(invoke) = self.for_name(cx, &binary, false, loader)? {
                return self.invoke(cx, invoke)?.object_id().context(incomplete());
            }
        }
        bail!(tr!(
            "类型 `{}` 还没有加载",
            "Type `{}` is not loaded yet",
            signature_to_type_name(signature)
        ))
    }

    // ---------------------------------------------------------------
    // 运算符
    // ---------------------------------------------------------------

    /// 基本类型的值；包装类型拆箱；别的返回 `None`。
    pub(crate) fn primitive(&mut self, cx: &Cx, val: &Val) -> anyhow::Result<Option<Value>> {
        match val {
            Val::Jdwp(value, _) if eval::primitive_tag(value).is_some() => Ok(Some(*value)),
            Val::Jdwp(Value::Object { id, .. }, _) if *id != 0 => unbox(&cx.vm, *id),
            _ => Ok(None),
        }
    }

    pub(crate) fn is_string(&self, val: &Val) -> bool {
        match val {
            Val::Str(_) => true,
            Val::Jdwp(Value::Object { tag: t, id }, signature) => {
                *t == tag::STRING || (*id == 0 && signature.as_deref() == Some(STRING))
            }
            _ => false,
        }
    }

    fn eval_binary(&mut self, cx: &mut Cx, binary: &ast::BinaryExpr) -> anyhow::Result<Val> {
        let op = binary.op_kind().context(incomplete())?;
        let lhs = operand(binary.lhs())?;
        let rhs = operand(binary.rhs())?;
        if matches!(op, SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE) {
            let left = self.eval(cx, &lhs)?;
            check_unboxing(&left, &lhs)?;
            let left = self.truthy(cx, &left)?;
            let result = if (op == SyntaxKind::AMP_AMP) == left {
                let right = self.eval(cx, &rhs)?;
                check_unboxing(&right, &rhs)?;
                self.truthy(cx, &right)?
            } else {
                left
            };
            return Ok(Val::Jdwp(Value::Boolean(result), None));
        }
        let left = self.eval(cx, &lhs)?;
        // For these operators a wrapper operand must be unboxed. Java
        // performs that conversion before evaluating the right operand.
        // `+` may be string concatenation and equality may compare
        // references: leave those decisions to binary_values.
        if matches!(
            op,
            SyntaxKind::MINUS
                | SyntaxKind::STAR
                | SyntaxKind::SLASH
                | SyntaxKind::PERCENT
                | SyntaxKind::SHL
                | SyntaxKind::SHR
                | SyntaxKind::USHR
                | SyntaxKind::LT
                | SyntaxKind::LT_EQ
                | SyntaxKind::GT
                | SyntaxKind::GT_EQ
                | SyntaxKind::AMP
                | SyntaxKind::PIPE
                | SyntaxKind::CARET
        ) {
            check_unboxing(&left, &lhs)?;
        }
        let right = self.eval(cx, &rhs)?;
        self.binary_values(cx, op, &left, &right, &lhs, &rhs)
    }

    /// 已经求出的两个值的二元运算（短路运算除外）；`lhs`、`rhs` 只用在报错里。
    pub(crate) fn binary_values(
        &mut self,
        cx: &mut Cx,
        op: SyntaxKind,
        left: &Val,
        right: &Val,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
    ) -> anyhow::Result<Val> {
        if op == SyntaxKind::PLUS && (self.is_string(left) || self.is_string(right)) {
            let text = self.string_of(cx, left)? + &self.string_of(cx, right)?;
            return Ok(Val::Str(text));
        }
        if matches!(op, SyntaxKind::EQ_EQ | SyntaxKind::NEQ) {
            if let Some(equal) = self.reference_equality(cx, left, right)? {
                return Ok(Val::Jdwp(
                    Value::Boolean(equal == (op == SyntaxKind::EQ_EQ)),
                    None,
                ));
            }
        }
        let bad = || {
            anyhow::anyhow!(tr!(
                "运算符 `{}` 不能用在 `{}` 和 `{}` 上",
                "Operator `{}` cannot be applied to `{}` and `{}`",
                eval::op_text(op),
                lhs.syntax().text(),
                rhs.syntax().text()
            ))
        };
        // At this point neither string concatenation nor reference equality
        // applies, so an actual typed null wrapper means failed unboxing.
        check_unboxing(left, lhs)?;
        check_unboxing(right, rhs)?;
        let left = self.primitive(cx, left)?.ok_or_else(bad)?;
        let right = self.primitive(cx, right)?.ok_or_else(bad)?;
        Ok(Val::Jdwp(
            eval::binary(op, left, right).map_err(anyhow::Error::msg)?,
            None,
        ))
    }

    /// Live JVM references compare object identity, including strings.
    /// Synthetic debugger string values have no VM identity yet and retain
    /// content comparison. A primitive operand uses primitive comparison.
    fn reference_equality(
        &mut self,
        cx: &mut Cx,
        left: &Val,
        right: &Val,
    ) -> anyhow::Result<Option<bool>> {
        let is_primitive =
            |val: &Val| matches!(val, Val::Jdwp(value, _) if eval::primitive_tag(value).is_some());
        if is_primitive(left) || is_primitive(right) {
            return Ok(None);
        }
        let is_null = |val: &Val| matches!(val, Val::Jdwp(value, _) if value.is_null());
        if is_null(left) || is_null(right) {
            return Ok(Some(is_null(left) && is_null(right)));
        }
        match (left, right) {
            (Val::Jdwp(a, _), Val::Jdwp(b, _)) => Ok(Some(a.object_id() == b.object_id())),
            _ if self.is_string(left) && self.is_string(right) => {
                let a = self.string_of(cx, left)?;
                let b = self.string_of(cx, right)?;
                Ok(Some(a == b))
            }
            _ => Ok(Some(false)),
        }
    }

    /// `String.valueOf(x)`：对象调用 `toString()`（悬停求值时不调用，显示摘要）。
    pub(crate) fn string_of(&mut self, cx: &mut Cx, val: &Val) -> anyhow::Result<String> {
        let vm = cx.vm.clone();
        match val {
            Val::Str(text) => Ok(text.clone()),
            Val::Jdwp(value, _) if eval::primitive_tag(value).is_some() => {
                Ok(eval::primitive_to_string(value))
            }
            Val::Jdwp(Value::Object { id: 0, .. }, _) => Ok("null".to_owned()),
            Val::Jdwp(
                Value::Object {
                    tag: tag::STRING,
                    id,
                },
                _,
            ) => vm.string_value(*id),
            Val::Jdwp(value @ Value::Object { id, .. }, signature) => {
                if !cx.allow_invoke {
                    return Ok(self.describe_value(&vm, value, signature.as_deref()));
                }
                let class = vm.object_type(*id)?;
                let methods = self.methods_named(&vm, class, "toString")?;
                let (declaring, method) = methods
                    .into_iter()
                    .find(|(_, m)| m.signature == "()Ljava/lang/String;" && !m.is_static())
                    .context(trs!("找不到 toString()", "Cannot find toString()"))?;
                let result = self.invoke(
                    cx,
                    Invoke::Instance {
                        object: *id,
                        class: declaring,
                        thread: cx.frame.thread,
                        method: method.id,
                        args: Vec::new(),
                        nonvirtual: false,
                    },
                )?;
                match result.object_id() {
                    Some(text) => vm.string_value(text),
                    None => Ok("null".to_owned()),
                }
            }
            Val::Jdwp(..) => bail!(trs!(
                "void 方法没有返回值",
                "A void method has no return value"
            )),
            Val::Type { signature, .. } => {
                bail!(type_not_value(signature))
            }
            Val::Package(name) => bail!(unknown_name(name)),
        }
    }

    fn eval_instanceof(
        &mut self,
        cx: &mut Cx,
        instanceof: &ast::InstanceofExpr,
    ) -> anyhow::Result<Val> {
        let value = self.eval(cx, &operand(instanceof.expr())?)?;
        let ty = match (instanceof.ty(), instanceof.pattern()) {
            (Some(ty), _) => ty,
            (None, Some(ast::Pattern::TypePattern(pattern))) => {
                pattern.ty().context(incomplete())?
            }
            _ => bail!(trs!("不支持记录模式", "Record patterns are not supported")),
        };
        let signature = self.with_passive_type_lookup(cx, |this, cx| this.resolve_type(cx, &ty))?;
        let vm = cx.vm.clone();
        let result = match value {
            Val::Str(_) => self.signature_is_subtype(cx, STRING, &signature)?,
            Val::Jdwp(Value::Object { id: 0, .. }, _) => false,
            Val::Jdwp(Value::Object { id, .. }, _) => {
                let class = vm.object_type(id)?;
                let runtime = vm.class_signature(class)?;
                is_subtype(&vm, class, &runtime, &signature)?
            }
            _ => bail!(trs!(
                "instanceof 的左边不是对象",
                "The left side of instanceof is not an object"
            )),
        };
        Ok(Val::Jdwp(Value::Boolean(result), None))
    }

    fn eval_cast(&mut self, cx: &mut Cx, cast: &ast::CastExpr) -> anyhow::Result<Val> {
        self.eval_cast_with_type(cx, cast).map(|(value, _)| value)
    }

    fn eval_cast_with_type(
        &mut self,
        cx: &mut Cx,
        cast: &ast::CastExpr,
    ) -> anyhow::Result<(Val, String)> {
        let ty = cast.ty().context(incomplete())?;
        let signature = self.with_passive_type_lookup(cx, |this, cx| this.resolve_type(cx, &ty))?;
        let value = self.eval(cx, &operand(cast.expr())?)?;
        if is_primitive_signature(&signature) {
            let primitive = self.primitive(cx, &value)?.with_context(|| {
                tr!(
                    "不能转换成 {}",
                    "Cannot be converted to {}",
                    signature_to_type_name(&signature)
                )
            })?;
            let converted = eval::convert_primitive(primitive, signature.as_bytes()[0])
                .map_err(anyhow::Error::msg)?;
            return Ok((Val::Jdwp(converted, Some(signature.clone())), signature));
        }
        let vm = cx.vm.clone();
        let value = match value {
            Val::Str(text) => {
                anyhow::ensure!(
                    self.signature_is_subtype(cx, STRING, &signature)?,
                    tr!(
                        "java.lang.ClassCastException: String 不能转换成 {}",
                        "java.lang.ClassCastException: String cannot be cast to {}",
                        signature_to_type_name(&signature)
                    )
                );
                Val::Str(text)
            }
            Val::Jdwp(value, _) if eval::primitive_tag(&value).is_some() => {
                // Casting from a primitive to a reference permits boxing
                // followed by widening reference conversion, not an arbitrary
                // reference cast (or primitive widening followed by boxing).
                let tag = eval::primitive_tag(&value)
                    .context(trs!("不是基本类型", "Not a primitive type"))?;
                let boxed_signature = eval::box_signature(tag)
                    .context(trs!("未知的基本类型", "Unknown primitive type"))?;
                anyhow::ensure!(
                    self.signature_is_subtype(cx, boxed_signature, &signature)?,
                    tr!(
                        "{} 不能转换成 {}",
                        "{} cannot be cast to {}",
                        signature_to_type_name(boxed_signature),
                        signature_to_type_name(&signature)
                    )
                );
                let boxed = self.box_value(cx, value)?;
                Val::Jdwp(boxed, Some(signature.clone()))
            }
            Val::Jdwp(value @ Value::Object { id: 0, .. }, _) => {
                Val::Jdwp(value, Some(signature.clone()))
            }
            Val::Jdwp(value @ Value::Object { id, .. }, _) => {
                let class = vm.object_type(id)?;
                let runtime = vm.class_signature(class)?;
                anyhow::ensure!(
                    is_subtype(&vm, class, &runtime, &signature)?,
                    tr!(
                        "java.lang.ClassCastException: {} 不能转换成 {}",
                        "java.lang.ClassCastException: {} cannot be cast to {}",
                        signature_to_type_name(&runtime),
                        signature_to_type_name(&signature)
                    )
                );
                Val::Jdwp(value, Some(signature.clone()))
            }
            _ => bail!(tr!(
                "`{}` 不是值",
                "`{}` is not a value",
                cast.syntax().text()
            )),
        };
        Ok((value, signature))
    }

    // ---------------------------------------------------------------
    // 类型
    // ---------------------------------------------------------------

    /// Class literals, casts and instanceof may resolve a reference type, but
    /// are not active uses of it (JLS 12.4.1). Restore the lookup mode even if
    /// resolution fails so subsequent active uses keep their normal behavior.
    fn with_passive_type_lookup<T>(
        &mut self,
        cx: &mut Cx,
        resolve: impl FnOnce(&mut Self, &mut Cx) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let previous = std::mem::replace(&mut cx.passive_type_lookup, true);
        let result = resolve(self, cx);
        cx.passive_type_lookup = previous;
        result
    }

    /// 语法里的类型 → 签名。
    pub(crate) fn resolve_type(&mut self, cx: &mut Cx, ty: &ast::Type) -> anyhow::Result<String> {
        match ty {
            ast::Type::PrimitiveType(primitive) => {
                let keyword = primitive.keyword().context(incomplete())?;
                Ok(eval::type_name_to_signature(keyword.text()))
            }
            ast::Type::ArrayType(array) => {
                let element = array.element().context(incomplete())?;
                Ok(format!("[{}", self.resolve_type(cx, &element)?))
            }
            ast::Type::ClassType(class) => {
                let segments: Vec<String> =
                    class.segments().iter().map(|s| s.to_string()).collect();
                let (first, rest) = segments.split_first().context(incomplete())?;
                let found = match self.resolve_simple_type(cx, first)? {
                    Some((_, signature)) if rest.is_empty() => Some(signature),
                    Some((_, signature)) => {
                        let nested =
                            format!("{}${}", signature_to_type_name(&signature), rest.join("$"));
                        self.class_by_name(cx, &nested)?.map(|(_, s)| s)
                    }
                    None => self.class_by_name(cx, &segments.join("."))?.map(|(_, s)| s),
                };
                found.with_context(|| {
                    tr!(
                        "找不到类型 `{}`",
                        "Cannot find type `{}`",
                        segments.join(".")
                    )
                })
            }
            other => bail!(tr!(
                "不支持的类型 `{}`",
                "Unsupported type `{}`",
                other.syntax().text()
            )),
        }
    }

    /// 简单类型名：当前类和外层类（及它们的成员类）、单类型 import、同一个包、按需 import、
    /// `java.lang`；都没有加载时让目标 JVM 按这个顺序加载，最后在已加载的类里按简单名找。
    fn resolve_simple_type(
        &mut self,
        cx: &mut Cx,
        name: &str,
    ) -> anyhow::Result<Option<(u64, String)>> {
        self.resolve_simple_type_in_scope(cx, name, true)
    }

    fn resolve_simple_type_in_scope(
        &mut self,
        cx: &mut Cx,
        name: &str,
        global_fallback: bool,
    ) -> anyhow::Result<Option<(u64, String)>> {
        let vm = cx.vm.clone();
        let current = vm.class_name(cx.frame.location.class)?;
        let (package, binary) = match current.rfind('.') {
            Some(i) => (&current[..i], &current[i + 1..]),
            None => ("", current.as_str()),
        };
        let qualify = |simple: &str| {
            if package.is_empty() {
                simple.to_owned()
            } else {
                format!("{package}.{simple}")
            }
        };
        let mut candidates: Vec<String> = Vec::new();
        let mut nest = binary;
        loop {
            if nest.rsplit('$').next() == Some(name) {
                candidates.push(qualify(nest));
            }
            candidates.push(qualify(&format!("{nest}${name}")));
            match nest.rfind('$') {
                Some(i) => nest = &nest[..i],
                None => break,
            }
        }
        let imports = self.imports(cx);
        candidates.extend(
            imports
                .single
                .iter()
                .filter(|single| single.rsplit('.').next() == Some(name))
                .cloned(),
        );
        candidates.push(qualify(name));
        candidates.extend(imports.on_demand.iter().map(|p| format!("{p}.{name}")));
        candidates.push(format!("java.lang.{name}"));

        for candidate in &candidates {
            if let Some(found) = self.loaded_class_by_name(&vm, candidate)? {
                return Ok(Some(found));
            }
        }
        // 只在像类名（首字母大写）时才让 JVM 加载，免得把包名逐个试一遍
        if cx.allow_invoke && name.starts_with(char::is_uppercase) {
            for candidate in &candidates {
                if let Some(found) = self.load_class(cx, candidate)? {
                    return Ok(Some(found));
                }
            }
        }
        // 最后在所有已加载的类里按简单名找（要列出全部类，只对像类名的名字做）
        if !global_fallback || !name.starts_with(char::is_uppercase) {
            return Ok(None);
        }
        let suffixes = [format!("/{name};"), format!("${name};")];
        let found = vm
            .all_classes()?
            .into_iter()
            .find(|(_, signature, status)| {
                status & jdwp::CLASS_STATUS_PREPARED != 0
                    && (suffixes.iter().any(|s| signature.ends_with(s.as_str()))
                        || *signature == format!("L{name};"))
            });
        Ok(found.map(|(id, signature, _)| (id, signature)))
    }

    /// 限定名（成员类可以用 `.` 也可以用 `$` 分隔）对应的类，没有加载时让 JVM 加载。
    pub(crate) fn class_by_name(
        &mut self,
        cx: &mut Cx,
        name: &str,
    ) -> anyhow::Result<Option<(u64, String)>> {
        let vm = cx.vm.clone();
        if let Some(found) = self.loaded_class_by_name(&vm, name)? {
            return Ok(Some(found));
        }
        let last = name.rsplit(['.', '$']).next().unwrap_or(name);
        if cx.allow_invoke && last.starts_with(char::is_uppercase) {
            return self.load_class(cx, name);
        }
        Ok(None)
    }

    /// 已加载的类：限定名里的点从右往左依次当作成员类的 `$` 试。
    fn loaded_class_by_name(&self, vm: &Vm, name: &str) -> anyhow::Result<Option<(u64, String)>> {
        for binary in binary_name_variants(name) {
            let signature = format!("L{};", binary.replace('.', "/"));
            if let Some(class) = loaded_class(vm, &signature)? {
                return Ok(Some((class, signature)));
            }
        }
        Ok(None)
    }

    /// 用当前类的类加载器 `Class.forName` 加载。
    fn load_class(&mut self, cx: &mut Cx, name: &str) -> anyhow::Result<Option<(u64, String)>> {
        self.ensure_abort_exception(cx);
        let vm = cx.vm.clone();
        let loader = vm.class_loader(cx.frame.location.class)?;
        // 片段里提到类型不初始化它（JLS 12.4.1）
        let initialize = cx.fragment.is_none() && !cx.passive_type_lookup;
        for binary in binary_name_variants(name) {
            let Some(invoke) = self.for_name(cx, &binary, initialize, loader)? else {
                return Ok(None);
            };
            let result = self.raw_invoke(cx, &invoke)?;
            if let (Value::Object { id, .. }, 0) = result {
                if id != 0 {
                    let class = vm.reflected_type(id)?;
                    if !initialize {
                        self.link_class(cx, id)?;
                        self.uninitialized.insert(class);
                    }
                    let signature = vm.class_signature(class)?;
                    return Ok(Some((class, signature)));
                }
            }
        }
        Ok(None)
    }

    /// `Class.forName(name, initialize, loader)`。
    fn for_name(
        &mut self,
        cx: &Cx,
        name: &str,
        initialize: bool,
        loader: u64,
    ) -> anyhow::Result<Option<Invoke>> {
        let vm = &cx.vm;
        let Some(class) = loaded_class(vm, CLASS)? else {
            return Ok(None);
        };
        let Some(method) = vm
            .methods(class)?
            .iter()
            .find(|m| {
                m.name == "forName"
                    && m.signature
                        == "(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;"
            })
            .map(|m| m.id)
        else {
            return Ok(None);
        };
        Ok(Some(Invoke::Static {
            class,
            interface: false,
            thread: cx.frame.thread,
            method,
            args: vec![
                self.new_string(cx, name)?,
                Value::Boolean(initialize),
                Value::Object {
                    tag: tag::CLASS_LOADER,
                    id: loader,
                },
            ],
        }))
    }

    /// 没有连接的类 JDWP 查不了成员和接口；反射取字段会连接它，但不初始化。
    pub(crate) fn link_class(&mut self, cx: &mut Cx, class_object: u64) -> anyhow::Result<()> {
        let class = loaded_class(&cx.vm, CLASS)?.context(incomplete())?;
        let method = cx
            .vm
            .methods(class)?
            .iter()
            .find(|m| {
                m.name == "getDeclaredFields" && m.signature == "()[Ljava/lang/reflect/Field;"
            })
            .context(incomplete())?
            .id;
        let invoke = Invoke::Instance {
            object: class_object,
            class,
            thread: cx.frame.thread,
            method,
            args: Vec::new(),
            nonvirtual: false,
        };
        self.raw_invoke(cx, &invoke).map(drop)
    }

    /// JDWP 读静态字段不会初始化类，读到的是默认值：片段里读之前、以及读片段加载的类之前先初始化。
    fn ensure_initialized(&mut self, cx: &mut Cx, class: u64) -> anyhow::Result<()> {
        if cx.fragment.is_none() && !self.uninitialized.contains(&class) {
            return Ok(());
        }
        self.initialize_if_needed(cx, class)
    }

    /// An explicit static field write must also account for classes prepared
    /// by the debuggee itself, not only those passively loaded by the adapter.
    pub(crate) fn initialize_if_needed(&mut self, cx: &mut Cx, class: u64) -> anyhow::Result<()> {
        let vm = cx.vm.clone();
        if !vm.is_initialized(class)? {
            anyhow::ensure!(
                cx.allow_invoke,
                trs!("类还没有初始化", "The class is not initialized yet")
            );
            let name = signature_to_type_name(&vm.class_signature(class)?);
            let loader = vm.class_loader(class)?;
            if let Some(invoke) = self.for_name(cx, &name, true, loader)? {
                self.invoke(cx, invoke)?;
            }
        }
        self.uninitialized.remove(&class);
        Ok(())
    }

    /// 签名对应的已加载类；数组和包装类型这类签名直接查，类名不需要解析。
    pub(crate) fn class_by_signature(
        &mut self,
        cx: &mut Cx,
        signature: &str,
    ) -> anyhow::Result<Option<u64>> {
        if let Some(class) = loaded_class(&cx.vm, signature)? {
            return Ok(Some(class));
        }
        if let Some(name) = signature
            .strip_prefix('L')
            .and_then(|s| s.strip_suffix(';'))
        {
            let name = name.replace('/', ".");
            return Ok(self.class_by_name(cx, &name)?.map(|(class, _)| class));
        }
        Ok(None)
    }

    pub(crate) fn signature_is_subtype(
        &mut self,
        cx: &mut Cx,
        signature: &str,
        target: &str,
    ) -> anyhow::Result<bool> {
        if signature == target || target == OBJECT {
            return Ok(true);
        }
        match self.class_by_signature(cx, signature)? {
            Some(class) => is_subtype(&cx.vm, class, signature, target),
            None => Ok(false),
        }
    }

    pub(crate) fn imports(&mut self, cx: &mut Cx) -> Rc<Imports> {
        if let Some(imports) = &cx.imports {
            return imports.clone();
        }
        let imports = Rc::new(
            self.read_imports(&cx.vm, cx.frame.location.class)
                .unwrap_or_default(),
        );
        cx.imports = Some(imports.clone());
        imports
    }

    fn read_imports(&mut self, vm: &Vm, class: u64) -> Option<Imports> {
        let class_name = vm.class_name(class).ok()?;
        let source_file = vm.source_file(class).ok().flatten();
        let relative = relative_source_path(&class_name, source_file.as_deref());
        let text = match self.sources.find(&relative)? {
            FoundSource::File(path) => crate::sources::read_lossy(&path)?,
            FoundSource::Archive { reference, .. } => {
                self.sources.read_reference(reference).ok()?
            }
        };
        let unit = ast::CompilationUnit::parse(&text).tree();
        let mut imports = Imports::default();
        for import in unit.imports() {
            if import.is_module() {
                continue;
            }
            let Some(name) = import.name() else { continue };
            let name = name
                .segments()
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(".");
            match (import.is_static(), import.is_on_demand()) {
                (false, false) => imports.single.push(name),
                (false, true) => imports.on_demand.push(name),
                (true, false) => {
                    if let Some((ty, member)) = name.rsplit_once('.') {
                        imports
                            .static_single
                            .push((ty.to_owned(), member.to_owned()));
                    }
                }
                (true, true) => imports.static_on_demand.push(name),
            }
        }
        Some(imports)
    }

    // ---------------------------------------------------------------
    // 方法调用和新建对象
    // ---------------------------------------------------------------

    fn eval_argument(&mut self, cx: &mut Cx, mut expr: ast::Expr) -> anyhow::Result<Argument> {
        while let ast::Expr::ParenExpr(paren) = expr {
            expr = operand(paren.expr())?;
        }
        if let ast::Expr::CastExpr(cast) = expr {
            let (value, signature) = self.eval_cast_with_type(cx, &cast)?;
            let explicit_reference =
                (signature.starts_with('L') || signature.starts_with('[')).then_some(signature);
            Ok(Argument {
                value,
                explicit_reference,
            })
        } else {
            Ok(Argument {
                value: self.eval(cx, &expr)?,
                explicit_reference: None,
            })
        }
    }

    /// Resolve the type-name syntax without executing its expression or
    /// loading a class. A direct superinterface is necessarily already loaded.
    fn resolve_superinterface(
        &mut self,
        cx: &mut Cx,
        qualifier: &ast::Expr,
    ) -> anyhow::Result<u64> {
        fn name_path(expr: &ast::Expr, out: &mut Vec<String>) -> Option<()> {
            match expr {
                ast::Expr::NameExpr(name) => out.push(name.name_ref()?.text().to_string()),
                ast::Expr::FieldAccess(field) => {
                    name_path(&field.receiver()?, out)?;
                    out.push(field.name_ref()?.text().to_string());
                }
                _ => return None,
            }
            Some(())
        }
        let unsupported = || {
            trs!(
                "只支持直接父接口的限定 super 调用",
                "Qualified super calls require a direct superinterface"
            )
        };
        let mut segments = Vec::new();
        name_path(qualifier, &mut segments).with_context(unsupported)?;
        let (first, rest) = segments.split_first().context(incomplete())?;
        let vm = cx.vm.clone();
        let lexical = cx.frame.location.class;
        let previous = std::mem::replace(&mut cx.allow_invoke, false);
        let resolved = self.resolve_simple_type_in_scope(cx, first, false);
        cx.allow_invoke = previous;
        let resolved = match resolved? {
            Some(found) if rest.is_empty() => Some(found),
            Some((_, signature)) => self.loaded_class_by_name(
                &vm,
                &format!("{}${}", signature_to_type_name(&signature), rest.join("$")),
            )?,
            None if !rest.is_empty() => self.loaded_class_by_name(&vm, &segments.join("."))?,
            None => None,
        };
        let (interface, _) = resolved.context(unsupported())?;
        let interfaces = vm.interfaces(lexical)?;
        anyhow::ensure!(
            interfaces.contains(&interface) && vm.is_interface(interface)?,
            unsupported()
        );
        // A redundant superinterface qualifier cannot bypass a more specific
        // direct supertype (JLS 15.12.1).
        for other in interfaces
            .iter()
            .copied()
            .filter(|id| *id != interface)
            .chain(vm.superclass(lexical)?)
        {
            anyhow::ensure!(
                !has_supertype_id(&vm, other, interface)?,
                trs!(
                    "限定父接口不是最具体的直接父类型",
                    "The qualified superinterface is redundant"
                )
            );
        }
        Ok(interface)
    }

    /// Keep maximally specific public instance declarations, including abstract
    /// declarations so a more applicable abstract method cannot be silently
    /// replaced by another overload. Direct static/private declarations also
    /// participate in selection conservatively, but cannot be invoked: dropping
    /// them too early could select a broader default instead.
    fn interface_super_methods(
        &self,
        vm: &Vm,
        interface: u64,
        name: &str,
    ) -> anyhow::Result<Vec<(u64, MethodInfo)>> {
        let types = supertype_ids(vm, interface)?;
        let mut all = Vec::new();
        for ty in types {
            if !vm.is_interface(ty)? {
                continue;
            }
            all.extend(
                vm.methods(ty)?
                    .iter()
                    .filter(|m| {
                        m.name == name && (ty == interface || (m.is_public() && !m.is_static()))
                    })
                    .cloned()
                    .map(|method| (ty, method)),
            );
        }
        let same_params = |a: &MethodInfo, b: &MethodInfo| {
            a.signature.split_once(')').map(|(params, _)| params)
                == b.signature.split_once(')').map(|(params, _)| params)
        };
        let mut visible = Vec::new();
        'candidate: for (ty, method) in &all {
            for (other, alternative) in &all {
                if ty != other
                    && same_params(method, alternative)
                    && has_supertype_id(vm, *other, *ty)?
                {
                    continue 'candidate;
                }
            }
            visible.push((*ty, method.clone()));
        }
        for (i, (ty, method)) in visible.iter().enumerate() {
            anyhow::ensure!(
                !visible[i + 1..]
                    .iter()
                    .any(|(other, candidate)| ty != other && same_params(method, candidate)),
                trs!(
                    "继承的父接口方法不明确",
                    "Inherited superinterface methods are ambiguous"
                )
            );
        }
        Ok(visible)
    }

    fn eval_call(&mut self, cx: &mut Cx, call: &ast::MethodCall) -> anyhow::Result<Val> {
        let name = call.name_ref().context(incomplete())?.text().to_string();
        anyhow::ensure!(
            cx.allow_invoke,
            trs!("悬停时不调用方法", "Methods are not called while hovering")
        );
        let vm = cx.vm.clone();
        // 先求接收者，再求实参（和 Java 的求值顺序一致）
        let mut explicit_receiver = false;
        let receiver = match call.receiver() {
            None => None,
            Some(ast::Expr::SuperExpr(super_expr)) => {
                let this = vm.this_object(cx.frame.thread, cx.frame.frame)?;
                let this = this.object_id().context(trs!(
                    "静态方法里没有 super",
                    "There is no `super` in a static method"
                ))?;
                if let Some(qualifier) = super_expr.qualifier() {
                    let interface = self.resolve_superinterface(cx, &qualifier)?;
                    Some((
                        Target::InterfaceSuper {
                            id: this,
                            interface,
                            lexical: cx.frame.location.class,
                        },
                        interface,
                    ))
                } else {
                    let superclass = vm.superclass(cx.frame.location.class)?.context(trs!(
                        "当前类没有父类",
                        "The current class has no superclass"
                    ))?;
                    Some((
                        Target::Object {
                            id: this,
                            nonvirtual: true,
                        },
                        superclass,
                    ))
                }
            }
            Some(expr) => {
                let receiver = self.eval(cx, &expr)?;
                let cast = self.cast_receiver_signature(cx, &expr, &receiver)?;
                explicit_receiver = cast.is_some();
                Some(match receiver {
                    Val::Type { class, .. } => (Target::Static, class),
                    Val::Package(name) => {
                        bail!(unknown_name(&name))
                    }
                    Val::Str(text) => {
                        let value = self.new_string(cx, &text)?;
                        let id = value
                            .object_id()
                            .context(trs!("创建字符串失败", "Failed to create the string"))?;
                        (
                            Target::Object {
                                id,
                                nonvirtual: false,
                            },
                            self.receiver_lookup_class(cx, id, cast.as_deref())?,
                        )
                    }
                    Val::Jdwp(Value::Object { id: 0, .. }, signature) => {
                        let class = match signature.as_deref() {
                            // Arrays use Object for method lookup even when
                            // their own array class has not been loaded.
                            Some(signature) if signature.starts_with('[') => {
                                loaded_class(&vm, OBJECT)?
                            }
                            Some(signature) if signature.starts_with('L') => {
                                self.declared_class(cx, 0, signature)?
                            }
                            _ => None,
                        }
                        .with_context(|| null_pointer(expr.syntax().text()))?;
                        (
                            Target::NullObject {
                                expression: expr.syntax().text().to_string(),
                            },
                            class,
                        )
                    }
                    Val::Jdwp(Value::Object { id, .. }, _) => (
                        Target::Object {
                            id,
                            nonvirtual: false,
                        },
                        self.receiver_lookup_class(cx, id, cast.as_deref())?,
                    ),
                    Val::Jdwp(..) => bail!(tr!(
                        "`{}` 是基本类型，没有方法",
                        "`{}` is a primitive and has no methods",
                        expr.syntax().text()
                    )),
                })
            }
        };
        let mut args = Vec::new();
        if let Some(list) = call.arg_list() {
            for arg in list.args() {
                args.push(self.eval_argument(cx, arg)?);
            }
        }

        let (target, candidates) = match receiver {
            Some((target, class)) => {
                let mut candidates = if matches!(target, Target::InterfaceSuper { .. }) {
                    self.interface_super_methods(&vm, class, &name)?
                } else {
                    self.methods_named(&vm, class, &name)?
                };
                if matches!(target, Target::Static) {
                    candidates.retain(|(_, m)| m.is_static());
                } else if (explicit_receiver || matches!(target, Target::NullObject { .. }))
                    && vm.is_interface(class)?
                {
                    // Static interface methods need a type qualifier. An
                    // interface expression may also call Object's public
                    // instance methods even if the interface declares none.
                    candidates.retain(|(_, m)| !m.is_static());
                    if let Some(object) = loaded_class(&vm, OBJECT)? {
                        for candidate in self.methods_named(&vm, object, &name)? {
                            let method = &candidate.1;
                            if !method.is_static()
                                && method.is_public()
                                && !candidates
                                    .iter()
                                    .any(|(_, m)| m.signature == method.signature)
                            {
                                candidates.push(candidate);
                            }
                        }
                    }
                }
                (target, candidates)
            }
            None => self.unqualified_candidates(cx, &name)?,
        };
        anyhow::ensure!(
            !candidates.is_empty(),
            tr!("找不到方法 `{name}`", "Cannot find method `{name}`")
        );
        self.call_method(cx, target, &name, &candidates, args)
    }

    /// 不带接收者的方法调用：`this`、外层实例、当前类和外层类的静态方法、静态 import。
    /// 找到同名方法的第一层就停（和 Java 的作用域规则一致）。
    fn unqualified_candidates(
        &mut self,
        cx: &mut Cx,
        name: &str,
    ) -> anyhow::Result<(Target, Vec<(u64, MethodInfo)>)> {
        let vm = cx.vm.clone();
        let this = vm.this_object(cx.frame.thread, cx.frame.frame)?;
        if let Some(this) = this.object_id() {
            let mut objects = vec![this];
            objects.extend(outer_instances(&vm, this));
            for object in objects {
                let candidates = self.methods_named(&vm, vm.object_type(object)?, name)?;
                if !candidates.is_empty() {
                    return Ok((
                        Target::Object {
                            id: object,
                            nonvirtual: false,
                        },
                        candidates,
                    ));
                }
            }
        }
        for class in enclosing_classes(&vm, cx.frame.location.class) {
            let mut candidates = self.methods_named(&vm, class, name)?;
            candidates.retain(|(_, m)| m.is_static());
            if !candidates.is_empty() {
                return Ok((Target::Static, candidates));
            }
        }
        let imports = self.imports(cx);
        let types: Vec<String> = imports
            .static_single
            .iter()
            .filter(|(_, member)| member == name)
            .map(|(ty, _)| ty.clone())
            .chain(imports.static_on_demand.iter().cloned())
            .collect();
        for ty in types {
            if let Some((class, _)) = self.class_by_name(cx, &ty)? {
                let mut candidates = self.methods_named(&vm, class, name)?;
                candidates.retain(|(_, m)| m.is_static());
                if !candidates.is_empty() {
                    return Ok((Target::Static, candidates));
                }
            }
        }
        bail!(tr!("找不到方法 `{name}`", "Cannot find method `{name}`"))
    }

    /// 类型（含父类和接口）里叫 `name` 的方法：`(声明它的类型, 方法)`，同一个签名只取最下层的。
    /// 接口的静态方法只在接口自己身上。数组按 `Object` 处理。
    pub(crate) fn methods_named(
        &self,
        vm: &Vm,
        class: u64,
        name: &str,
    ) -> anyhow::Result<Vec<(u64, MethodInfo)>> {
        let class = if vm.class_signature(class)?.starts_with('[') {
            loaded_class(vm, OBJECT)?.context(trs!(
                "找不到 java.lang.Object",
                "Cannot find java.lang.Object"
            ))?
        } else {
            class
        };
        let mut types = vm.class_chain(class)?;
        let mut seen: HashSet<u64> = types.iter().copied().collect();
        let mut i = 0;
        while i < types.len() {
            for &interface in vm.interfaces(types[i])?.iter() {
                if seen.insert(interface) {
                    types.push(interface);
                }
            }
            i += 1;
        }
        let mut signatures = HashSet::new();
        let mut out = Vec::new();
        for ty in types {
            for method in vm.methods(ty)?.iter() {
                if method.name != name {
                    continue;
                }
                if method.is_static() && ty != class && vm.is_interface(ty)? {
                    continue;
                }
                if signatures.insert(method.signature.clone()) {
                    out.push((ty, method.clone()));
                }
            }
        }
        Ok(out)
    }

    fn eval_new(&mut self, cx: &mut Cx, new: &ast::NewExpr) -> anyhow::Result<Val> {
        anyhow::ensure!(
            cx.allow_invoke,
            trs!("悬停时不新建对象", "Objects are not created while hovering")
        );
        anyhow::ensure!(
            new.body().is_none(),
            trs!("不支持匿名类", "Anonymous classes are not supported")
        );
        anyhow::ensure!(
            new.qualifier().is_none(),
            trs!(
                "不支持 `outer.new Inner()`",
                "`outer.new Inner()` is not supported"
            )
        );
        let ty = new.ty().context(incomplete())?;
        let signature = self.resolve_type(cx, &ty)?;
        let class = self.class_by_signature(cx, &signature)?.with_context(|| {
            tr!(
                "找不到类型 `{}`",
                "Cannot find type `{}`",
                signature_to_type_name(&signature)
            )
        })?;
        let vm = cx.vm.clone();
        anyhow::ensure!(
            !vm.is_interface(class)?,
            tr!(
                "`{}` 是接口，不能 new",
                "`{}` is an interface and cannot be instantiated",
                signature_to_type_name(&signature)
            )
        );
        // A class previously loaded by a passive type lookup may still
        // need initialization. Java performs this before constructor arguments.
        self.ensure_initialized(cx, class)?;
        let mut args = Vec::new();
        if let Some(list) = new.arg_list() {
            for arg in list.args() {
                args.push(self.eval_argument(cx, arg)?);
            }
        }
        let constructors: Vec<(u64, MethodInfo)> = vm
            .methods(class)?
            .iter()
            .filter(|m| m.name == "<init>")
            .map(|m| (class, m.clone()))
            .collect();
        let (method, values) = self.prepare_call(
            cx,
            &signature_to_type_name(&signature),
            &constructors,
            args,
            false,
        )?;
        let value = self.invoke(
            cx,
            Invoke::New {
                class,
                thread: cx.frame.thread,
                method: method.id,
                args: values,
            },
        )?;
        Ok(Val::Jdwp(value, Some(signature)))
    }

    fn eval_new_array(
        &mut self,
        cx: &mut Cx,
        creation: &ast::ArrayCreationExpr,
    ) -> anyhow::Result<Val> {
        anyhow::ensure!(
            cx.allow_invoke,
            trs!("悬停时不新建数组", "Arrays are not created while hovering")
        );
        let element = creation.element_type().context(incomplete())?;
        let element = if matches!(element, ast::Type::PrimitiveType(_)) {
            self.resolve_type(cx, &element)?
        } else {
            self.with_passive_type_lookup(cx, |this, cx| this.resolve_type(cx, &element))?
        };
        let mut dimension_count = 0;
        let mut sized = Vec::new();
        let mut empty_seen = false;
        for dim in creation.dims() {
            dimension_count += 1;
            if let Some(expr) = dim.expr() {
                anyhow::ensure!(!empty_seen, incomplete());
                sized.push(expr);
            } else {
                empty_seen = true;
            }
        }
        let signature = format!("{}{element}", "[".repeat(dimension_count));
        let value = match creation.initializer() {
            Some(initializer) => {
                anyhow::ensure!(sized.is_empty(), incomplete());
                self.array_from_initializer(cx, &signature, &initializer)?
            }
            None => {
                anyhow::ensure!(!sized.is_empty(), incomplete());
                let mut lengths = Vec::new();
                for dim in sized {
                    let length = self.eval(cx, &dim)?;
                    let length = match self.primitive(cx, &length)? {
                        Some(v) => match eval::convert_primitive(v, b'I') {
                            Ok(Value::Int(n))
                                if !matches!(
                                    v,
                                    Value::Long(_)
                                        | Value::Float(_)
                                        | Value::Double(_)
                                        | Value::Boolean(_)
                                ) =>
                            {
                                n
                            }
                            _ => bail!(trs!("数组长度不是 int", "The array length is not an int")),
                        },
                        None => bail!(trs!("数组长度不是 int", "The array length is not an int")),
                    };
                    lengths.push(length);
                }
                // Java evaluates every dimension expression left to right
                // before checking for negative sizes (JLS 15.10.2). A later
                // side effect or exception must not be skipped.
                if let Some(length) = lengths.iter().find(|length| **length < 0) {
                    bail!("java.lang.NegativeArraySizeException: {length}");
                }
                self.array_with_lengths(cx, &signature, &lengths)?
            }
        };
        Ok(Val::Jdwp(value, Some(signature)))
    }

    pub(crate) fn array_from_initializer(
        &mut self,
        cx: &mut Cx,
        signature: &str,
        initializer: &ast::ArrayInitializer,
    ) -> anyhow::Result<Value> {
        let component = signature
            .strip_prefix('[')
            .context(trs!("不是数组类型", "Not an array type"))?
            .to_owned();
        let exprs: Vec<ast::Expr> = initializer.exprs().collect();
        let mut values = Vec::with_capacity(exprs.len());
        for expr in &exprs {
            let value = match expr {
                ast::Expr::ArrayInitializer(inner) if component.starts_with('[') => {
                    self.array_from_initializer(cx, &component, inner)?
                }
                other => {
                    let val = self.eval(cx, other)?;
                    match cx.fragment.is_some().then(|| is_constant(cx, other)) {
                        Some(constant) => {
                            self.convert_for_assignment(cx, val, &component, constant)?
                        }
                        None => self.convert_arg(cx, val, &component)?,
                    }
                }
            };
            if let Some(id) = value.object_id().filter(|_| cx.fragment.is_some()) {
                // 放进数组之前，JVM 不知道这里引用着它
                self.pin(&cx.vm, id, false);
            }
            values.push(value);
        }
        let array = self.with_passive_type_lookup(cx, |this, cx| {
            this.new_array(cx, signature, values.len() as i32)
        })?;
        if let (Some(id), false) = (array.object_id(), values.is_empty()) {
            cx.vm.set_array_values(id, 0, &values)?;
        }
        Ok(array)
    }

    fn array_with_lengths(
        &mut self,
        cx: &mut Cx,
        signature: &str,
        lengths: &[i32],
    ) -> anyhow::Result<Value> {
        if lengths.len() == 1 {
            if is_primitive_signature(&signature[1..]) {
                return self.new_array(cx, signature, lengths[0]);
            }
            return self.with_passive_type_lookup(cx, |this, cx| {
                this.new_array(cx, signature, lengths[0])
            });
        }
        // Reflection is worthwhile only once several child arrays would
        // need their own JDWP allocations. Retain the cheap zero/small path.
        let mut parents = 1usize;
        let mut child_arrays = 0usize;
        for &length in &lengths[..lengths.len() - 1] {
            parents = parents.saturating_mul(length as usize);
            child_arrays = child_arrays.saturating_add(parents);
            if child_arrays >= 4 {
                break;
            }
        }
        let primitive = is_primitive_signature(signature.trim_start_matches('['));
        if primitive && child_arrays < 4 {
            let array = self.new_array(cx, signature, lengths[0])?;
            let id = array.object_id().context(incomplete())?;
            for i in 0..lengths[0] {
                let inner = self.array_with_lengths(cx, &signature[1..], &lengths[1..])?;
                cx.vm.set_array_value(id, i, &inner)?;
            }
            return Ok(array);
        }
        // A zero/one-child reference array can use direct JDWP allocation
        // once all its component types are loaded and the leaf is already
        // initialized. Resolve the IDs before any allocation so the proof
        // cannot be invalidated by a reflective call in between.
        if !primitive && child_arrays < 2 && cx.fragment.is_none() {
            self.check_deadline(cx)?;
            let vm = cx.vm.clone();
            if let [(_, outer, _)] = vm.classes_by_signature(signature)?.as_slice() {
                if child_arrays == 0 {
                    if self.array_leaf_initialized(cx, signature, &[*outer])? {
                        return self.allocate_loaded_array(&vm, *outer, lengths[0]);
                    }
                } else if let [(_, inner, _)] = vm.classes_by_signature(&signature[1..])?.as_slice()
                {
                    if self.array_leaf_initialized(cx, signature, &[*outer, *inner])? {
                        let array = self.allocate_loaded_array(&vm, *outer, lengths[0])?;
                        self.check_deadline(cx)?;
                        let child = self.allocate_loaded_array(&vm, *inner, lengths[1])?;
                        vm.set_array_value(array.object_id().context(incomplete())?, 0, &child)?;
                        return Ok(array);
                    }
                }
            }
        }

        if child_arrays == 0 {
            // No subarrays are allocated; a single passive reflection call
            // is enough even when the component is cold.
            return self.with_passive_type_lookup(cx, |this, cx| {
                this.reflect_array(cx, &signature[1..], Value::Int(lengths[0]))
            });
        }
        // The JVM can allocate all requested dimensions in one invocation.
        // For a partially sized array, the unallocated trailing dimensions
        // belong to the component class rather than the lengths vector.
        let dimensions = self.new_array(cx, "[I", lengths.len() as i32)?;
        let id = dimensions.object_id().context(incomplete())?;
        let values: Vec<_> = lengths.iter().copied().map(Value::Int).collect();
        cx.vm.set_array_values(id, 0, &values)?;
        self.with_passive_type_lookup(cx, |this, cx| {
            this.reflect_array(cx, &signature[lengths.len()..], dimensions)
        })
    }

    fn array_leaf_initialized(
        &self,
        cx: &Cx,
        signature: &str,
        array_ids: &[u64],
    ) -> anyhow::Result<bool> {
        if cx.vm.array_leaves_known_initialized(array_ids) {
            return Ok(true);
        }
        // Every loaded array implies its bottom component class is loaded.
        // The callers obtained the exact array IDs before this query, and
        // all candidate leaves (across class loaders) must be initialized.
        let classes = cx
            .vm
            .classes_by_signature(signature.trim_start_matches('['))?;
        const INITIALIZED: i32 = 4;
        let initialized = !classes.is_empty()
            && classes
                .iter()
                .all(|(_, _, status)| status & INITIALIZED != 0);
        if initialized {
            cx.vm.remember_initialized_array_leaves(array_ids);
        }
        Ok(initialized)
    }

    /// 新建数组：数组类型已经加载时直接创建，否则用 `java.lang.reflect.Array.newInstance`。
    pub(crate) fn new_array(
        &mut self,
        cx: &mut Cx,
        signature: &str,
        length: i32,
    ) -> anyhow::Result<Value> {
        self.check_deadline(cx)?;
        let vm = cx.vm.clone();
        // JNI NewObjectArray can initialize the bottom reference class.
        // For a single/small allocation, use JDWP directly only if all
        // loaded candidates are already initialized. ClassesBySignature
        // reports this status without a second request. Large arrays take
        // the batched reflection path above.
        let leaf = if cx.passive_type_lookup {
            signature.trim_start_matches('[')
        } else {
            ""
        };
        let passive_reference = cx.passive_type_lookup && !is_primitive_signature(leaf);
        let loaded = if cx.fragment.is_none() {
            loaded_class(&vm, signature)?
        } else {
            None
        };
        if let Some(class) = loaded {
            if !passive_reference || self.array_leaf_initialized(cx, signature, &[class])? {
                return self.allocate_loaded_array(&vm, class, length);
            }
        }
        self.reflect_array(cx, &signature[1..], Value::Int(length))
    }

    fn allocate_loaded_array(&mut self, vm: &Vm, class: u64, length: i32) -> anyhow::Result<Value> {
        let array = vm.new_array(class, length)?;
        if let Some(id) = array.object_id() {
            self.pin(vm, id, true);
        }
        Ok(array)
    }

    fn reflect_array(
        &mut self,
        cx: &mut Cx,
        component_signature: &str,
        dimensions: Value,
    ) -> anyhow::Result<Value> {
        let vm = cx.vm.clone();
        let component = self.class_object_of(cx, component_signature)?;
        let descriptor = match dimensions {
            Value::Int(_) => "(Ljava/lang/Class;I)Ljava/lang/Object;",
            _ => "(Ljava/lang/Class;[I)Ljava/lang/Object;",
        };
        let array_class = self
            .class_by_name(cx, "java.lang.reflect.Array")?
            .context(trs!(
                "找不到 java.lang.reflect.Array",
                "Cannot find java.lang.reflect.Array"
            ))?
            .0;
        let new_instance = vm
            .methods(array_class)?
            .iter()
            .find(|m| m.name == "newInstance" && m.signature == descriptor)
            .cloned()
            .context(trs!(
                "找不到 Array.newInstance",
                "Cannot find Array.newInstance"
            ))?;
        self.invoke(
            cx,
            Invoke::Static {
                class: array_class,
                interface: false,
                thread: cx.frame.thread,
                method: new_instance.id,
                args: vec![
                    Value::Object {
                        tag: tag::CLASS_OBJECT,
                        id: component,
                    },
                    dimensions,
                ],
            },
        )
    }

    fn call_method(
        &mut self,
        cx: &mut Cx,
        target: Target,
        name: &str,
        candidates: &[(u64, MethodInfo)],
        args: Vec<Argument>,
    ) -> anyhow::Result<Val> {
        let strict_overload = matches!(target, Target::InterfaceSuper { .. });
        let (method, values) = self.prepare_call(cx, name, candidates, args, strict_overload)?;
        let declaring = candidates
            .iter()
            .find(|(_, m)| m.id == method.id && m.signature == method.signature)
            .map(|(class, _)| *class)
            .context(trs!(
                "方法不在候选里",
                "The method is not among the candidates"
            ))?;
        let thread = cx.frame.thread;
        let invoke = match target {
            // Java checks the null receiver only after evaluating and
            // converting the arguments, and only for an instance call.
            Target::NullObject { expression } if !method.is_static() => {
                bail!(null_pointer(expression));
            }
            Target::InterfaceSuper {
                id,
                interface,
                lexical,
            } => {
                anyhow::ensure!(
                    method.is_public()
                        && !method.is_static()
                        && !method.is_abstract()
                        && !method.is_bridge(),
                    trs!(
                        "父接口方法不是可调用的默认方法",
                        "The superinterface method is not a callable default method"
                    )
                );
                // An inherited default might be overridden in another direct
                // supertype; do not bypass that declaration when uncertain.
                if declaring != interface {
                    let vm = &cx.vm;
                    for other in vm
                        .interfaces(lexical)?
                        .iter()
                        .copied()
                        .filter(|id| *id != interface)
                        .chain(vm.superclass(lexical)?)
                    {
                        anyhow::ensure!(
                            !has_supertype_id(vm, other, declaring)?,
                            trs!(
                                "另一个直接父类型也继承了该方法",
                                "Another direct supertype also inherits this method"
                            )
                        );
                    }
                }
                Invoke::Instance {
                    object: id,
                    class: declaring,
                    thread,
                    method: method.id,
                    args: values,
                    nonvirtual: true,
                }
            }
            Target::Object { id, nonvirtual } if !method.is_static() => Invoke::Instance {
                object: id,
                class: declaring,
                thread,
                method: method.id,
                args: values,
                nonvirtual,
            },
            _ => {
                anyhow::ensure!(
                    method.is_static(),
                    tr!("`{name}` 不是静态方法", "`{name}` is not a static method")
                );
                // JDWP can invoke a static method in a prepared but still
                // uninitialized class. Java initializes the declaring class
                // after argument evaluation and conversion.
                self.ensure_initialized(cx, declaring)?;
                Invoke::Static {
                    class: declaring,
                    interface: cx.vm.is_interface(declaring)?,
                    thread,
                    method: method.id,
                    args: values,
                }
            }
        };
        let value = self.invoke(cx, invoke)?;
        let (_, returns) = eval::split_method_signature(&method.signature)
            .context(trs!("方法签名格式不对", "Malformed method signature"))?;
        Ok(Val::Jdwp(value, Some(returns)))
    }

    /// 选重载并把实参转换成形参类型：先不装箱、再装箱拆箱、最后变长参数，同一阶段里取最具体的。
    fn prepare_call(
        &mut self,
        cx: &mut Cx,
        name: &str,
        candidates: &[(u64, MethodInfo)],
        args: Vec<Argument>,
        strict_overload: bool,
    ) -> anyhow::Result<(MethodInfo, Vec<Value>)> {
        let mut types = Vec::with_capacity(args.len());
        for arg in &args {
            types.push(self.arg_type(cx, arg)?);
        }
        let parsed: Vec<(MethodInfo, Vec<String>)> = candidates
            .iter()
            .filter_map(|(_, m)| {
                let (params, _) = eval::split_method_signature(&m.signature)?;
                Some((m.clone(), params))
            })
            .collect();
        for phase in 1..=3u8 {
            let mut applicable = Vec::new();
            for (i, (method, params)) in parsed.iter().enumerate() {
                if self.applicable(cx, method, params, &types, phase)? {
                    applicable.push(i);
                }
            }
            if applicable.is_empty() {
                continue;
            }
            // Erased bridge signatures cannot reliably identify the source
            // default for a qualified super call; do not fall back to another
            // unrelated overload when the bridge itself is applicable.
            if strict_overload && applicable.iter().any(|&i| parsed[i].0.is_bridge()) {
                bail!(trs!(
                    "父接口桥接方法不支持",
                    "Superinterface bridge methods are not supported"
                ));
            }
            // 有普通方法可选时不用编译器生成的桥接方法
            if applicable.iter().any(|&i| !parsed[i].0.is_bridge()) {
                applicable.retain(|&i| !parsed[i].0.is_bridge());
            }
            let mut chosen: Option<usize> = None;
            let mut ambiguous = false;
            'outer: for &i in &applicable {
                for &j in &applicable {
                    if i != j
                        && !self.more_specific(
                            cx,
                            &parsed[i].1,
                            &parsed[j].1,
                            phase,
                            types.len(),
                        )?
                    {
                        continue 'outer;
                    }
                }
                // Same parameter signatures can include covariant returns or
                // inherited declarations. Preserve the existing preference.
                if let Some(previous) = chosen {
                    if parsed[i].1 != parsed[previous].1 {
                        ambiguous = true;
                        break;
                    }
                } else {
                    chosen = Some(i);
                }
                if phase != 3 && !strict_overload {
                    break;
                }
            }
            // Variable-arity candidates must have a unique most-specific
            // parameter list. Do not invoke an arbitrary overload of an
            // ambiguous call (e.g. f(int...) vs f(int, int...)).
            if strict_overload && (chosen.is_none() || ambiguous) {
                bail!(tr!(
                    "父接口方法 `{name}` 的重载不明确",
                    "Superinterface overload of `{name}` is ambiguous"
                ));
            }
            if phase == 3 && (chosen.is_none() || ambiguous) {
                bail!(tr!(
                    "`{name}` 的变长参数重载不明确",
                    "Variable-arity overload of `{name}` is ambiguous"
                ));
            }
            let chosen = chosen.unwrap_or(applicable[0]);
            let (method, params) = parsed[chosen].clone();
            let values = self.convert_args(cx, args, &params, phase == 3)?;
            return Ok((method, values));
        }
        let given: Vec<String> = types.iter().map(ArgType::describe).collect();
        let declared: Vec<String> = parsed
            .iter()
            .map(|(_, params)| {
                let params: Vec<String> =
                    params.iter().map(|p| signature_to_type_name(p)).collect();
                format!("{name}({})", params.join(", "))
            })
            .collect();
        bail!(tr!(
            "没有适用于参数 ({}) 的 `{name}`；可选的有：{}",
            "No `{name}` is applicable to the arguments ({}); candidates: {}",
            given.join(", "),
            declared.join("; ")
        ))
    }

    fn arg_type(&mut self, cx: &mut Cx, arg: &Argument) -> anyhow::Result<ArgType> {
        if let Some(signature) = &arg.explicit_reference {
            let object = match &arg.value {
                Val::Jdwp(value, _) => value.object_id().unwrap_or(0),
                _ => 0,
            };
            // Array assignability follows the declared component type, even
            // if that exact array class has never been instantiated.
            let class = if signature.starts_with('[') {
                None
            } else {
                self.declared_class(cx, object, signature)?
            };
            return Ok(ArgType::Ref {
                class,
                signature: signature.clone(),
            });
        }
        let vm = cx.vm.clone();
        Ok(match &arg.value {
            Val::Jdwp(value, _) => match eval::primitive_tag(value) {
                Some(tag) => ArgType::Primitive(tag),
                None => match value.object_id() {
                    None => ArgType::Null,
                    Some(id) => {
                        let class = vm.object_type(id)?;
                        ArgType::Ref {
                            class: Some(class),
                            signature: vm.class_signature(class)?,
                        }
                    }
                },
            },
            Val::Str(_) => ArgType::Ref {
                class: Some(loaded_class(&vm, STRING)?.context(trs!(
                    "找不到 java.lang.String",
                    "Cannot find java.lang.String"
                ))?),
                signature: STRING.to_owned(),
            },
            Val::Type { signature, .. } => {
                bail!(type_not_value(signature))
            }
            Val::Package(name) => bail!(unknown_name(name)),
        })
    }

    /// 一个实参能否在 `phase`（1 不装箱、2 装箱拆箱）下传给形参。
    fn arg_fits(
        &mut self,
        cx: &mut Cx,
        param: &str,
        arg: &ArgType,
        phase: u8,
    ) -> anyhow::Result<bool> {
        let vm = cx.vm.clone();
        if is_primitive_signature(param) {
            let to = param.as_bytes()[0];
            return Ok(match arg {
                ArgType::Primitive(from) => eval::widens_to(*from, to),
                ArgType::Ref { signature, .. } if phase >= 2 => {
                    eval::unboxed_tag(signature).is_some_and(|from| eval::widens_to(from, to))
                }
                _ => false,
            });
        }
        match arg {
            ArgType::Null => Ok(true),
            ArgType::Primitive(tag) if phase >= 2 => {
                let boxed = eval::box_signature(*tag)
                    .context(trs!("未知的基本类型", "Unknown primitive type"))?;
                self.signature_is_subtype(cx, boxed, param)
            }
            ArgType::Primitive(_) => Ok(false),
            ArgType::Ref { class, signature } => {
                if signature == param || param == OBJECT {
                    Ok(true)
                } else if let Some(class) = class {
                    is_subtype(&vm, *class, signature, param)
                } else if let Some(component) = signature.strip_prefix('[') {
                    array_component_is_subtype(&vm, component, param)
                } else {
                    // A null reference with multiple same-name loaded
                    // classes has no reliable loader identity. Do not guess.
                    Ok(false)
                }
            }
        }
    }

    fn applicable(
        &mut self,
        cx: &mut Cx,
        method: &MethodInfo,
        params: &[String],
        args: &[ArgType],
        phase: u8,
    ) -> anyhow::Result<bool> {
        if phase < 3 {
            if params.len() != args.len() {
                return Ok(false);
            }
            for (param, arg) in params.iter().zip(args) {
                if !self.arg_fits(cx, param, arg, phase)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if !method.is_varargs() || args.len() + 1 < params.len() {
            return Ok(false);
        }
        let (last, fixed) = params.split_last().context(trs!(
            "变长参数方法没有形参",
            "The varargs method has no parameters"
        ))?;
        let component = last.strip_prefix('[').context(trs!(
            "变长参数不是数组",
            "The varargs parameter is not an array"
        ))?;
        for (i, arg) in args.iter().enumerate() {
            let param = fixed.get(i).map_or(component, String::as_str);
            if !self.arg_fits(cx, param, arg, 2)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 形参列表 `a` 是否比 `b` 更具体（逐个形参都能传给对方）。
    fn more_specific(
        &mut self,
        cx: &mut Cx,
        a: &[String],
        b: &[String],
        phase: u8,
        arity: usize,
    ) -> anyhow::Result<bool> {
        // JLS 15.12.2.5: variable-arity applicability compares the
        // expanded parameter types, not their array types. Also compare
        // the next component when the second method has arity + 1
        // declared parameters (including a call with no trailing args).
        fn parameter(params: &[String], index: usize, varargs: bool) -> &str {
            if varargs && index >= params.len() - 1 {
                &params[params.len() - 1][1..]
            } else {
                &params[index]
            }
        }
        let varargs = phase == 3;
        let count = if varargs {
            // Once both sides reach the repeated component the remaining
            // positions cannot change the relation.
            arity.max(b.len()).min(a.len().max(b.len()))
        } else {
            a.len()
        };
        for i in 0..count {
            let x = parameter(a, i, varargs);
            let y = parameter(b, i, varargs);
            if x == y {
                continue;
            }
            let fits = match (is_primitive_signature(x), is_primitive_signature(y)) {
                (true, true) => eval::widens_to(x.as_bytes()[0], y.as_bytes()[0]),
                (false, false) if varargs => self
                    .with_passive_type_lookup(cx, |this, cx| this.signature_is_subtype(cx, x, y))?,
                (false, false) => self.signature_is_subtype(cx, x, y)?,

                _ => false,
            };
            if !fits {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn convert_args(
        &mut self,
        cx: &mut Cx,
        args: Vec<Argument>,
        params: &[String],
        varargs: bool,
    ) -> anyhow::Result<Vec<Value>> {
        let mut values = Vec::with_capacity(params.len());
        let mut args = args.into_iter().map(|arg| arg.value);
        let fixed = if varargs {
            params.len() - 1
        } else {
            params.len()
        };
        for param in &params[..fixed] {
            let arg = args
                .next()
                .context(trs!("实参不够", "Not enough arguments"))?;
            values.push(self.convert_arg(cx, arg, param)?);
        }
        if varargs {
            let array_signature = &params[fixed];
            let component = &array_signature[1..];
            let mut elements = Vec::new();
            for arg in args {
                elements.push(self.convert_arg(cx, arg, component)?);
            }
            // Creating the implicit varargs array is not an active use of
            // a reference component class (JLS 12.4.1).
            let array = self.with_passive_type_lookup(cx, |this, cx| {
                this.new_array(cx, array_signature, elements.len() as i32)
            })?;
            if let (Some(id), false) = (array.object_id(), elements.is_empty()) {
                cx.vm.set_array_values(id, 0, &elements)?;
            }
            values.push(array);
        }
        Ok(values)
    }

    /// 实参转换成形参类型的值：拓宽、拆箱、装箱，字符串放进 JVM。
    fn convert_arg(&mut self, cx: &mut Cx, arg: Val, param: &str) -> anyhow::Result<Value> {
        if is_primitive_signature(param) {
            let value = self.primitive(cx, &arg)?.with_context(|| {
                tr!(
                    "实参不能转换成 {}",
                    "The argument cannot be converted to {}",
                    signature_to_type_name(param)
                )
            })?;
            return eval::convert_primitive(value, param.as_bytes()[0]).map_err(anyhow::Error::msg);
        }
        match arg {
            Val::Jdwp(value, _) if eval::primitive_tag(&value).is_some() => {
                self.box_value(cx, value)
            }
            Val::Jdwp(value, _) => Ok(value),
            Val::Str(text) => self.new_string(cx, &text),
            other => Ok(self.materialize(cx, other)?.0),
        }
    }

    /// 装箱：调用包装类的 `valueOf`。
    pub(crate) fn box_value(&mut self, cx: &mut Cx, value: Value) -> anyhow::Result<Value> {
        let tag =
            eval::primitive_tag(&value).context(trs!("不是基本类型", "Not a primitive type"))?;
        let signature =
            eval::box_signature(tag).context(trs!("未知的基本类型", "Unknown primitive type"))?;
        let class = self.class_by_signature(cx, signature)?.with_context(|| {
            tr!(
                "找不到 {}",
                "Cannot find {}",
                signature_to_type_name(signature)
            )
        })?;
        let value_of = format!("({}){signature}", tag as char);
        let method = cx
            .vm
            .methods(class)?
            .iter()
            .find(|m| m.name == "valueOf" && m.signature == value_of)
            .cloned()
            .context(trs!("找不到 valueOf", "Cannot find valueOf"))?;
        self.invoke(
            cx,
            Invoke::Static {
                class,
                interface: false,
                thread: cx.frame.thread,
                method: method.id,
                args: vec![value],
            },
        )
    }

    pub(crate) fn new_string(&mut self, cx: &Cx, text: &str) -> anyhow::Result<Value> {
        let id = cx.vm.create_string(text)?;
        self.pin(&cx.vm, id, true);
        Ok(Value::Object {
            tag: tag::STRING,
            id,
        })
    }

    /// 禁止回收求值时新建的对象，程序继续运行时再放开。`received`：`id` 来自 JVM 刚返回的结果。
    pub(crate) fn pin(&mut self, vm: &Vm, id: u64, received: bool) {
        if id == 0 || self.pinned_before.contains_key(&id) {
            return;
        }
        // 有的 JDK 给禁止回收计数：同一个对象只禁止一次，放开一次才够
        if !self.pinned.contains_key(&id) && vm.disable_collection(id).is_err() {
            return;
        }
        *self.pinned.entry(id).or_default() += i32::from(received);
    }

    /// 放开 `keep` 以外的对象。挂起全部线程时，JDK 16 起的 JDWP 强引用着给过调试器的每个对象，
    /// 光允许回收不够，要把 ID 也还回去。
    pub(crate) fn release(&mut self, vm: &Vm, keep: impl Fn(u64) -> bool) {
        let mut returned = Vec::new();
        self.pinned.retain(|&id, &mut received| {
            if keep(id) {
                return true;
            }
            let _ = vm.enable_collection(id);
            if received > 0 {
                returned.push((id, received));
            }
            false
        });
        if !returned.is_empty() {
            let _ = vm.dispose_objects(&returned);
        }
    }

    // ---------------------------------------------------------------
    // 在目标 JVM 里执行
    // ---------------------------------------------------------------

    /// 执行调用；抛出异常时报错（带异常类型和消息），返回的对象禁止回收。
    pub(crate) fn invoke(&mut self, cx: &mut Cx, invoke: Invoke) -> anyhow::Result<Value> {
        anyhow::ensure!(
            cx.allow_invoke,
            trs!("悬停时不调用方法", "Methods are not called while hovering")
        );
        self.ensure_abort_exception(cx);
        let (value, exception) = self.raw_invoke(cx, &invoke)?;
        if exception != 0 {
            if Some(exception) == self.abort_exception {
                if cx.fragment.is_some() {
                    bail!(fragment_timeout());
                }
                bail!(tr!(
                    "方法调用超时（{} 秒内没有返回），已经中止",
                    "The method call timed out (no return within {} seconds) and was aborted",
                    INVOKE_TIMEOUT.as_secs()
                ));
            }
            let vm = cx.vm.clone();
            let type_name = vm
                .object_type(exception)
                .and_then(|class| vm.class_name(class))
                .unwrap_or_else(|_| "java.lang.Throwable".to_owned());
            match self.throwable_message(exception) {
                Some(message) => bail!(tr!(
                    "抛出了异常 {type_name}: {message}",
                    "Threw exception {type_name}: {message}"
                )),
                None => bail!(tr!("抛出了异常 {type_name}", "Threw exception {type_name}")),
            }
        }
        if let Some(id) = value.object_id() {
            self.pin(&cx.vm, id, true);
        }
        Ok(value)
    }

    /// 打断超时调用用的异常对象：第一次调用方法前在同一个线程上创建，之后一直复用。
    fn ensure_abort_exception(&mut self, cx: &mut Cx) {
        if self.abort_exception.is_some() {
            return;
        }
        match self.new_abort_exception(cx) {
            Ok(id) => {
                self.abort_exception = id.filter(|id| cx.vm.disable_collection(*id).is_ok());
            }
            Err(err) => tracing::debug!("创建中止求值用的异常对象失败: {err:#}"),
        }
    }

    fn new_abort_exception(&mut self, cx: &mut Cx) -> anyhow::Result<Option<u64>> {
        let vm = cx.vm.clone();
        let Some(class) = loaded_class(&vm, "Ljava/lang/RuntimeException;")? else {
            return Ok(None);
        };
        let Some(constructor) = vm
            .methods(class)?
            .iter()
            .find(|m| m.name == "<init>" && m.signature == "(Ljava/lang/String;)V")
            .cloned()
        else {
            return Ok(None);
        };
        let message = vm.create_string("evaluation timed out (java-analyzer)")?;
        let (value, exception) = self.invoke_until(
            cx,
            &Invoke::New {
                class,
                thread: cx.frame.thread,
                method: constructor.id,
                args: vec![Value::Object {
                    tag: tag::STRING,
                    id: message,
                }],
            },
            Instant::now() + INVOKE_TIMEOUT,
        )?;
        Ok(value.object_id().filter(|_| exception == 0))
    }

    /// 发出调用并等结果：`(返回值, 抛出的异常（没有时为 0）)`。线程恢复过，调用结束后重新取帧 ID。
    fn raw_invoke(&mut self, cx: &mut Cx, invoke: &Invoke) -> anyhow::Result<(Value, u64)> {
        self.check_deadline(cx)?;
        let deadline = Instant::now() + INVOKE_TIMEOUT;
        let deadline = cx
            .fragment
            .as_ref()
            .map_or(deadline, |fragment| fragment.deadline.min(deadline));
        let result = self.invoke_until(cx, invoke, deadline)?;
        // 时限到了以后才返回的也算超时，哪怕这是片段的最后一步
        self.check_deadline(cx)?;
        Ok(result)
    }

    fn invoke_until(
        &mut self,
        cx: &mut Cx,
        invoke: &Invoke,
        deadline: Instant,
    ) -> anyhow::Result<(Value, u64)> {
        let vm = cx.vm.clone();
        let thread = cx.frame.thread;
        let depth_before = vm.frames(thread, 0, -1)?.len();
        let pending = vm.start_invoke(invoke)?;
        self.invoking = Some(thread);
        let mut abort_step = None;
        let result = self.wait_invoke(
            &vm,
            pending,
            thread,
            depth_before,
            deadline,
            &mut abort_step,
        );
        self.invoking = None;
        if result.is_err() {
            self.forget_consumed_step();
        }
        self.refresh_frames(&vm, thread, Some(&mut cx.frame));
        let data = result.map_err(|err| {
            if jdwp::is_error(&err, jdwp::error_code::INVALID_THREAD)
                || jdwp::is_error(&err, jdwp::error_code::THREAD_NOT_SUSPENDED)
            {
                anyhow::anyhow!(trs!("只能在因为断点、单步或异常停下的线程上调用方法（暂停的线程不行）", "Methods can only be called on a thread stopped by a breakpoint, a step or an exception (not on a paused thread)"))
            } else {
                err
            }
        })?;
        let result = vm.invoke_result(&data)?;
        if let Some(request) = abort_step {
            self.finish_abort(cx, request, result.1);
        }
        Ok(result)
    }

    /// 打断过的调用返回之后收尾。方法自己返回了的话异常可能还没投递，用一次调用接住，
    /// 免得抛进程序自己的代码。
    fn finish_abort(&mut self, cx: &mut Cx, step: i32, exception: u64) {
        if Some(exception) != self.abort_exception {
            if let Err(err) = self.new_abort_exception(cx) {
                tracing::debug!("接住没有投递的中止异常失败: {err:#}");
            }
        }
        let _ = cx.vm.clear_event(event_kind::SINGLE_STEP, step);
    }

    /// 没能打断、不再等的调用后来返回了：收尾，线程又能求值和单步。
    pub(crate) fn settle_abandoned_calls(&mut self) {
        for call in std::mem::take(&mut self.abandoned_calls) {
            let reply = match call.pending.rx.try_recv() {
                Ok(reply) => reply,
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    self.abandoned_calls.push(call);
                    continue;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => continue,
            };
            let Some(vm) = self.vm.clone() else { return };
            let Ok(frame) = self.top_frame(&vm, call.thread) else {
                continue;
            };
            let mut cx = Cx::new(vm.clone(), frame, true);
            self.refresh_frames(&vm, call.thread, Some(&mut cx.frame));
            let exception = reply_result(reply)
                .and_then(|data| vm.invoke_result(&data))
                .map_or(0, |(_, exception)| exception);
            self.finish_abort(&mut cx, call.step, exception);
        }
    }

    /// 等调用的回复。期间被调用线程的事件就地处理（不停下，接着执行），别的事件留到之后处理；
    /// 到 `deadline` 还没返回就打断被调用的方法。
    fn wait_invoke(
        &mut self,
        vm: &Rc<Vm>,
        pending: jdwp::PendingReply,
        thread: u64,
        depth_before: usize,
        mut deadline: Instant,
        abort_step: &mut Option<i32>,
    ) -> anyhow::Result<Vec<u8>> {
        let events = self.events_rx.clone();
        let mut aborted = false;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            crossbeam_channel::select! {
                recv(pending.rx) -> reply => {
                    return match reply {
                        Ok(reply) => reply_result(reply),
                        Err(_) => bail!(jdwp::disconnected()),
                    };
                }
                recv(events) -> event => match event {
                    Ok(JdwpEvent::Composite(data)) => match vm.parse_events(&data) {
                        Ok(set) if set.events.iter().any(|e| e.thread() == Some(thread)) => {
                            self.handle_event_set(vm, set);
                        }
                        _ => self.deferred.push_back(JdwpEvent::Composite(data)),
                    },
                    Ok(JdwpEvent::Closed) | Err(_) => {
                        self.deferred.push_back(JdwpEvent::Closed);
                        vm.connection().forget(pending.id);
                        bail!(jdwp::disconnected());
                    }
                },
                default(left) => {
                    if aborted {
                        match *abort_step {
                            Some(step) => {
                                self.abandoned_calls.push(AbandonedCall {
                                    pending,
                                    thread,
                                    step,
                                });
                            }
                            None => vm.connection().forget(pending.id),
                        }
                        bail!(
                            tr!("方法调用超时（{} 秒内没有返回），也没能中止：线程还在执行被调用的方法", "The method call timed out (no return within {} seconds) and could not be aborted: the thread is still running the called method",
                            INVOKE_TIMEOUT.as_secs()));
                    }
                    aborted = true;
                    *abort_step = self.abort_invoke(vm, thread, depth_before);
                    deadline = Instant::now() + ABORT_TIMEOUT;
                }
            }
        }
    }

    /// 让还在执行的被调用方法抛出异常退出。先挂起线程确认调用还没返回（栈比调用前深），
    /// 免得把异常抛进程序自己的代码里。
    ///
    /// 线程停在事件里时，JDWP 把异常留到这个事件处理完、也就是程序继续运行时才投递，被调用的方法
    /// 打断不了；方法里再发生一个事件，它处理完就会投递，所以同时请求一次单步。返回单步的请求号。
    fn abort_invoke(&mut self, vm: &Vm, thread: u64, depth_before: usize) -> Option<i32> {
        let throwable = self.abort_exception?;
        vm.thread_suspend(thread).ok()?;
        let mut step = None;
        let running = vm
            .frames(thread, 0, -1)
            .is_ok_and(|frames| frames.len() > depth_before);
        if running {
            if let Err(err) = vm.thread_stop(thread, throwable) {
                tracing::debug!("中止求值调用失败: {err:#}");
            } else {
                step = request_step(vm, thread)
                    .inspect_err(|err| tracing::debug!("请求投递中止异常的单步失败: {err:#}"))
                    .ok();
            }
        }
        let _ = vm.thread_resume(thread);
        step
    }

    /// 求值调用或热替换之后，按栈深更新帧 ID 和位置。
    pub(crate) fn refresh_frames(&mut self, vm: &Vm, thread: u64, current: Option<&mut FrameRef>) {
        let frames = vm.frames(thread, 0, -1).unwrap_or_default();
        if let Some(stack) = self.stacks.get_mut(&thread) {
            match crate::session::StepOrigin::new(&frames) {
                Some(now) => *stack = now,
                None => drop(self.stacks.remove(&thread)),
            }
        }
        // 求值时照旧保留没能刷新的帧。热替换后旧 ID 可能指向新方法，不能再用。
        let keep_missing = current.is_some();
        let update = |frame: &mut FrameRef| {
            if frame.thread == thread {
                let Some((id, location)) = frames.get(frame.depth as usize) else {
                    return keep_missing;
                };
                frame.frame = *id;
                frame.location = *location;
            }
            true
        };
        self.frames.retain(|_, frame| update(frame));
        self.vars.retain(|_, var| match var {
            VarRef::Locals(frame) => update(frame),
            _ => true,
        });
        if let Some(frame) = current {
            update(frame);
        }
    }

    /// 调用对象的无参实例方法 `name`（签名 `signature`），按运行时类型分派。
    pub(crate) fn call_no_arg(
        &mut self,
        cx: &mut Cx,
        object: u64,
        name: &str,
        signature: &str,
    ) -> anyhow::Result<Value> {
        let vm = cx.vm.clone();
        let class = vm.object_type(object)?;
        let (declaring, method) = self
            .methods_named(&vm, class, name)?
            .into_iter()
            .find(|(_, m)| m.signature == signature && !m.is_static())
            .with_context(|| tr!("找不到方法 `{name}`", "Cannot find method `{name}`"))?;
        self.invoke(
            cx,
            Invoke::Instance {
                object,
                class: declaring,
                thread: cx.frame.thread,
                method: method.id,
                args: Vec::new(),
                nonvirtual: false,
            },
        )
    }

    /// 摘要显示（悬停求值里的字符串连接用）。
    fn describe_value(&self, vm: &Vm, value: &Value, declared: Option<&str>) -> String {
        self.describe(vm, value, declared).value
    }
}

fn check_array_bounds(vm: &Vm, array: u64, index: i32) -> anyhow::Result<()> {
    let len = vm.array_length(array)?;
    anyhow::ensure!(
        (0..len).contains(&index),
        "java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {len}"
    );
    Ok(())
}

/// 拆箱：包装类型对象的 `value` 字段；不是包装类型时返回 `None`。
fn unbox(vm: &Vm, id: u64) -> anyhow::Result<Option<Value>> {
    let class = vm.object_type(id)?;
    let signature = vm.class_signature(class)?;
    if eval::unboxed_tag(&signature).is_none() {
        return Ok(None);
    }
    let Some((_, field)) = find_field(vm, class, "value")? else {
        return Ok(None);
    };
    Ok(vm.object_values(id, &[field.id])?.first().copied())
}

/// 已加载（且已准备好）的类。
pub(crate) fn loaded_class(vm: &Vm, signature: &str) -> anyhow::Result<Option<u64>> {
    let classes = vm.classes_by_signature(signature)?;
    Ok(classes
        .iter()
        .find(|(_, _, status)| status & jdwp::CLASS_STATUS_PREPARED != 0)
        .or(classes.first())
        .map(|(_, id, _)| *id))
}

/// 限定名的各种二进制名写法：原样，然后从右往左把点换成 `$`（`java.util.Map.Entry` →
/// `java.util.Map$Entry`）。
fn binary_name_variants(name: &str) -> Vec<String> {
    let mut variants = vec![name.to_owned()];
    let mut current = name.to_owned();
    while let Some(i) = current.rfind('.') {
        current.replace_range(i..=i, "$");
        variants.push(current.clone());
    }
    variants
}

/// Loaded reference-type identities, rather than textual signatures, so
/// different class loaders cannot turn a different interface into this one.
fn supertype_ids(vm: &Vm, class: u64) -> anyhow::Result<Vec<u64>> {
    let mut types = vm.class_chain(class)?;
    let mut seen: HashSet<u64> = types.iter().copied().collect();
    let mut index = 0;
    while index < types.len() {
        for &interface in vm.interfaces(types[index])?.iter() {
            if seen.insert(interface) {
                types.push(interface);
            }
        }
        index += 1;
    }
    Ok(types)
}

fn has_supertype_id(vm: &Vm, class: u64, target: u64) -> anyhow::Result<bool> {
    Ok(supertype_ids(vm, class)?.contains(&target))
}

/// 类型是否是 `target` 的子类型（`class` 和 `signature` 是同一个类型）。
pub(crate) fn is_subtype(
    vm: &Vm,
    class: u64,
    signature: &str,
    target: &str,
) -> anyhow::Result<bool> {
    if signature == target || target == OBJECT {
        return Ok(true);
    }
    if let Some(component) = signature.strip_prefix('[') {
        return array_component_is_subtype(vm, component, target);
    }
    let mut types = vm.class_chain(class)?;
    let mut seen: HashSet<u64> = types.iter().copied().collect();
    let mut i = 0;
    while i < types.len() {
        if vm.class_signature(types[i])? == target {
            return Ok(true);
        }
        for &interface in vm.interfaces(types[i])?.iter() {
            if seen.insert(interface) {
                types.push(interface);
            }
        }
        i += 1;
    }
    Ok(false)
}

/// Array subtyping depends on the component descriptor, not whether this
/// particular array class has been loaded. A typed null can therefore use
/// the same covariance rules as a materialized array, including nested
/// primitive arrays.
fn array_component_is_subtype(vm: &Vm, component: &str, target: &str) -> anyhow::Result<bool> {
    if matches!(
        target,
        OBJECT | "Ljava/lang/Cloneable;" | "Ljava/io/Serializable;"
    ) {
        return Ok(true);
    }
    let Some(target_component) = target.strip_prefix('[') else {
        return Ok(false);
    };
    if component == target_component {
        return Ok(true);
    }
    if is_primitive_signature(component) || is_primitive_signature(target_component) {
        return Ok(false);
    }
    if let Some(nested) = component.strip_prefix('[') {
        return array_component_is_subtype(vm, nested, target_component);
    }
    if target_component == OBJECT {
        return Ok(true);
    }
    match loaded_class(vm, component)? {
        Some(component_class) => is_subtype(vm, component_class, component, target_component),
        None => Ok(false),
    }
}

/// 内部类实例的外层实例链（`this$0` 字段）。
pub(crate) fn outer_instances(vm: &Vm, object: u64) -> Vec<u64> {
    let mut out = Vec::new();
    let mut current = object;
    while out.len() < 16 {
        let Ok(class) = vm.object_type(current) else {
            break;
        };
        let Ok(fields) = vm.fields(class) else { break };
        let Some(field) = fields
            .iter()
            .find(|f| f.name.starts_with("this$") && !f.is_static())
        else {
            break;
        };
        match vm
            .object_values(current, &[field.id])
            .ok()
            .and_then(|values| values.first().and_then(Value::object_id))
        {
            Some(outer) => {
                out.push(outer);
                current = outer;
            }
            None => break,
        }
    }
    out
}

/// 当前类和它的外层类（按 `$` 拆二进制名，已加载的）。
pub(crate) fn enclosing_classes(vm: &Vm, class: u64) -> Vec<u64> {
    let mut out = vec![class];
    let Ok(signature) = vm.class_signature(class) else {
        return out;
    };
    let mut name = signature.trim_end_matches(';').to_owned();
    while let Some(i) = name.rfind('$') {
        name.truncate(i);
        if let Ok(Some(outer)) = loaded_class(vm, &format!("{name};")) {
            out.push(outer);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_names() {
        assert_eq!(
            binary_name_variants("java.util.Map.Entry"),
            vec![
                "java.util.Map.Entry",
                "java.util.Map$Entry",
                "java.util$Map$Entry",
                "java$util$Map$Entry"
            ]
        );
        assert_eq!(binary_name_variants("Foo"), vec!["Foo"]);
    }
}
