//! 哪些类的 Lombok 构造器可以确定：实参的个数或类型不对的构造器调用只在这些类上报（见
//! [`Modifiers::LOMBOK_KNOWN_CONSTRUCTORS`]）。
//!
//! 合成构造器时（[`crate::lombok`]）注解只按简单名匹配，参数和配置也有没建模的。这里反过来，只承认
//! 完全认得的写法，有一处不认得就当作不确定。清单按 Lombok 1.18.46 的行为核对过。
//!
//! 构建器和带构建器的类有哪些成员也用同样的办法确定（[`Known::Members`]，按 1.18.48 核对）。
//!
//! [`Modifiers::LOMBOK_KNOWN_CONSTRUCTORS`]: crate::data::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS

use std::cell::OnceCell;

use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{
    data::Import,
    lombok::{config_key, is_import},
};

/// 要确定的是 Lombok 往类里加的哪些成员。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Known {
    /// 有哪些构造器、各有哪些形参
    Constructors,
    /// 全部成员，包括方法叫什么（字段的访问器除外，它们还受 `lombok.accessors.*` 影响）
    Members,
    /// 成员类型（构建器、`Fields`）和静态工厂方法叫什么。没用 Lombok 的类也算确定
    Statics,
    /// 同 [`Known::Members`]，加上访问器和日志字段叫什么（[`may_add_unknown_members`]）。只用来看配置
    Names,
}

/// 生成构造器的注解。
pub const CONSTRUCTORS: &[&str] = &[
    "lombok.Data",
    "lombok.Value",
    "lombok.NoArgsConstructor",
    "lombok.RequiredArgsConstructor",
    "lombok.AllArgsConstructor",
    "lombok.Builder",
];

/// 类上不影响构造器的注解。
const ON_CLASS: &[&str] = &[
    "lombok.Getter",
    "lombok.Setter",
    "lombok.ToString",
    "lombok.EqualsAndHashCode",
    "lombok.With",
    "lombok.extern.apachecommons.CommonsLog",
    "lombok.extern.flogger.Flogger",
    "lombok.extern.java.Log",
    "lombok.extern.jbosslog.JBossLog",
    "lombok.extern.log4j.Log4j",
    "lombok.extern.log4j.Log4j2",
    "lombok.extern.slf4j.Slf4j",
    "lombok.extern.slf4j.XSlf4j",
];

/// 字段上认得的注解：`@NonNull` 让字段成为必需的，其余不影响构造器。Bean Validation 的 `@NotNull`
/// 不在 Lombok 的非空注解清单里。
const ON_FIELD: &[&str] = &[
    "lombok.NonNull",
    "lombok.Getter",
    "lombok.Setter",
    "lombok.With",
    "lombok.ToString.Exclude",
    "lombok.ToString.Include",
    "lombok.EqualsAndHashCode.Exclude",
    "lombok.EqualsAndHashCode.Include",
    "jakarta.validation.constraints.NotNull",
    "javax.validation.constraints.NotNull",
];

/// 类上、字段上和方法上不影响构造器的其他注解，只用于 [`Known::Constructors`]。
const ON_CLASS_FOR_COUNT: &[&str] = &["lombok.experimental.Accessors"];
const ON_FIELD_FOR_COUNT: &[&str] = &[
    "lombok.experimental.Accessors",
    "org.springframework.beans.factory.annotation.Value",
];
const ON_METHOD_FOR_COUNT: &[&str] = &[
    "lombok.SneakyThrows",
    "lombok.Synchronized",
    "lombok.experimental.Tolerate",
];

/// 可以用按需导入带进来的字段注解。
const ON_DEMAND: &[&str] = &[
    "jakarta/validation/constraints/NotNull",
    "javax/validation/constraints/NotNull",
    "org/springframework/beans/factory/annotation/Value",
];

/// Lombok 当作 `@NonNull` 的 `@NotNull` 所在的包（1.18.20 到 1.18.48 的都算）。
const NOT_NULL_PACKAGES: &[&str] = &[
    "com/google/firebase/database/annotations",
    "com/sun/istack",
    "com/sun/istack/internal",
    "com/unboundid/util",
    "org/codehaus/commons/nullanalysis",
    "org/jetbrains/annotations",
];

/// 只用于 [`Known::Members`]。类上另外认得的注解：这些生成构建器。
const SUPER_BUILDER: &[&str] = &["lombok.SuperBuilder", "lombok.experimental.SuperBuilder"];
/// 同上，这些不加成员。
const ON_CLASS_WITH_BUILDER: &[&str] = &[
    "lombok.experimental.FieldDefaults",
    "lombok.extern.jackson.Jacksonized",
];

/// 同上，字段上另外认得的注解。
const ON_FIELD_WITH_BUILDER: &[&str] = &[
    "lombok.Builder.Default",
    "lombok.Builder.ObtainVia",
    "lombok.Singular",
];

/// 只用于 [`may_add_unknown_members`]：另外认得的注解。它们不加成员，或者加的都合成了。
const ON_CLASS_FOR_NAMES: &[&str] = &[
    "lombok.CustomLog",
    "lombok.Generated",
    "lombok.SneakyThrows",
    "lombok.Synchronized",
    "lombok.experimental.Accessors",
    "lombok.experimental.StandardException",
    "lombok.experimental.UtilityClass",
];
const ON_MEMBER_FOR_NAMES: &[&str] = &[
    "lombok.Generated",
    "lombok.Locked",
    "lombok.Locked.Read",
    "lombok.Locked.Write",
    "lombok.experimental.Accessors",
    "lombok.experimental.NonFinal",
    "lombok.experimental.PackagePrivate",
];

/// Lombok 的注解的简单名（嵌套的也算）。叫这些名字而不在上面的清单里的注解都算不认得，
/// 不管来自哪里。
const LOMBOK_NAMES: &[&str] = &[
    "Accessors",
    "AllArgsConstructor",
    "Builder",
    "Cleanup",
    "CommonsLog",
    "CustomLog",
    "Data",
    "Default",
    "Delegate",
    "EqualsAndHashCode",
    "Exclude",
    "ExtensionMethod",
    "FieldDefaults",
    "FieldNameConstants",
    "Flogger",
    "Generated",
    "Getter",
    "Helper",
    "Include",
    "JBossLog",
    "Jacksonized",
    "Locked",
    "Log",
    "Log4j",
    "Log4j2",
    "NoArgsConstructor",
    "NonFinal",
    "ObtainVia",
    "PackagePrivate",
    "Read",
    "RequiredArgsConstructor",
    "Setter",
    "Singular",
    "Slf4j",
    "SneakyThrows",
    "StandardException",
    "SuperBuilder",
    "Synchronized",
    "ToString",
    "Tolerate",
    "UtilityClass",
    "Value",
    "With",
    "WithBy",
    "Wither",
    "Write",
    "XSlf4j",
];

/// 不影响构造器个数的 `lombok.config` 键（小写）；还有各个 `*.flagUsage`。
const CONFIG_KEYS: &[&str] = &[
    "config.stopbubbling",
    "lombok.accessors.capitalization",
    "lombok.accessors.chain",
    "lombok.accessors.fluent",
    "lombok.accessors.makefinal",
    "lombok.accessors.prefix",
    "lombok.addgeneratedannotation",
    "lombok.addjakartageneratedannotation",
    "lombok.addjavaxgeneratedannotation",
    "lombok.addlombokgeneratedannotation",
    "lombok.addsuppresswarnings",
    "lombok.anyconstructor.addconstructorproperties",
    "lombok.anyconstructor.suppressconstructorproperties",
    "lombok.copyableannotations",
    "lombok.equalsandhashcode.callsuper",
    "lombok.equalsandhashcode.donotusegetters",
    "lombok.extern.findbugs.addsuppressfbwarnings",
    "lombok.getter.noisprefix",
    "lombok.log.custom.declaration",
    "lombok.log.fieldisstatic",
    "lombok.log.fieldname",
    "lombok.nonnull.exceptiontype",
    "lombok.singular.auto",
    "lombok.singular.useguava",
    "lombok.tostring.callsuper",
    "lombok.tostring.donotusegetters",
    "lombok.tostring.includefieldnames",
    "lombok.tostring.onlyexplicitlyincluded",
];

/// 上面这些键里会改名字的，[`Known::Names`] 不认。
const NAME_KEYS: &[&str] = &[
    "lombok.accessors.capitalization",
    "lombok.accessors.fluent",
    "lombok.accessors.prefix",
    "lombok.getter.noisprefix",
    "lombok.log.fieldname",
];

/// 只影响方法、成员类型和字段常量的其他键，只用于 [`Known::Constructors`]。
const CONFIG_KEYS_FOR_COUNT: &[&str] = &[
    "lombok.builder.classname",
    "lombok.copyjacksonannotationstoaccessors",
    "lombok.fielddefaults.defaultprivate",
    "lombok.fieldnameconstants.innertypename",
    "lombok.fieldnameconstants.uppercase",
    "lombok.jacksonized.jacksonversion",
    "lombok.log.apachecommons.apiversion",
    "lombok.standardexception.addconstructorproperties",
];

/// 打开时才影响构造器的开关（小写），写成 `false` 和没写一样。只用于 [`Known::Constructors`]。
const CONFIG_SWITCHES: &[&str] = &[
    "lombok.fielddefaults.defaultfinal",
    "lombok.noargsconstructor.extraprivate",
];

/// `lombok.config` 里每一行都认得，并且都不影响 `what` 是否确定。不管 `stopBubbling`：多看几个外层的文件
/// 只会更保守。
pub(crate) fn config_is_harmless(text: &str, imports_are_known: bool, what: Known) -> bool {
    let for_count = what == Known::Constructors;
    let harmless = |key: &str| {
        (CONFIG_KEYS.contains(&key) && !(what == Known::Names && NAME_KEYS.contains(&key)))
            || (for_count && CONFIG_KEYS_FOR_COUNT.contains(&key))
            || (key.starts_with("lombok.")
                && key.ends_with(".flagusage")
                && !key.contains(char::is_whitespace))
    };
    // Lombok 按 Java 的规则分行，`str::lines` 只认 `\n`
    text.split([
        '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
    ])
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .all(|line| {
        if is_import(line) {
            return imports_are_known;
        }
        let Some((key, value)) = line.split_once('=') else {
            // `clear <键>`
            return line
                .strip_prefix("clear")
                .filter(|key| for_count && key.starts_with(char::is_whitespace))
                .map(config_key)
                .is_some_and(|key| harmless(&key) || CONFIG_SWITCHES.contains(&key.as_str()));
        };
        let key = config_key(key.strip_suffix(['+', '-']).unwrap_or(key));
        harmless(&key)
            || (for_count
                && CONFIG_SWITCHES.contains(&key.as_str())
                && value.trim().eq_ignore_ascii_case("false"))
    })
}

fn is_lombok_name(name: &str) -> bool {
    LOMBOK_NAMES.contains(&name) || is_non_null_name(name)
}

fn is_non_null_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("nonnull") || lower.contains("notnull")
}

/// 可能影响构造器的注解：名字的第一段或最后一段和 Lombok 的（或者某个非空注解）一样。合成时把 `$`
/// 也当作分隔符，带它的都算。
fn matters(segments: &[SmolStr]) -> bool {
    if segments.iter().any(|name| name.contains('$')) {
        return true;
    }
    [segments.first(), segments.last()]
        .into_iter()
        .flatten()
        .any(|name| is_lombok_name(name))
}

/// 一个文件的 import，按带进来的简单名找。每个文件只整理一次，没有相关的注解时不整理。
pub(crate) struct Imports<'a> {
    all: &'a [Import],
    /// 文件的包，用 `/` 分隔
    package: &'a str,
    by_name: OnceCell<ByName<'a>>,
}

struct ByName<'a> {
    /// 单个导入；静态的、同名的有不止一个时是 `None`
    single: FxHashMap<&'a SmolStr, Option<&'a Import>>,
    /// `lombok` 里的按需导入
    on_demand: Vec<&'a Import>,
}

impl<'a> Imports<'a> {
    pub(crate) fn new(all: &'a [Import], package: &'a str) -> Self {
        Imports {
            all,
            package,
            by_name: OnceCell::new(),
        }
    }

    fn by_name(&self) -> &ByName<'a> {
        self.by_name.get_or_init(|| {
            let mut single = FxHashMap::default();
            let mut on_demand = Vec::new();
            for import in self.all {
                if !import.is_on_demand {
                    if let Some(name) = import.segments.last() {
                        single
                            .entry(name)
                            .and_modify(|found| *found = None)
                            .or_insert((!import.is_static).then_some(import));
                    }
                } else if !import.is_static
                    && import.segments.first().is_some_and(|s| s == "lombok")
                {
                    on_demand.push(import);
                }
            }
            ByName { single, on_demand }
        })
    }
}

/// 写成 `segments` 的注解确定是 `allowed` 里的哪一个。Lombok 处理注解时只看这个文件的文本。
fn known_annotation(
    segments: &[SmolStr],
    imports: &Imports<'_>,
    allowed: &[&'static str],
) -> Option<&'static str> {
    let find = |prefix: &[SmolStr], rest: &[SmolStr]| {
        let name = [prefix, rest].concat().join(".");
        allowed.iter().copied().find(|a| *a == name)
    };
    let first = segments.first()?;
    let imports = imports.by_name();
    if let Some(import) = imports.single.get(first) {
        return import.and_then(|i| find(&i.segments, &segments[1..]));
    }
    find(&[], segments).or_else(|| {
        imports
            .on_demand
            .iter()
            .find_map(|i| find(&i.segments, segments))
    })
}

/// 写成 `segments` 的注解来自 [`ON_DEMAND`] 里的按需导入。Lombok 不管这个名字实际是哪一个，只要也导入了
/// [`NOT_NULL_PACKAGES`] 里的包（或者文件就在里面），`@NotNull` 就让字段成为必需的。
fn is_known_on_demand(segments: &[SmolStr], imports: &Imports<'_>) -> bool {
    let [name] = segments else {
        return false;
    };
    if imports.by_name().single.contains_key(name) || NOT_NULL_PACKAGES.contains(&imports.package) {
        return false;
    }
    let mut found = false;
    for import in imports
        .all
        .iter()
        .filter(|i| i.is_on_demand && !i.is_static)
    {
        let package = import.segments.join("/");
        if NOT_NULL_PACKAGES.contains(&package.as_str()) {
            return false;
        }
        found |= ON_DEMAND.contains(&format!("{package}/{name}").as_str());
    }
    found
}

/// `class` 或它的成员上的注解 `annotation`（`ClassData` 里的写法）会不会是 Lombok 的。不会的只有名字和 Lombok 的一样、
/// 实际来自别处的。规则同 Lombok 的 `TypeResolver`：先看单个导入，再看 `lombok` 的按需导入有没有被这个文件里的
/// 声明遮住；它看不到同一个包里别的文件声明的注解。
pub(crate) fn may_be_lombok(
    annotation: &str,
    class: &ast::TypeDecl,
    imports: &Imports<'_>,
) -> bool {
    let last = annotation.rsplit(['.', '$']).next().unwrap_or(annotation);
    // `@RequiredArgsConstructor` 也认别的库的 `@NonNull`
    if last == "NonNull" || !is_lombok_name(last) {
        return true;
    }
    let first = SmolStr::new(annotation.split(['.', '$']).next().unwrap_or(annotation));
    let in_lombok = |segments: &[SmolStr]| segments.first().is_some_and(|s| s == "lombok");
    if first == "lombok" {
        return true;
    }
    let by_name = imports.by_name();
    if let Some(import) = by_name.single.get(&first) {
        return import.is_none_or(|import| in_lombok(&import.segments));
    }
    // `@other.Value`
    if !is_lombok_name(&first) {
        return false;
    }
    let mut from = class.syntax().clone();
    for node in class.syntax().ancestors() {
        // 方法体（和 `case 1:` 后面的语句）里的声明只遮住它后面的语句。并排的类遮不住：Lombok 从类直接
        // 往上走到方法时不看方法体
        let in_block = matches!(node.kind(), SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE);
        let beside = in_block && ast::TypeDecl::cast(from.clone()).is_some();
        if !beside
            && node
                .children()
                .take_while(|child| !in_block || *child != from)
                .filter_map(ast::TypeDecl::cast)
                .any(|decl| decl.name().is_some_and(|name| name.text() == first))
        {
            return false;
        }
        from = node.clone();
        if let Some(file) = ast::CompilationUnit::cast(node) {
            return !by_name.on_demand.is_empty()
                || file
                    .package()
                    .and_then(|p| p.name())
                    .is_some_and(|name| in_lombok(&name.segments()));
        }
    }
    true
}

fn segments(annotation: &ast::Annotation) -> Vec<SmolStr> {
    annotation.name().map(|n| n.segments()).unwrap_or_default()
}

/// 参数的值直接写成字符串，里面是普通的名字。转义、常量引用和表达式算不出来。
fn is_plain_name(value: &str) -> bool {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .is_some_and(|name| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// 参数都是直接写出来的简单值。按源文本比较：转义、注释、常量引用和表达式都对不上。
fn has_plain_arguments(annotation: &ast::Annotation) -> bool {
    let Some(args) = annotation.arg_list() else {
        return true;
    };
    args.args().all(|arg| {
        let text = arg.syntax().text().to_string();
        let Some((key, value)) = text.split_once('=') else {
            return false;
        };
        let value = value.trim();
        match key.trim() {
            "access" | "level" => value
                .strip_prefix("lombok.")
                .unwrap_or(value)
                .strip_prefix("AccessLevel.")
                .is_some_and(|level| {
                    matches!(
                        level,
                        "PUBLIC" | "MODULE" | "PROTECTED" | "PACKAGE" | "PRIVATE" | "NONE"
                    )
                }),
            "staticName" | "staticConstructor" | "builderMethodName" | "buildMethodName"
            | "setterPrefix" => value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_some_and(|name| !name.contains(['"', '\\'])),
            // `*` 会换成类名
            "builderClassName" => is_plain_name(value),
            "chain" | "force" | "toBuilder" | "makeFinal" => matches!(value, "true" | "false"),
            "onConstructor" | "onConstructor_" => true,
            _ => false,
        }
    })
}

/// `class`（或它的成员）上的注解 `annotation` 在这个位置不起作用，按没写处理。规则用 Lombok 1.18.48 对照过。
pub(crate) fn has_no_effect(
    annotation: &str,
    class: &ast::TypeDecl,
    imports: &Imports<'_>,
) -> bool {
    // `try (new Object() { .. }.field)`：Lombok 只看声明变量的资源
    let unseen = |n| ast::Resource::cast(n).is_some_and(|resource| resource.expr().is_some());
    match annotation.rsplit(['.', '$']).next() {
        _ if class.syntax().ancestors().any(unseen) => true,
        // 方法体、匿名类、枚举常量体和 switch 里的类：Lombok 不转发，也不改成工具类
        Some("Delegate" | "UtilityClass")
            if class.syntax().ancestors().skip(1).any(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::BLOCK
                        | SyntaxKind::SWITCH_BLOCK
                        | SyntaxKind::NEW_EXPR
                        | SyntaxKind::ENUM_CONSTANT
                )
            }) =>
        {
            true
        }
        // 工具类是静态的，外层也都要是静态的
        Some("UtilityClass") => {
            !enclosing_types(class).all(|outer| is_static_for_lombok(&outer, imports))
        }
        _ => false,
    }
}

fn enclosing_types(class: &ast::TypeDecl) -> impl Iterator<Item = ast::TypeDecl> {
    let ancestors = class.syntax().ancestors().skip(1);
    ancestors.filter_map(ast::TypeDecl::cast)
}

/// 顶层类也算。没写 `static` 的记录 Lombok 不当作静态的；工具类和它的成员类由 Lombok 变成静态的
/// （前提是更外层也都是静态的，由调用处检查）。
fn is_static_for_lombok(class: &ast::TypeDecl, imports: &Imports<'_>) -> bool {
    use ast::TypeDecl::{AnnotationTypeDecl, ClassDecl, InterfaceDecl, RecordDecl};
    let is_utility = |class: &ast::TypeDecl| {
        let annotations = class.modifier_list().into_iter();
        matches!(class, ClassDecl(_))
            && annotations.flat_map(|m| m.annotations()).any(|a| {
                let name = segments(&a);
                name.last().is_some_and(|n| n == "UtilityClass")
                    && may_be_lombok(&name.join("."), class, imports)
            })
    };
    let modifiers = class.modifier_list();
    !matches!(class, ClassDecl(_) | RecordDecl(_))
        || modifiers.is_some_and(|m| m.has(SyntaxKind::STATIC_KW))
        || is_utility(class)
        || match enclosing_types(class).next() {
            Some(outer) => {
                matches!(outer, InterfaceDecl(_) | AnnotationTypeDecl(_)) || is_utility(&outer)
            }
            // 紧凑源文件顶层的类是隐式类的成员
            None => !class
                .syntax()
                .ancestors()
                .find_map(ast::CompilationUnit::cast)
                .is_some_and(|cu| crate::lower::is_compact_source(&cu)),
        }
}

/// `@Singular` 能确定生成哪些方法：单数名直接写成字符串或者不写，类型不是 `ImmutableTable`（没有建模）。
fn has_plain_singular(annotation: &ast::Annotation, field: &ast::FieldDecl) -> bool {
    let plain_name = |arg: ast::AnnotationArg| {
        let text = arg.syntax().text().to_string();
        let (key, value) = text.split_once('=').unwrap_or(("value", &text));
        key.trim() == "ignoreNullCollections"
            || key.trim() == "value"
                && value
                    .trim()
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .is_some_and(|name| name.is_ascii() && !name.contains(['"', '\\']))
    };
    annotation
        .arg_list()
        .is_none_or(|args| args.args().all(plain_name))
        && field
            .ty()
            .is_some_and(|ty| !ty.syntax().text().to_string().contains("ImmutableTable"))
}

/// `class` 里没有名为 `name` 的成员类，或者它和它的成员都没有 Lombok 的注解；外层类也没有改方法名的注解。
pub(crate) fn declares_plain_builder(class: &ast::TypeDecl, name: &str) -> bool {
    !outer_has_accessors(class)
        && class
            .body()
            .into_iter()
            .flat_map(|body| body.syntax().children().filter_map(ast::TypeDecl::cast))
            .filter(|decl| decl.name().is_some_and(|n| n.text() == name))
            .all(|decl| {
                !decl
                    .syntax()
                    .descendants()
                    .filter_map(ast::Annotation::cast)
                    .any(|annotation| matters(&segments(&annotation)))
            })
}

/// Lombok 往 `class` 里加的成员（`what`）是确定的。还要看整个文件（[`file_is_plain`]）和
/// `lombok.config`（[`config_is_harmless`]）。
pub(crate) fn is_known(class: &ast::TypeDecl, imports: &Imports<'_>, what: Known) -> bool {
    if what == Known::Statics {
        return statics_are_known(class, imports);
    }
    let for_count = what == Known::Constructors;
    let known = |segments: &[SmolStr], always, only_for_count, only_with_builder| {
        known_annotation(segments, imports, always).or_else(|| {
            let more = if for_count {
                only_for_count
            } else {
                only_with_builder
            };
            known_annotation(segments, imports, more)
        })
    };
    let mut generating = Vec::new();
    let mut uses_lombok = false;
    let mut named_factory = false;
    for annotation in class.modifier_list().iter().flat_map(|m| m.annotations()) {
        let segments = segments(&annotation);
        if !matters(&segments) {
            continue;
        }
        if let Some(name) = known(&segments, CONSTRUCTORS, &[], SUPER_BUILDER) {
            if !has_plain_arguments(&annotation) {
                return false;
            }
            // `@Data(staticConstructor = ..)` 遇到 `@SuperBuilder` 时工厂方法的形参没有建模
            named_factory |= annotation.syntax().descendants_with_tokens().any(|e| {
                e.as_token()
                    .is_some_and(|t| t.text() == "staticConstructor")
            });
            generating.push(name);
        } else {
            match known(
                &segments,
                ON_CLASS,
                ON_CLASS_FOR_COUNT,
                ON_CLASS_WITH_BUILDER,
            ) {
                None => return false,
                // 字段是不是 final 决定有初值的字段在不在构建器里
                Some("lombok.experimental.FieldDefaults") if !has_plain_arguments(&annotation) => {
                    return false
                }
                Some(_) => {}
            }
        }
        uses_lombok = true;
    }
    if (generating.is_empty() && !for_count)
        || (generating.contains(&"lombok.Data") && generating.contains(&"lombok.Value"))
        || named_factory && generating.iter().any(|name| SUPER_BUILDER.contains(name))
    {
        return false;
    }
    // 局部类、匿名类里的类；带构建器的类里的类（可能是手写的构建器，Lombok 会往里面加字段）
    if class.syntax().ancestors().skip(1).any(|n| {
        matches!(
            n.kind(),
            SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
        ) || ast::TypeDecl::cast(n).is_some_and(|outer| has_builder(outer.modifier_list()))
    }) {
        return false;
    }
    let unknown = |modifiers: Option<ast::ModifierList>| {
        modifiers.iter().flat_map(|m| m.annotations()).any(|a| {
            let segments = self::segments(&a);
            // 非空注解写在方法上不影响构造器
            matters(&segments)
                && !(for_count && segments.last().is_some_and(|name| is_non_null_name(name)))
                && known(&segments, &[], ON_METHOD_FOR_COUNT, &[]).is_none()
        })
    };
    let Some(body) = class.body() else {
        return false;
    };
    // 没解析出来的内容可能是字段或注解的一部分。方法体里的不管：打字时不必重算这个类
    let is_error = |kind| matches!(kind, SyntaxKind::ERROR | SyntaxKind::ERROR_TOKEN);
    if body
        .syntax()
        .children_with_tokens()
        .any(|e| is_error(e.kind()))
    {
        return false;
    }
    let plain = body.members().all(|member| match member {
        ast::Member::FieldDecl(field) => {
            // 正在输入的字段（`int }`）：还不知道有几个
            let incomplete = field
                .syntax()
                .children_with_tokens()
                .any(|e| is_error(e.kind()))
                || field.declarators().next().is_none()
                || field.declarators().any(|d| d.name().is_none());
            if incomplete {
                return false;
            }
            let modifiers = field.modifier_list();
            // 不在修饰符里的是类型上的注解（`java.lang.@NonNull String`）
            field
                .syntax()
                .descendants()
                .filter_map(ast::Annotation::cast)
                .all(|annotation| {
                    let segments = segments(&annotation);
                    if !matters(&segments) {
                        return true;
                    }
                    let name = known(
                        &segments,
                        ON_FIELD,
                        ON_FIELD_FOR_COUNT,
                        ON_FIELD_WITH_BUILDER,
                    );
                    uses_lombok |= name.is_some_and(|name| name.starts_with("lombok."));
                    annotation.syntax().parent().as_ref() == modifiers.as_ref().map(|m| m.syntax())
                        && match name {
                            None => for_count && is_known_on_demand(&segments, imports),
                            Some("lombok.Singular") => has_plain_singular(&annotation, &field),
                            // 合成时按写出来的 `Builder.Default` 找
                            Some("lombok.Builder.Default") => segments.len() > 1,
                            Some(_) => true,
                        }
                })
        }
        ast::Member::MethodDecl(method) => !unknown(method.modifier_list()),
        ast::Member::ConstructorDecl(constructor) => !unknown(constructor.modifier_list()),
        _ => true,
    });
    // 外层类的 `@Accessors` 会改变方法名，没有建模：只放过构造器也确定的类，它们早就在报
    let names_are_known = || {
        !outer_has_accessors(class)
            || is_known(class, imports, Known::Constructors)
                && in_plain_file(class, Known::Constructors)
    };
    plain && uses_lombok && (for_count || names_are_known())
}

/// Lombok 可能往类里加了没有合成的成员，或者名字和合成的不一样。只放过完全认得的写法：注解、它的参数、
/// 类的形式（`form_is_known`）和 `lombok.config`（`names_are_known`）有一处不认得就算可能。
/// `body` 是类体（或紧凑源文件），`decl` 是类的声明，匿名类和隐式类没有。
pub(crate) fn may_add_unknown_members(
    decl: Option<&ast::TypeDecl>,
    body: &SyntaxNode,
    form_is_known: bool,
    names_are_known: bool,
    imports: &Imports<'_>,
) -> bool {
    let enclosing = |node: &SyntaxNode| node.ancestors().skip(1).filter_map(ast::TypeDecl::cast);
    let start = decl.map_or(body, |decl| decl.syntax());
    // 注解的名字从它所在的类开始解析
    let from = decl.cloned().or_else(|| enclosing(body).next());
    let is_lombok = |segments: &[SmolStr]| {
        let name = segments.last().and_then(|name| name.rsplit('$').next());
        segments.first().is_some_and(|name| name == "lombok")
            || name.is_some_and(|name| LOMBOK_NAMES.contains(&name))
                && from
                    .as_ref()
                    .is_none_or(|class| may_be_lombok(&segments.join("."), class, imports))
    };
    let mut uses_lombok = false;
    let mut is_known = |annotation: ast::Annotation, more: &[&[&'static str]]| {
        let segments = segments(&annotation);
        if !is_lombok(&segments) || segments.last().is_some_and(|name| is_non_null_name(name)) {
            return true;
        }
        uses_lombok = true;
        let find = |allowed: &&[&'static str]| known_annotation(&segments, imports, allowed);
        more.iter().find_map(find).is_some_and(|name| {
            // 合成时按写出来的 `Builder.Default` 找
            if name == "lombok.Builder.Default" && segments.len() == 1 {
                return false;
            }
            let sets_names = CONSTRUCTORS.contains(&name)
                || SUPER_BUILDER.contains(&name)
                || name == "lombok.experimental.Accessors";
            !sets_names || has_plain_arguments(&annotation)
        })
    };
    let on_class = [
        CONSTRUCTORS,
        SUPER_BUILDER,
        ON_CLASS,
        ON_CLASS_WITH_BUILDER,
        ON_CLASS_FOR_NAMES,
    ];
    let on_member = [
        ON_FIELD,
        ON_FIELD_WITH_BUILDER,
        ON_METHOD_FOR_COUNT,
        ON_MEMBER_FOR_NAMES,
    ];
    let mut known = decl
        .into_iter()
        .flat_map(|decl| header_annotations(decl.syntax()))
        .all(|a| is_known(a, &on_class));
    // 没解析出来的内容可能是字段或注解的一部分
    let is_error = |node: &SyntaxNode| {
        node.children_with_tokens()
            .any(|e| matches!(e.kind(), SyntaxKind::ERROR | SyntaxKind::ERROR_TOKEN))
    };
    known &= !is_error(body);
    for member in body.children().filter_map(ast::Member::cast) {
        let member = member.syntax();
        if ast::TypeDecl::can_cast(member.kind()) {
            continue;
        }
        known &= !is_error(member);
        known &= header_annotations(member).all(|a| is_known(a, &on_member));
    }
    let in_builder = enclosing(start).any(|outer| has_builder(outer.modifier_list()));
    if !uses_lombok {
        // 可能是手写的构建器，Lombok 会往里面加成员
        return in_builder;
    }
    let is_local = start.ancestors().skip(1).any(|n| {
        matches!(
            n.kind(),
            SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
        )
    });
    !(known && form_is_known && names_are_known && !in_builder && !is_local)
}

/// 声明 `node` 上的注解，包括写在别的注解里的；方法体和类体里的不算。
fn header_annotations(node: &SyntaxNode) -> impl Iterator<Item = ast::Annotation> {
    let mut walk = node.preorder();
    std::iter::from_fn(move || {
        while let Some(event) = walk.next() {
            let syntax::WalkEvent::Enter(node) = event else {
                continue;
            };
            if matches!(node.kind(), SyntaxKind::BLOCK | SyntaxKind::CLASS_BODY) {
                walk.skip_subtree();
            } else if let Some(annotation) = ast::Annotation::cast(node) {
                return Some(annotation);
            }
        }
        None
    })
}

/// [`Known::Statics`]：名字写得明白就算得出来。
fn statics_are_known(class: &ast::TypeDecl, imports: &Imports<'_>) -> bool {
    let is_lombok = |segments: &[SmolStr]| may_be_lombok(&segments.join("."), class, imports);
    // `@Data`、`@Value` 的静态工厂方法在手写了构造器时照样生成，这里没有合成
    let has_constructor = class.body().is_some_and(|body| {
        body.members()
            .any(|member| matches!(member, ast::Member::ConstructorDecl(_)))
    });
    let named = |annotation: &ast::Annotation| {
        let args = annotation.arg_list();
        args.into_iter().flat_map(|args| args.args()).all(|arg| {
            let Some(key) = arg.name_ref().map(|name| name.text()) else {
                return true;
            };
            let names = matches!(
                key.as_str(),
                "builderClassName" | "innerTypeName" | "staticConstructor" | "staticName"
            );
            if key == "staticConstructor" && has_constructor {
                return false;
            }
            !names
                || arg
                    .value_expr()
                    .is_some_and(|value| is_plain_name(&value.syntax().text().to_string()))
        })
    };
    let on_class = class
        .modifier_list()
        .iter()
        .flat_map(|m| m.annotations())
        .all(|annotation| {
            let segments = segments(&annotation);
            !is_lombok(&segments) || named(&annotation)
        });
    on_class
        && class.body().is_none_or(|body| {
            body.members().all(|member| match member {
                ast::Member::ConstructorDecl(ctor) => {
                    let modifiers = ctor.modifier_list();
                    let mut annotations = modifiers.iter().flat_map(|m| m.annotations());
                    annotations.all(|a| !is_lombok(&segments(&a)) || named(&a))
                }
                ast::Member::MethodDecl(method) => {
                    // 泛型方法的注解可以写在类型参数后面，在语法树里属于返回类型
                    let builder = method.syntax().children().any(|child| {
                        child.kind() != SyntaxKind::BLOCK
                            && child
                                .descendants()
                                .filter_map(ast::Annotation::cast)
                                .map(|a| segments(&a))
                                .any(|s| s.last().is_some_and(|n| n == "Builder") && is_lombok(&s))
                    });
                    let modifiers = method.modifier_list();
                    let mut annotations = modifiers.iter().flat_map(|m| m.annotations());
                    !builder
                        || method.type_param_list().is_none()
                            && modifiers
                                .as_ref()
                                .is_some_and(|m| m.has(SyntaxKind::STATIC_KW))
                            && method.extra_dims() == 0
                            && matches!(method.return_type(), None | Some(ast::Type::ClassType(_)))
                            && annotations.all(|a| named(&a))
                }
                _ => true,
            })
        })
}

/// 往类里加成员类型的注解里，名字由 `lombok.config` 决定、或者接口上不合成的。
pub(crate) fn adds_configured_statics(class: &ast::TypeDecl, imports: &Imports<'_>) -> bool {
    let body = class.body();
    let on_members = body.iter().flat_map(|body| body.members()).any(|member| {
        has_builder(match member {
            ast::Member::MethodDecl(method) => method.modifier_list(),
            ast::Member::ConstructorDecl(ctor) => ctor.modifier_list(),
            _ => None,
        })
    });
    let modifiers = class.modifier_list();
    on_members
        || modifiers.iter().flat_map(|m| m.annotations()).any(|a| {
            let segments = segments(&a);
            let adds = segments.last().is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "Builder" | "SuperBuilder" | "FieldNameConstants"
                )
            });
            adds && may_be_lombok(&segments.join("."), class, imports)
        })
}

/// 有手写的构造器，并且都带 `@Tolerate`。只看名字，用在 [`is_known`] 的类上。
pub(crate) fn only_tolerated_constructors(class: &ast::TypeDecl) -> bool {
    let tolerated = |constructor: &ast::ConstructorDecl| {
        constructor
            .modifier_list()
            .iter()
            .flat_map(|m| m.annotations())
            .any(|a| segments(&a).last().is_some_and(|name| name == "Tolerate"))
    };
    let constructors: Vec<_> = class
        .body()
        .iter()
        .flat_map(|body| body.members())
        .filter_map(|member| match member {
            ast::Member::ConstructorDecl(constructor) => Some(constructor),
            _ => None,
        })
        .collect();
    !constructors.is_empty()
        && constructors.iter().all(tolerated)
        && in_plain_file(class, Known::Constructors)
}

/// `method` 上写成 `annotation` 的注解是不是 Lombok 的 `@Tolerate`。
pub(crate) fn is_tolerate(
    annotation: &str,
    method: &ast::MethodDecl,
    imports: &Imports<'_>,
) -> bool {
    annotation.rsplit('.').next() == Some("Tolerate")
        && method
            .syntax()
            .ancestors()
            .find_map(ast::TypeDecl::cast)
            .is_some_and(|class| may_be_lombok(annotation, &class, imports))
}

/// `class` 所在的文件符合 [`file_is_plain`]。
fn in_plain_file(class: &ast::TypeDecl, what: Known) -> bool {
    class
        .syntax()
        .ancestors()
        .find_map(ast::CompilationUnit::cast)
        .is_some_and(|cu| file_is_plain(&cu, what))
}

/// 有没有 `@Builder` 或 `@SuperBuilder`，不管来自哪里。
pub(crate) fn has_builder(modifiers: Option<ast::ModifierList>) -> bool {
    has_named(modifiers, &["Builder", "SuperBuilder"])
}

/// 外层类上有没有 `@Accessors`，不管来自哪里。
fn outer_has_accessors(class: &ast::TypeDecl) -> bool {
    class
        .syntax()
        .ancestors()
        .skip(1)
        .filter_map(ast::TypeDecl::cast)
        .any(|outer| has_named(outer.modifier_list(), &["Accessors"]))
}

fn has_named(modifiers: Option<ast::ModifierList>, names: &[&str]) -> bool {
    modifiers.iter().flat_map(|m| m.annotations()).any(|a| {
        segments(&a)
            .last()
            .and_then(|name| name.rsplit('$').next())
            .is_some_and(|name| names.contains(&name))
    })
}

/// 文件里没有会让注解改变含义的声明，也没有写在类以外的 `@Builder` 和 `@SuperBuilder`（它们会往手写的
/// 同名嵌套类里加成员）。类上的 `@SuperBuilder` 只有 [`Known::Members`] 认得。
pub(crate) fn file_is_plain(cu: &ast::CompilationUnit, what: Known) -> bool {
    let in_lombok_package = cu
        .package()
        .and_then(|p| p.name())
        .is_some_and(|n| n.segments().first().is_some_and(|s| s == "lombok"));
    !in_lombok_package
        && cu.syntax().descendants().all(|node| {
            if let Some(annotation) = ast::Annotation::cast(node.clone()) {
                let on_class = || {
                    annotation
                        .syntax()
                        .ancestors()
                        .nth(2)
                        .is_some_and(|n| n.kind() == SyntaxKind::CLASS_DECL)
                };
                return match segments(&annotation).last().map(SmolStr::as_str) {
                    Some("Builder") => on_class(),
                    Some("SuperBuilder") => what == Known::Members && on_class(),
                    _ => true,
                };
            }
            ast::TypeDecl::cast(node)
                .and_then(|decl| decl.name())
                .is_none_or(|name| {
                    let name = name.text();
                    !is_lombok_name(&name) && name != "lombok" && name != "AccessLevel"
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_lines() {
        for (text, harmless) in [
            ("", true),
            ("# lombok.fieldDefaults.defaultFinal = true", true),
            (
                "config.stopBubbling = true\n\n  Lombok.Accessors.Chain=true",
                true,
            ),
            (
                "lombok.accessors.prefix += m\nlombok.accessors.prefix -= f",
                true,
            ),
            ("lombok.data.flagUsage = warning", true),
            ("lombok.builder.className = *Creator", true),
            ("lombok.fieldDefaults.defaultPrivate = true", true),
            ("lombok.fieldDefaults.defaultFinal = False", true),
            ("lombok.fieldDefaults.defaultFinal = true", false),
            ("lombok.fieldDefaults.defaultFinal = ", false),
            ("lombok.noArgsConstructor.extraPrivate = false", true),
            ("lombok.noArgsConstructor.extraPrivate = true", false),
            ("dangerousconfig.lombok.disable = true", false),
            ("import ../shared.config", false),
            ("clear lombok.accessors.chain", true),
            ("clear lombok.fieldDefaults.defaultFinal", true),
            ("clear lombok.something.new", false),
            ("clearlombok.accessors.chain", false),
            ("clear lombok.data.flagUsage = x", false),
            ("lombok.accessors.chain", false),
            ("something.new = true", false),
        ] {
            assert_eq!(
                config_is_harmless(text, false, Known::Constructors),
                harmless,
                "{text}"
            );
        }
        for separator in ["\n", "\r", "\r\n", "\u{85}", "\u{2028}"] {
            let text = format!("# x{separator}lombok.fieldDefaults.defaultFinal = true");
            assert!(
                !config_is_harmless(&text, false, Known::Constructors),
                "{separator:?}"
            );
        }
        // 方法的名字按更严的规则
        for (text, harmless) in [
            ("lombok.accessors.chain = true", true),
            ("lombok.builder.className = *Creator", false),
            ("lombok.fieldDefaults.defaultFinal = false", false),
            ("clear lombok.accessors.chain", false),
        ] {
            assert_eq!(
                config_is_harmless(text, false, Known::Members),
                harmless,
                "{text}"
            );
        }
        for (text, harmless) in [
            ("lombok.accessors.chain = true", true),
            ("lombok.data.flagUsage = warning", true),
            ("lombok.accessors.prefix += m", false),
            ("lombok.accessors.fluent = true", false),
            ("lombok.log.fieldName =", false),
            ("import shared.properties", false),
        ] {
            assert_eq!(
                config_is_harmless(text, false, Known::Names),
                harmless,
                "{text}"
            );
        }
    }

    /// 合成时会按简单名认的注解都在清单里：清单漏了一个，叫这个名字的别的注解就会被忽略。
    #[test]
    fn every_modelled_annotation_is_listed() {
        for name in crate::lombok::WITH_OPTIONS {
            assert!(LOMBOK_NAMES.contains(name), "{name}");
        }
        for name in [
            CONSTRUCTORS,
            ON_CLASS,
            ON_FIELD,
            ON_CLASS_FOR_COUNT,
            ON_FIELD_FOR_COUNT,
            ON_METHOD_FOR_COUNT,
            ON_DEMAND,
            SUPER_BUILDER,
            ON_CLASS_WITH_BUILDER,
            ON_FIELD_WITH_BUILDER,
        ]
        .concat()
        {
            assert!(
                is_lombok_name(name.rsplit(['.', '/']).next().unwrap()),
                "{name}"
            );
        }
    }
}
