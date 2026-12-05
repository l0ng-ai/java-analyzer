//! Spring AOP 的 pointcut 解析与匹配（第一个切片）。
//!
//! 这一层不依赖数据库：集成层实现 [`JoinPointContext`]（用 `hir` 的类型和注解信息），把
//! `@Pointcut` / advice 注解里的字符串交给 [`parse`]，再用 [`Pointcuts`] 展开具名引用，最后对
//! 每个方法调用 [`Pointcut::matches`]：
//!
//! ```
//! use ide::aop::{parse, JoinPointContext, Pointcuts};
//!
//! fn matches(text: &str, aspect: &str, join_point: &impl JoinPointContext) -> bool {
//!     let Ok(pointcut) = parse(text) else {
//!         return false;
//!     };
//!     let Ok(pointcut) = Pointcuts::new(aspect).resolve(&pointcut) else {
//!         return false;
//!     };
//!     pointcut.matches(join_point)
//! }
//! ```
//!
//! [`parse`] 只接受本切片支持的设计符：`execution(...)`、`within(...)`、`@annotation(...)`、
//! `@within(...)`、具名 pointcut 引用、`&&` / `||` / `!` 和括号。出现其它设计符（`args`、
//! `this`、`target`、`bean`、`cflow`、`@args` 等，见 [`PointcutError::UnsupportedDesignator`]）
//! 时整个表达式返回错误：调用方应当整条 advice 都不显示标记，而不是部分匹配或静默当作不匹配。
//!
//! # 匹配语义
//!
//! 只有方法连接点：构造器和静态初始化块不在本切片的范围里，集成层不要为它们构造上下文。
//!
//! - `execution([修饰符] 返回类型 声明类型.方法名(参数) [throws ...])`：修饰符、返回类型和
//!   `throws` 只做语法接受，不参与匹配（第一个切片只看声明类型、方法名和参数）。声明类型可以
//!   省略，此时等价于 `*`。`*` 在一个名字段内匹配任意字符（`com.example.*Service`）；`..`
//!   匹配任意多个名字段或参数；`+` 表示该类型或它的子类型（通过
//!   [`JoinPointContext::is_subtype`]）。`()` 表示没有参数，`(..)` 表示任意个，`(*)` 表示
//!   恰好一个任意类型，也可以写具体的类型模式和 `..`。参数和返回类型支持数组：`String[]`、
//!   `byte[]`、`String...`（`...` 按一维数组），多维数组按维数比较；`(*)` 也匹配数组。
//! - `within(...)`：方法的声明类型匹配类型模式。
//! - `@annotation(...)`：方法本身直接带有该注解；`@within(...)`：声明类型直接带有该注解。
//!   这一层只检查 [`JoinPointContext`] 给出的直接声明，不模拟运行时 / 继承语义，`@Inherited`
//!   也不考虑；需要时由集成层的上下文决定。注解类型名比较区分大小写。集成层用
//!   [`Pointcut::annotation_types`] 检查模式里的非通配符名字：解析不到注解类型时整条 advice
//!   不匹配，避免退化成按简单名匹配别的包里的同名注解。
//!
//! 类型模式按点分段匹配。带点的模式与点分的全限定名比较；不带点的模式（例如
//! `within(Checkout)`、`@annotation(Loggable)`）只与全限定名的最后一段比较。集成层应提供
//! 全限定名。`execution` 的声明类型和参数类型、`within` 的类型、注解模式都遵循这条规则。
//! 注解类型不能继承，所以注解模式里的 `+` 没有额外含义；`+` 的基类型里带通配符时也只按名字
//! 模式匹配，不查子类型。
//!
//! # 具名引用
//!
//! [`Pointcut::Reference`] 保存 `name()` / `Type.name()` / 全限定名。解析顺序：单段名字先找
//! 当前切面类里的 `@Pointcut`，再按 `Type.name()`（简单类名）或全限定名找别的类；被引用表达式
//! 里的单段引用在它自己的声明类里解析。引用链会展开；未解析、有歧义或成环的引用返回错误
//! （这条 advice 不显示标记）。[`Pointcut::matches`] 要求先调用 [`Pointcuts::resolve`]，残留的
//! [`Pointcut::Reference`] 视为不匹配，调用方不要依赖这种行为。
//!
//! 解析只做语法检查和设计符白名单，不做任何猜测；不支持的写法和语法错误都返回
//! [`PointcutError`]。

use std::collections::HashMap;

mod parser;

pub use parser::parse;

/// pointcut 解析或具名引用展开时的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PointcutError {
    /// 本切片不支持的 designator；`@` 开头的名字带 `@`（例如 `@args`）。
    ///
    /// 出现任何一种时整条 advice 都不应产生标记。
    UnsupportedDesignator(String),
    /// 语法错误；`offset` 是输入里的字节位置。
    Malformed { offset: usize, message: String },
    /// 具名 pointcut 引用找不到定义。
    UnresolvedReference(String),
    /// 具名 pointcut 引用的简单类名在不同包里重名，无法确定是哪一个。
    AmbiguousReference(String),
    /// 具名 pointcut 引用成环。
    CyclicReference(String),
}

impl std::fmt::Display for PointcutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PointcutError::UnsupportedDesignator(name) => {
                write!(f, "unsupported pointcut designator `{name}`")
            }
            PointcutError::Malformed { offset, message } => {
                write!(f, "malformed pointcut at byte {offset}: {message}")
            }
            PointcutError::UnresolvedReference(reference) => {
                write!(f, "unresolved named pointcut `{reference}`")
            }
            PointcutError::AmbiguousReference(reference) => {
                write!(f, "ambiguous named pointcut `{reference}`")
            }
            PointcutError::CyclicReference(reference) => {
                write!(f, "cyclic named pointcut reference `{reference}`")
            }
        }
    }
}

impl std::error::Error for PointcutError {}

/// 解析后的 pointcut 表达式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pointcut {
    And(Box<Pointcut>, Box<Pointcut>),
    Or(Box<Pointcut>, Box<Pointcut>),
    Not(Box<Pointcut>),
    Execution(ExecutionPattern),
    Within(TypePattern),
    /// `@annotation(...)`：方法上的注解。
    MethodAnnotation(TypePattern),
    /// `@within(...)`：声明类型上的注解。
    TypeAnnotation(TypePattern),
    /// 具名 `@Pointcut` 引用，先经 [`Pointcuts::resolve`] 展开。
    Reference(PointcutRef),
}

impl Pointcut {
    /// 把 `@annotation` / `@within` 里的类型名换写成 `resolve` 给出的名字（通常是全限定名）。
    ///
    /// 集成层按声明这个表达式的切面（或 `@Pointcut` 方法所在的类）的 import / 作用域解析，
    /// 这样 `@annotation(Loggable)` 只匹配 import 指向的那个注解，不会匹配别的包里同名的注解。
    /// `resolve` 返回 `None` 时保留原来的名字；带通配符的模式一般应当返回 `None`。解析不了的
    /// 名字是否让整条 advice 失效由集成层决定（见 [`Pointcut::annotation_types`]）。
    pub fn resolve_annotation_types(&self, resolve: &dyn Fn(&str) -> Option<String>) -> Pointcut {
        match self {
            Pointcut::And(left, right) => Pointcut::And(
                Box::new(left.resolve_annotation_types(resolve)),
                Box::new(right.resolve_annotation_types(resolve)),
            ),
            Pointcut::Or(left, right) => Pointcut::Or(
                Box::new(left.resolve_annotation_types(resolve)),
                Box::new(right.resolve_annotation_types(resolve)),
            ),
            Pointcut::Not(inner) => {
                Pointcut::Not(Box::new(inner.resolve_annotation_types(resolve)))
            }
            Pointcut::MethodAnnotation(pattern) => {
                Pointcut::MethodAnnotation(pattern.resolve_name(resolve))
            }
            Pointcut::TypeAnnotation(pattern) => {
                Pointcut::TypeAnnotation(pattern.resolve_name(resolve))
            }
            Pointcut::Execution(_) | Pointcut::Within(_) | Pointcut::Reference(_) => self.clone(),
        }
    }

    /// 收集 `@annotation` / `@within` 里的类型名（不含结尾 `+` 和数组后缀）。
    ///
    /// 集成层在匹配前检查这些名字：带通配符的按文本匹配，其余的必须能解析到注解类型，
    /// 否则整条 advice 不匹配。`@Pointcut` 定义里的名字同样适用。
    pub fn annotation_types(&self) -> Vec<&str> {
        fn collect<'a>(pointcut: &'a Pointcut, out: &mut Vec<&'a str>) {
            match pointcut {
                Pointcut::And(left, right) | Pointcut::Or(left, right) => {
                    collect(left, out);
                    collect(right, out);
                }
                Pointcut::Not(inner) => collect(inner, out),
                Pointcut::MethodAnnotation(pattern) | Pointcut::TypeAnnotation(pattern) => {
                    out.push(pattern.as_str());
                }
                Pointcut::Execution(_) | Pointcut::Within(_) | Pointcut::Reference(_) => {}
            }
        }
        let mut out = Vec::new();
        collect(self, &mut out);
        out
    }

    /// 判断一个方法连接点是否匹配。
    ///
    /// 含具名引用的表达式必须先经 [`Pointcuts::resolve`] 展开；残留的引用没有解析环境，这里
    /// 只返回 `false`，调用方应当把展开错误当作整条 advice 不匹配。
    pub fn matches(&self, ctx: &impl JoinPointContext) -> bool {
        match self {
            Pointcut::And(left, right) => left.matches(ctx) && right.matches(ctx),
            Pointcut::Or(left, right) => left.matches(ctx) || right.matches(ctx),
            Pointcut::Not(inner) => !inner.matches(ctx),
            Pointcut::Execution(pattern) => pattern.matches(ctx),
            Pointcut::Within(pattern) => pattern.matches(ctx.declaring_type(), ctx),
            Pointcut::MethodAnnotation(pattern) => ctx
                .method_annotations()
                .iter()
                .any(|name| pattern.matches_text(name)),
            Pointcut::TypeAnnotation(pattern) => ctx
                .type_annotations()
                .iter()
                .any(|name| pattern.matches_text(name)),
            Pointcut::Reference(_) => false,
        }
    }
}

/// 方法连接点需要的信息（集成层用 `hir` 实现）。
///
/// 类型名使用点分的全限定名（`com.example.Checkout`），泛型实参不参与匹配。只有方法连接点：
/// 构造器和静态初始化块不要构造上下文。
pub trait JoinPointContext {
    /// 方法声明所在的类型。
    fn declaring_type(&self) -> &str;

    /// 方法名。
    fn method_name(&self) -> &str;

    /// 形参类型；可变参数按数组类型给出。
    fn param_types(&self) -> &[String];

    /// 方法上直接声明的注解类型。
    ///
    /// 只报告直接写在方法上的注解，不要展开元注解或继承；比较区分大小写。
    fn method_annotations(&self) -> &[String];

    /// 声明类型上直接声明的注解类型。
    ///
    /// 只报告直接写在类型上的注解：不模拟 `@Inherited`，也不看父类 / 接口。
    fn type_annotations(&self) -> &[String];

    /// `type_name` 与 `of_type_name` 相同，或是它的子类型。
    ///
    /// `of_type_name` 是模式里的类型名，可能是全限定名，也可能是简单名（模式不带点时）。
    /// 集成层按自己的名字解析规则找到候选类型；简单名有多个同名类型时，其中任意一个在继承
    /// 关系上成立即可。
    fn is_subtype(&self, type_name: &str, of_type_name: &str) -> bool;
}

/// 类型名模式（`within` 的实参、`@annotation` / `@within` 的实参、`execution` 的声明类型、
/// 参数类型和返回类型）。
///
/// 按 `.` 分段；`*` 在一个名字段内匹配任意字符，`..` 匹配任意多个名字段。结尾的 `[]` / `...`
/// 表示数组类型（`[]` 可以重复，`...` 算一维），`String[]` 和 `String...` 都能匹配按数组给出的
/// 实际类型；单独的 `*` 也匹配数组。结尾的 `+` 表示“该类型或它的子类型”，匹配时通过
/// [`JoinPointContext::is_subtype`]；基类型模式里带通配符时只按名字模式匹配，不查子类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePattern {
    /// 不含结尾 `+` 和数组后缀的模式文本。
    text: String,
    /// 按 `.` 切开的段，`..` 是单独的一段。
    segments: Vec<String>,
    /// 数组维数（`String[]` 是 1，`int[][]` 是 2）。
    array: usize,
    subtype: bool,
}

impl TypePattern {
    fn new(text: &str) -> Option<TypePattern> {
        let (text, subtype) = match text.strip_suffix('+') {
            Some(base) => (base, true),
            None => (text, false),
        };
        let (text, array) = split_array_suffix(text);
        if text.is_empty() || text.contains('+') {
            return None;
        }
        Some(TypePattern {
            text: text.to_string(),
            segments: split_type_pattern(text)?,
            array,
            subtype,
        })
    }

    /// 不含结尾 `+` 和数组后缀的模式文本。
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// 是否带结尾的 `+`。
    pub fn is_subtype_pattern(&self) -> bool {
        self.subtype
    }

    /// 名字模式匹配；`name` 是点分的全限定名或简单名。
    fn matches(&self, name: &str, ctx: &impl JoinPointContext) -> bool {
        if self.matches_text(name) {
            return true;
        }
        self.subtype
            && self.array == 0
            && self.segments.iter().all(|s| s != ".." && !s.contains('*'))
            && ctx.is_subtype(name, &self.text)
    }

    /// 用 `resolve` 给出的名字替换模式文本；解析失败时保持原样。
    fn resolve_name(&self, resolve: &dyn Fn(&str) -> Option<String>) -> TypePattern {
        let Some(resolved) = resolve(&self.text) else {
            return self.clone();
        };
        match TypePattern::new(&resolved) {
            Some(mut pattern) => {
                pattern.subtype = self.subtype;
                pattern.array = self.array;
                pattern
            }
            None => self.clone(),
        }
    }

    /// 只按名字匹配，不查子类型。
    fn matches_text(&self, name: &str) -> bool {
        let (name, array) = split_array_suffix(name);
        match (self.array, array) {
            (pattern, actual) if pattern == actual => {}
            // `(*)` 这类任意一个参数的模式也匹配数组
            (0, _) if self.segments.len() == 1 && self.segments[0] == "*" => {}
            _ => return false,
        }
        if self.segments.len() == 1 && name.contains('.') {
            // 不带点的模式只和全限定名的最后一段比较
            let simple = name.rsplit('.').next().unwrap_or(name);
            segments_match(&self.segments, simple)
        } else {
            segments_match(&self.segments, name)
        }
    }
}

/// 去掉结尾的 `[]` / `...`，返回基类型和数组维数。
fn split_array_suffix(text: &str) -> (&str, usize) {
    let mut text = text;
    let mut dimensions = 0;
    loop {
        if let Some(base) = text.strip_suffix("[]") {
            text = base;
            dimensions += 1;
        } else if let Some(base) = text.strip_suffix("...") {
            text = base;
            dimensions += 1;
            break;
        } else {
            break;
        }
    }
    (text, dimensions)
}

/// 把类型模式按 `.` 切开，`..` 单独成段。空段、末尾点、连续 `..` 和非法字符都算错误。
fn split_type_pattern(text: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '.' if chars.get(i + 1) == Some(&'.') => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                if segments.last().is_some_and(|segment| segment == "..") {
                    return None;
                }
                segments.push("..".to_string());
                i += 2;
            }
            '.' => {
                if current.is_empty() {
                    return None;
                }
                segments.push(std::mem::take(&mut current));
                i += 1;
            }
            c => {
                current.push(c);
                i += 1;
            }
        }
    }
    if current.is_empty() {
        return None;
    }
    segments.push(current);
    if !segments.iter().all(|segment| is_name_segment(segment)) {
        return None;
    }
    Some(segments)
}

fn is_name_segment(segment: &str) -> bool {
    segment == ".."
        || segment
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$' || c == '*')
}

fn segments_match(pattern: &[String], name: &str) -> bool {
    let name: Vec<&str> = name.split('.').collect();
    match_segments(pattern, &name)
}

/// 按名字段匹配，`..` 匹配任意个（包括零个）名字段。
fn match_segments(pattern: &[String], name: &[&str]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((first, rest)) if first == ".." => {
            (0..=name.len()).any(|i| match_segments(rest, &name[i..]))
        }
        Some((first, rest)) => name.split_first().is_some_and(|(segment, tail)| {
            wildcard_matches(first, segment) && match_segments(rest, tail)
        }),
    }
}

/// 只有 `*` 的 glob：`*` 在一个名字段内匹配任意字符（包括空串）。
fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star = None;
    let mut star_text = 0;
    while t < text.len() {
        if p < pattern.len() && pattern[p] != '*' && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            star_text = t;
        } else if let Some(s) = star {
            p = s + 1;
            star_text += 1;
            t = star_text;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// `execution(...)` 的模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPattern {
    /// 返回类型模式；第一个切片只做语法接受，不参与匹配。
    pub return_type: TypePattern,
    /// 声明类型模式；签名里省略声明类型时是 `*`。
    pub declaring_type: TypePattern,
    /// 方法名模式，`*` 匹配任意字符。
    pub method_name: String,
    pub params: ParamPattern,
}

impl ExecutionPattern {
    fn matches(&self, ctx: &impl JoinPointContext) -> bool {
        self.declaring_type.matches(ctx.declaring_type(), ctx)
            && wildcard_matches(&self.method_name, ctx.method_name())
            && self.params.matches(ctx.param_types(), ctx)
    }
}

/// `execution` 的参数列表模式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamPattern {
    /// `(..)`：任意个参数，包括零个。
    Any,
    /// 逗号分隔的列表；`()` 是空列表。
    List(Vec<Param>),
}

/// 参数列表里的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Param {
    /// `..`：任意多个参数（包括零个）。
    AnySequence,
    /// 一个参数的类型模式。
    Type(TypePattern),
}

impl ParamPattern {
    fn matches(&self, actual: &[String], ctx: &impl JoinPointContext) -> bool {
        match self {
            ParamPattern::Any => true,
            ParamPattern::List(items) => match_params(items, actual, ctx),
        }
    }
}

fn match_params(items: &[Param], actual: &[String], ctx: &impl JoinPointContext) -> bool {
    match items.split_first() {
        None => actual.is_empty(),
        Some((Param::AnySequence, rest)) => {
            (0..=actual.len()).any(|i| match_params(rest, &actual[i..], ctx))
        }
        Some((Param::Type(pattern), rest)) => actual.split_first().is_some_and(|(first, tail)| {
            pattern.matches(first, ctx) && match_params(rest, tail, ctx)
        }),
    }
}

/// 具名 pointcut 引用：`name()`、`Type.name()` 或 `com.example.Type.name()`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PointcutRef {
    /// 点分的各段，最后一段是 pointcut 名。
    segments: Vec<String>,
}

impl PointcutRef {
    /// 点分的各段。
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// pointcut 名（最后一段）。
    pub fn name(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or_default()
    }

    /// 声明它的类型（除最后一段以外的部分）；单段引用没有类型。
    pub fn type_name(&self) -> Option<String> {
        (self.segments.len() > 1).then(|| self.segments[..self.segments.len() - 1].join("."))
    }
}

impl std::fmt::Display for PointcutRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}()", self.segments.join("."))
    }
}

/// 参与具名引用展开的 `@Pointcut` 定义。
///
/// 集成层把工作区（至少是 advice 所在的切面和它引用的切面）里的每个 `@Pointcut` 方法解析成
/// [`Pointcut`] 后插入：键是声明它的类型全限定名和 pointcut 名。
#[derive(Debug, Clone)]
pub struct Pointcuts {
    /// 当前切面的全限定名：单段引用先在这里找。
    aspect: String,
    entries: HashMap<(String, String), Pointcut>,
}

impl Pointcuts {
    /// `aspect` 是当前切面的全限定名。
    pub fn new(aspect: impl Into<String>) -> Pointcuts {
        Pointcuts {
            aspect: aspect.into(),
            entries: HashMap::new(),
        }
    }

    /// 加入一个 `@Pointcut` 定义；同一个类里的同名定义（Java 里不应该存在）后者覆盖前者。
    pub fn insert(
        &mut self,
        owner: impl Into<String>,
        name: impl Into<String>,
        pointcut: Pointcut,
    ) {
        self.entries.insert((owner.into(), name.into()), pointcut);
    }

    /// 解析并展开所有具名引用，返回可以用于匹配的表达式。
    ///
    /// 未解析、有歧义或成环时返回错误；调用方应把这条 advice 整体丢弃（不显示标记）。
    pub fn resolve(&self, pointcut: &Pointcut) -> Result<Pointcut, PointcutError> {
        let mut stack = Vec::new();
        self.resolve_in(pointcut, &self.aspect, &mut stack)
    }

    fn resolve_in(
        &self,
        pointcut: &Pointcut,
        owner: &str,
        stack: &mut Vec<(String, String)>,
    ) -> Result<Pointcut, PointcutError> {
        Ok(match pointcut {
            Pointcut::And(left, right) => Pointcut::And(
                Box::new(self.resolve_in(left, owner, stack)?),
                Box::new(self.resolve_in(right, owner, stack)?),
            ),
            Pointcut::Or(left, right) => Pointcut::Or(
                Box::new(self.resolve_in(left, owner, stack)?),
                Box::new(self.resolve_in(right, owner, stack)?),
            ),
            Pointcut::Not(inner) => Pointcut::Not(Box::new(self.resolve_in(inner, owner, stack)?)),
            Pointcut::Execution(pattern) => Pointcut::Execution(pattern.clone()),
            Pointcut::Within(pattern) => Pointcut::Within(pattern.clone()),
            Pointcut::MethodAnnotation(pattern) => Pointcut::MethodAnnotation(pattern.clone()),
            Pointcut::TypeAnnotation(pattern) => Pointcut::TypeAnnotation(pattern.clone()),
            Pointcut::Reference(reference) => {
                let (entry_owner, name) = self.lookup(reference, owner)?;
                let key = (entry_owner.clone(), name.clone());
                if stack.contains(&key) {
                    return Err(PointcutError::CyclicReference(reference.to_string()));
                }
                let Some(body) = self.entries.get(&key) else {
                    return Err(PointcutError::UnresolvedReference(reference.to_string()));
                };
                stack.push(key);
                let resolved = self.resolve_in(body, &entry_owner, stack);
                stack.pop();
                resolved?
            }
        })
    }

    /// 引用指向的 `(声明类型, pointcut 名)`。
    fn lookup(
        &self,
        reference: &PointcutRef,
        owner: &str,
    ) -> Result<(String, String), PointcutError> {
        let name = reference.name();
        let Some(type_name) = reference.type_name() else {
            let key = (owner.to_string(), name.to_string());
            return if self.entries.contains_key(&key) {
                Ok(key)
            } else {
                Err(PointcutError::UnresolvedReference(reference.to_string()))
            };
        };
        // 全限定名精确匹配优先；简单类名再按最后一段匹配。
        let exact: Vec<&str> = self
            .entries
            .keys()
            .filter(|(entry_owner, entry_name)| {
                entry_name == name && entry_owner.as_str() == type_name.as_str()
            })
            .map(|(entry_owner, _)| entry_owner.as_str())
            .collect();
        let candidates = if exact.is_empty() && !type_name.contains('.') {
            self.entries
                .keys()
                .filter(|(entry_owner, entry_name)| {
                    entry_name == name && entry_owner.rsplit('.').next() == Some(type_name.as_str())
                })
                .map(|(entry_owner, _)| entry_owner.as_str())
                .collect()
        } else {
            exact
        };
        match candidates.as_slice() {
            [] => Err(PointcutError::UnresolvedReference(reference.to_string())),
            [only] => Ok(((*only).to_string(), name.to_string())),
            _ => Err(PointcutError::AmbiguousReference(reference.to_string())),
        }
    }
}

#[cfg(test)]
mod tests;
