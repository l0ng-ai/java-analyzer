//! 诊断：语法错误 + 保守的语义诊断。
//!
//! 语义诊断只报"确定是错的"：推断拿不准的地方一律是未知类型，不产生诊断。
//! 没有 JDK（类路径为空）时语义诊断整体关闭，否则满屏都是 `String` 无法解析。

mod case_labels;
mod exceptions;
mod field_final;
mod field_local;
mod final_fields;
mod format_strings;
pub use arrays::array_misuse;
pub use boxing::unnecessary_boxing_fixes;
pub use diamond::redundant_diamond_ranges;
pub use exceptions::{
    checked_exception_type, hypothetical_exception_is_handled, redundant_throws, thrown_exceptions,
    unhandled_exceptions, RedundantThrows, UnhandledException,
};
pub use field_local::{fields_to_locals, FieldToLocal};
pub use language_level::language_level;
pub use loops::string_concat_in_loops;
pub use may_be_static::methods_that_may_be_static;
pub use optionals::unchecked_optional_get_diagnostics;
pub use probable_bugs::probable_bug_diagnostics;
pub use redundancy::{redundancy_fixes, RedundancyFix};
pub use rules::{apply_rules, rule_problems};
pub use spring::config_file_diagnostics;
pub use suppress::suppression_key;
pub use typeck::{return_type_compatible, wider_checked_exception};
mod annotation_targets;
mod annotation_use;
mod arrays;
mod assignment;
mod boxing;
mod bug_patterns;
mod collections;
mod constructor_rules;
mod dead_stores;
mod declaration_syntax;
mod diamond;
mod duplicate_class;
mod empty_blocks;
mod flow;
mod generic_superinterfaces;
mod ignored_results;
mod inspections;
mod jumps;
mod lambda_rules;
mod lambdas;
mod language_level;
mod literals;
mod log_placeholders;
mod lombok_rules;
mod loops;
mod map_api;
mod may_be_static;
mod module_access;
mod module_info;
mod nullness;
mod optionals;
mod package_mismatch;
mod pattern_rules;
mod pattern_vars;
mod permitted_args;
mod placement;
mod probable_bugs;
mod raw_types;
mod recursion;
mod redundancy;
mod redundant_modifiers;
mod rules;
mod simplifiable_calls;
mod spring;
mod suppress;
mod suspicious_calls;
mod switch_rules;
pub mod timing;
mod try_resources;
mod type_declarations;
mod typeck;
mod unchecked;
mod var_usage;
mod view;

use std::sync::Arc;

use base_db::{workspace, Db, FileKind, SourceFile};
use hir::{package_exists, resolve_qualified_class, BodyId, InferDiagnosticKind, Semantics};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};
use view::View;

/// The highest comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
    Hint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosticCode {
    SyntaxError,
    UnresolvedName,
    UnresolvedType,
    UnresolvedField,
    UnresolvedMethod,
    TypeMismatch,
    ArgumentMismatch,
    AmbiguousCall,
    /// 两条按需静态导入带进不同的同名成员
    AmbiguousImport,
    /// 简单名从不同的父类型继承来了同名字段
    AmbiguousField,
    TypeArgOutOfBounds,
    BadOperand,
    DuplicateVariable,
    InvalidPattern,
    AssignToFinal,
    /// lambda、内部类、guard 里引用的局部变量或 try-with-resources 资源不是 effectively final
    NotEffectivelyFinal,
    InaccessibleMember,
    StaticContext,
    MissingImplementation,
    InvalidOverride,
    /// 继承来的默认方法之间有冲突，或者默认方法和抽象方法冲突（JLS §8.4.8.4、§9.4.1）
    IncompatibleDefaults,
    /// 非法的修饰符组合，或在不允许的位置用了修饰符
    IllegalModifiers,
    /// 字面量的词法错误：下划线位置、转义字符、二进制字面量没有数字等
    IllegalLiteral,
    /// 语法树接受、javac 拒绝的声明写法：没有返回类型的方法、参数表的写法、缺少方法体等
    InvalidDeclaration,
    /// 声明放在 javac 不接受的位置：if 分支、循环体里的声明，局部注解类型，接口里的初始化块
    NotAllowedHere,
    /// 数组创建或数组初始化器的写法不对
    InvalidArrayCreation,
    /// 公共顶层类型和文件名不一致
    PublicTypeFileName,
    /// import 之间多余的分号（Java 21 起）
    ExtraneousSemicolon,
    /// 两个方法的形参擦除之后相同，但互不覆写
    NameClash,
    /// 记录体里的实例字段（JLS 8.10.1：记录里的字段必须是 static）
    InvalidRecordField,
    /// 记录组件名和 Object 的无参方法相同（JLS 8.10.1）
    IllegalRecordComponentName,
    /// 紧凑构造器里有 return 语句（JLS 8.10.4.2）
    InvalidCompactConstructor,
    /// 非规范构造器没有用 `this(...)` 委托给另一个构造器（JLS 8.10.4.1）
    InvalidRecordConstructor,
    /// 记录的规范构造器不合法（JLS 8.10.4.1、8.10.4.2）
    InvalidCanonicalConstructor,
    /// 记录组件的写法不合法：带修饰符，或者用了旧的数组写法（JLS 8.10.1）
    InvalidRecordComponent,
    /// 记录访问器的声明不合法（JLS 8.10.3）
    InvalidRecordAccessor,
    /// `var` 当类型声明的名字、写在不能用 `var` 的类型位置
    IllegalVar,
    /// 把受限标识符（`yield`）当作普通方法名不加限定地调用
    RestrictedIdentifier,
    /// lambda 的形参混用省略类型、`var` 和写明类型的写法
    InvalidLambdaParameters,
    SealedSubtype,
    NonExhaustiveSwitch,
    DominatedCase,
    UnresolvedImport,
    /// 单类型 import 的简单名和本文件的顶层类型或另一个单类型 import 冲突（JLS 7.5.1）
    ConflictingImport,
    UnresolvedModule,
    /// 模块依赖成环（`requires` 自己，或几个模块互相 requires）
    CyclicModuleDependence,
    /// 源码声明的包已经在另一个模块里（javac: package exists in another module）
    SplitPackage,
    /// `provides` 的实现不能实例化：不是服务的子类型也没有 `provider()`、是抽象类 /
    /// 接口 / 内部类、没有 public 无参构造器
    InvalidServiceProvider,
    CompactSourceFile,
    FeatureNotAvailable,
    UnusedImport,
    UnusedLocal,
    UnusedParameter,
    UnusedPrivateMember,
    UnreachableCode,
    MissingReturn,
    StringEquality,
    SelfAssignment,
    SelfComparison,
    UninitializedVariable,
    UnhandledException,
    /// `catch` 了 try 块不会抛出的受检异常
    ExceptionNeverThrown,
    /// 前面的 catch 已经接住了这个异常
    UnreachableCatch,
    /// `try` 既没有 catch、finally，也没有资源声明
    TryWithoutCatchOrFinally,
    /// `final` 字段没有被初值、初始化块或构造器赋值
    UninitializedFinalField,
    /// 初始化式里读取后面才声明的字段，或者读取正在初始化的字段自己
    IllegalForwardReference,
    /// 枚举的构造器、实例初始化里引用它的静态字段（常量变量除外）
    IllegalEnumStaticReference,
    NullDereference,
    /// 解引用可能为 null 的值（来自 `@Nullable`）
    NullableDereference,
    /// 把 null 传给 `@NotNull` 形参、从 `@NotNull` 方法返回 null
    NullabilityViolation,
    ConstantCondition,
    DeprecatedUsage,
    PointlessBoolean,
    UseIsEmpty,
    RedundantIf,
    RedundantCast,
    UnusedAssignment,
    FieldMayBeFinal,
    RedundantModifier,
    RedundantLocal,
    MalformedFormatString,
    LogPlaceholderMismatch,
    SuspiciousCall,
    IgnoredResult,
    ArrayEquals,
    ArrayToString,
    NumberEquality,
    LoopConditionNotUpdated,
    StringConcatInLoop,
    InfiniteRecursion,
    RedundantJump,
    MismatchedCollection,
    IntegerDivision,
    OctalLiteral,
    EqualsHashCode,
    ThreadRun,
    MethodMayBeStatic,
    LambdaToMethodRef,
    OptionalGetWithoutCheck,
    FieldCanBeLocal,
    RedundantThrows,
    UnnecessaryBoxing,
    RedundantTypeArguments,
    CStyleArray,
    RedundantToString,
    RedundantStringConstructor,
    PatternVariable,
    MapApi,
    TryWithResources,
    AbstractInstantiation,
    MisplacedJump,
    /// 表达式语句不是赋值、自增/自减、方法调用或类实例创建（JLS 14.8）
    NotAStatement,
    /// `return` 不在方法、构造器或 lambda 体里（javac: return outside method）
    MisplacedReturn,
    DuplicateCaseLabel,
    /// `case` 标签不是常量表达式
    NonConstantCaseLabel,
    /// `case` 常量标签的类型不能转换成 switch 选择器的类型
    IncompatibleCaseLabel,
    /// JLS 14.7：嵌套作用域里重复声明的同名标签
    DuplicateLabel,
    /// `this(...)` / `super(...)` 在构造器里重复出现
    RedundantConstructorCall,
    /// 显式构造器调用不在构造器体里
    MisplacedConstructorCall,
    EmptyBlock,
    EmptyStatementBody,
    UnresolvedConfigProperty,
    /// Spring 配置文件里，已知分组下不存在的键
    UnknownConfigProperty,
    /// Spring 配置文件里已弃用的配置项
    DeprecatedConfigProperty,
    StreamApiChain,
    CollectionsSort,
    IndexOfContains,
    RedundantValueOf,
    RawType,
    ThrowableNotThrown,
    SyncOnNonFinalField,
    NonAtomicVolatile,
    IntMultiplicationToLong,
    RedundantArrayCreation,
    AppendConcatenation,
    UnusedLabel,
    DuplicateBranches,
    DuplicateCondition,
    /// `@FunctionalInterface` 标注的接口不是函数式接口（JLS 9.6.4.4：恰好一个抽象方法）
    FunctionalInterface,
    /// 注解的 `@Target` 不允许用在这种声明上
    AnnotationNotApplicable,
    /// 注解的使用方式或声明方式不对：元素名不存在、重复、缺少默认值、值的类型不兼容、
    /// 单元素简写用错，元素类型 / 形参 / 循环类型 / 默认值 / @Repeatable 容器不合法
    /// 注解的使用方式或声明方式不对：元素名不存在、重复、缺少默认值、值的类型不兼容、
    /// 单元素简写用错，元素类型 / 形参 / 循环类型 / 默认值 / @Repeatable 容器不合法
    InvalidAnnotation,
    /// Lombok 注解用在它不支持的声明上、参数互相冲突，或者 `val` 推断不出类型
    InvalidLombok,
    /// lambda 写在了没有目标类型的位置（运算符的操作数、调用的接收者等）
    MisplacedLambda,
    /// 未经检查的转换、调用和强制转换（javac 的 `-Xlint:unchecked`）
    Unchecked,
    /// 继承关系成环（`class A extends B`，而 `B extends A`）
    CyclicInheritance,
    /// 整数（int / long）字面量的值超出该类型能表示的范围（JLS 3.10.1）
    IntegerLiteralOutOfRange,
    /// switch 的结构不合法：switch 表达式没有分支或结果、分支能正常结束，混用两种 case 写法
    InvalidSwitch,
    /// case 标签的写法不合法：标签的组合、守卫，带绑定变量的模式落入或落出
    InvalidCaseLabel,
    /// 多 catch 的备选类型有子类关系（JLS 14.20）
    MulticatchSubclass,
    /// `extends` / `implements` 里的类型类别不对：类写在 `implements` 里、类写在接口的
    /// `extends` 里、接口写在类的 `extends` 里、继承枚举，以及重复的接口
    InvalidSupertype,
    /// `B.this` 的 `B` 不是当前类的词法外层类（JLS 15.8.4）
    NotEnclosingClass,
    /// 同一个包里（同一个编译单元或同一编译上下文的两个文件）声明了同名的顶层类型
    DuplicateClass,
    /// `_` 用在无名变量 / 模式不允许的位置（读、赋值目标、方法形参等）
    UnderscoreNotAllowed,
    /// 构造器序言（`super(...)` / `this(...)` 之前）引用了正在构造的实例，或给有初值的字段赋值
    ConstructorPrologue,
    /// 包声明和文件在源码根下的目录不对应（IDEA 也会报，javac 不报）
    PackageMismatch,
    /// `module-info.java` 里重复的模块指令或重复的指令目标
    DuplicateModuleDirective,
}

macro_rules! codes {
    (errors { $($error:ident => $error_name:literal,)* } rules { $($rule:ident => $rule_name:literal,)* }) => {
        impl DiagnosticCode {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(DiagnosticCode::$error => $error_name,)*
                    $(DiagnosticCode::$rule => $rule_name,)*
                }
            }
        }

        const ERRORS: &[&str] = &[$($error_name),*];
        const RULES: &[&str] = &[$($rule_name),*];
    };
}

codes! {
    // Always reported as errors
    errors {
        SyntaxError => "syntax-error",
        UnresolvedName => "unresolved-name",
        UnresolvedType => "unresolved-type",
        UnresolvedField => "unresolved-field",
        UnresolvedMethod => "unresolved-method",
        TypeMismatch => "type-mismatch",
        ArgumentMismatch => "argument-mismatch",
        AmbiguousCall => "ambiguous-call",
        AmbiguousImport => "ambiguous-import",
        AmbiguousField => "ambiguous-field",
        TypeArgOutOfBounds => "type-arg-out-of-bounds",
        BadOperand => "bad-operand",
        DuplicateVariable => "duplicate-variable",
        InvalidPattern => "invalid-pattern",
        AssignToFinal => "assign-to-final",
        NotEffectivelyFinal => "not-effectively-final",
        InaccessibleMember => "inaccessible-member",
        StaticContext => "static-context",
        MissingImplementation => "missing-implementation",
        InvalidOverride => "invalid-override",
        IncompatibleDefaults => "incompatible-defaults",
        IllegalModifiers => "illegal-modifiers",
        IllegalLiteral => "illegal-literal",
        InvalidDeclaration => "invalid-declaration",
        NotAllowedHere => "not-allowed-here",
        InvalidArrayCreation => "invalid-array-creation",
        PublicTypeFileName => "public-type-file-name",
        ExtraneousSemicolon => "extraneous-semicolon",
        NameClash => "name-clash",
        InvalidRecordField => "invalid-record-field",
        IllegalRecordComponentName => "illegal-record-component-name",
        InvalidCompactConstructor => "invalid-compact-constructor",
        InvalidRecordConstructor => "invalid-record-constructor",
        InvalidCanonicalConstructor => "invalid-canonical-constructor",
        InvalidRecordComponent => "invalid-record-component",
        InvalidRecordAccessor => "invalid-record-accessor",
        IllegalVar => "illegal-var",
        RestrictedIdentifier => "restricted-identifier",
        InvalidLambdaParameters => "invalid-lambda-parameters",
        SealedSubtype => "sealed-subtype",
        NonExhaustiveSwitch => "non-exhaustive-switch",
        DominatedCase => "dominated-case",
        UnresolvedImport => "unresolved-import",
        ConflictingImport => "conflicting-import",
        UnresolvedModule => "unresolved-module",
        CyclicModuleDependence => "cyclic-module-dependence",
        SplitPackage => "split-package",
        InvalidServiceProvider => "invalid-service-provider",
        CompactSourceFile => "compact-source-file",
        FeatureNotAvailable => "feature-not-available",
        UnreachableCode => "unreachable-code",
        MissingReturn => "missing-return",
        UninitializedVariable => "uninitialized-variable",
        UnhandledException => "unhandled-exception",
        ExceptionNeverThrown => "exception-never-thrown",
        UnreachableCatch => "unreachable-catch",
        TryWithoutCatchOrFinally => "try-without-catch-or-finally",
        UninitializedFinalField => "uninitialized-final-field",
        IllegalForwardReference => "illegal-forward-reference",
        IllegalEnumStaticReference => "illegal-enum-static-reference",
        AbstractInstantiation => "abstract-instantiation",
        MisplacedJump => "misplaced-jump",
        NotAStatement => "not-a-statement",
        MisplacedReturn => "misplaced-return",
        DuplicateCaseLabel => "duplicate-case-label",
        NonConstantCaseLabel => "non-constant-case-label",
        IncompatibleCaseLabel => "incompatible-case-label",
        DuplicateLabel => "duplicate-label",
        RedundantConstructorCall => "redundant-constructor-call",
        MisplacedConstructorCall => "misplaced-constructor-call",
        FunctionalInterface => "functional-interface",
        AnnotationNotApplicable => "annotation-not-applicable",
        InvalidAnnotation => "invalid-annotation",
        InvalidLombok => "invalid-lombok",
        MisplacedLambda => "misplaced-lambda",
        CyclicInheritance => "cyclic-inheritance",
        IntegerLiteralOutOfRange => "integer-literal-out-of-range",
        InvalidSwitch => "invalid-switch",
        InvalidCaseLabel => "invalid-case-label",
        MulticatchSubclass => "multicatch-subclass",
        InvalidSupertype => "invalid-supertype",
        NotEnclosingClass => "not-enclosing-class",
        DuplicateClass => "duplicate-class",
        UnderscoreNotAllowed => "underscore-not-allowed",
        ConstructorPrologue => "constructor-prologue",
        PackageMismatch => "package-mismatch",
        DuplicateModuleDirective => "duplicate-module-directive",
    }
    // Warnings and hints, which `[rules]` can change
    rules {
        UnusedImport => "unused-import",
        UnusedLocal => "unused-local",
        UnusedParameter => "unused-parameter",
        UnusedPrivateMember => "unused-private-member",
        StringEquality => "string-equality",
        SelfAssignment => "self-assignment",
        SelfComparison => "self-comparison",
        NullDereference => "null-dereference",
        NullableDereference => "nullable-dereference",
        NullabilityViolation => "nullability-violation",
        ConstantCondition => "constant-condition",
        DeprecatedUsage => "deprecated",
        PointlessBoolean => "pointless-boolean",
        UseIsEmpty => "use-is-empty",
        RedundantIf => "redundant-if",
        RedundantCast => "redundant-cast",
        UnusedAssignment => "unused-assignment",
        FieldMayBeFinal => "field-may-be-final",
        RedundantModifier => "redundant-modifier",
        RedundantLocal => "redundant-local",
        MalformedFormatString => "malformed-format-string",
        LogPlaceholderMismatch => "log-placeholder-mismatch",
        SuspiciousCall => "suspicious-call",
        IgnoredResult => "ignored-result",
        ArrayEquals => "array-equals",
        ArrayToString => "array-to-string",
        NumberEquality => "number-equality",
        LoopConditionNotUpdated => "loop-condition-not-updated",
        StringConcatInLoop => "string-concat-in-loop",
        InfiniteRecursion => "infinite-recursion",
        RedundantJump => "redundant-jump",
        MismatchedCollection => "mismatched-collection",
        IntegerDivision => "integer-division",
        OctalLiteral => "octal-literal",
        EqualsHashCode => "equals-hash-code",
        ThreadRun => "thread-run",
        MethodMayBeStatic => "method-may-be-static",
        LambdaToMethodRef => "lambda-to-method-ref",
        OptionalGetWithoutCheck => "optional-get-without-check",
        FieldCanBeLocal => "field-can-be-local",
        RedundantThrows => "redundant-throws",
        UnnecessaryBoxing => "unnecessary-boxing",
        RedundantTypeArguments => "redundant-type-arguments",
        CStyleArray => "c-style-array",
        RedundantToString => "redundant-to-string",
        RedundantStringConstructor => "redundant-string-constructor",
        PatternVariable => "pattern-variable",
        MapApi => "map-api",
        TryWithResources => "try-with-resources",
        EmptyBlock => "empty-block",
        EmptyStatementBody => "empty-statement-body",
        UnresolvedConfigProperty => "unresolved-config-property",
        UnknownConfigProperty => "unknown-config-property",
        DeprecatedConfigProperty => "deprecated-config-property",
        StreamApiChain => "stream-api-chain",
        CollectionsSort => "collections-sort",
        IndexOfContains => "index-of-contains",
        RedundantValueOf => "redundant-value-of",
        RawType => "raw-type",
        ThrowableNotThrown => "throwable-not-thrown",
        SyncOnNonFinalField => "sync-on-non-final-field",
        NonAtomicVolatile => "non-atomic-volatile",
        IntMultiplicationToLong => "int-multiplication-to-long",
        RedundantArrayCreation => "redundant-array-creation",
        AppendConcatenation => "append-concatenation",
        UnusedLabel => "unused-label",
        DuplicateBranches => "duplicate-branches",
        DuplicateCondition => "duplicate-condition",
        Unchecked => "unchecked",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: TextRange,
    pub message: String,
    pub severity: Severity,
    pub code: DiagnosticCode,
    /// 编辑器会把这段代码显示成灰色（未使用）
    pub unused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticsConfig {
    pub semantic: bool,
    pub unused_imports: bool,
    /// 未使用的局部变量和私有成员
    pub unused_symbols: bool,
    /// 流分析（不可达语句、缺少 return）和表达式检查项
    pub inspections: bool,
}

impl Default for DiagnosticsConfig {
    fn default() -> Self {
        DiagnosticsConfig {
            semantic: true,
            unused_imports: true,
            unused_symbols: true,
            inspections: true,
        }
    }
}

pub fn syntax_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    base_db::parse(db, file)
        .errors()
        .iter()
        .map(|err| Diagnostic {
            range: err.range,
            message: base_db::syntax_error_message(&err.message, base_db::lang()),
            severity: Severity::Error,
            code: DiagnosticCode::SyntaxError,
            unused: false,
        })
        .collect()
}

/// 文件里所有可推断的体。
pub fn bodies_in_file(db: &dyn Db, file: SourceFile) -> Vec<BodyId> {
    // 同一个文件的诊断要调用很多次，结果缓存在 salsa 里
    bodies_tracked(db, file).as_ref().clone()
}

/// 文件里所有可推断的体和它们的语法节点（拿不到语法节点的体不在其中）。
/// 很多检查都要逐个看体的语法，先找好节点给它们共用。
pub(crate) fn file_bodies_syntax(db: &dyn Db, file: SourceFile) -> Vec<(BodyId, SyntaxNode)> {
    bodies_tracked(db, file)
        .iter()
        .filter_map(|&id| {
            let (body_file, node) = hir::body_syntax(db, id)?;
            (body_file == file).then_some((id, node))
        })
        .collect()
}

// 每个文件的体列表：按文件缓存，超过上限的旧文件按 LRU 淘汰，避免大工程所有文件的列表常驻。
#[salsa::tracked(returns(clone), lru = 256)]
fn bodies_tracked(db: &dyn Db, file: SourceFile) -> std::sync::Arc<Vec<BodyId>> {
    std::sync::Arc::new(compute_bodies_in_file(db, file))
}

fn compute_bodies_in_file(db: &dyn Db, file: SourceFile) -> Vec<BodyId> {
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut seen = FxHashSet::default();
    let mut res = Vec::new();
    for node in root.descendants() {
        let is_body_root = match node.kind() {
            SyntaxKind::METHOD_DECL
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::ENUM_CONSTANT
            | SyntaxKind::INITIALIZER_BLOCK => true,
            SyntaxKind::VARIABLE_DECLARATOR => node
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::FIELD_DECL),
            _ => false,
        };
        if !is_body_root {
            continue;
        }
        if let Some(body) = sema.body_of(file, &node) {
            if seen.insert(body) {
                res.push(body);
            }
        }
    }
    res
}

/// 诊断所在的语句（复合语句只算到它的子语句之前，即 `if (...)`、`for (...)` 这样的头部）
/// 里有语法错误：这条语句还没写完，基于它的类型检查结果没有意义。
fn in_incomplete_statement(root: &SyntaxNode, errors: &[TextSize], range: TextRange) -> bool {
    if errors.is_empty() {
        return false;
    }
    let is_statement = |kind: SyntaxKind| {
        matches!(
            kind,
            SyntaxKind::LOCAL_VAR_DECL
                | SyntaxKind::EXPR_STMT
                | SyntaxKind::IF_STMT
                | SyntaxKind::WHILE_STMT
                | SyntaxKind::DO_WHILE_STMT
                | SyntaxKind::FOR_STMT
                | SyntaxKind::FOREACH_STMT
                | SyntaxKind::RETURN_STMT
                | SyntaxKind::THROW_STMT
                | SyntaxKind::YIELD_STMT
                | SyntaxKind::ASSERT_STMT
                | SyntaxKind::SYNCHRONIZED_STMT
                | SyntaxKind::SWITCH_STMT
                | SyntaxKind::FIELD_DECL
        )
    };
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => match token.parent() {
            Some(parent) => parent,
            None => return false,
        },
    };
    let Some(statement) = node.ancestors().find(|n| is_statement(n.kind())) else {
        return false;
    };
    let start = statement.text_range().start();
    // 子语句 / 块之前的部分；诊断本身在子语句里时不会走到这里（最内层的语句就是它所在的）
    let end = statement
        .children()
        .find(|c| {
            c.kind() == SyntaxKind::BLOCK
                || (is_statement(c.kind()) && c.kind() != SyntaxKind::LOCAL_VAR_DECL)
        })
        .map_or(statement.text_range().end(), |c| c.text_range().start());
    errors
        .iter()
        .any(|&offset| start <= offset && offset <= end)
}

/// The code around a name is still being typed: the parser or `not-a-statement` says enough, and what
/// the name is for is not known yet (`String` is where `String s` starts, and `List<` before another
/// statement is a comparison). Looks at the body only: a missing `;` or `)` shows in how the
/// statement ends.
fn is_unfinished(root: &SyntaxNode, range: TextRange) -> bool {
    let name = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => Some(node),
        syntax::NodeOrToken::Token(token) => token.parent(),
    };
    let Some(name) = name else {
        return true;
    };
    // `for (int i =` before `String s = a;`
    let is_declaration = name.parent().is_some_and(|n| ast::Expr::can_cast(n.kind()))
        && is_followed_by_name(root, range, true);
    let is_name = |n: &SyntaxNode| {
        matches!(
            n.kind(),
            SyntaxKind::NAME_REF | SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS
        )
    };
    let qualified = name.ancestors().take_while(|n| is_name(n)).last();
    let end = qualified.map_or(range.end(), |n| n.text_range().end());
    let user = name.ancestors().find(|n| !is_name(n));
    // `try (Reader` before `Reader in = open()`
    let is_resource = user.as_ref().is_some_and(|n| {
        n.kind() == SyntaxKind::RESOURCE && n.children().all(|n| n.kind() != SyntaxKind::NAME)
    });
    let mut next = std::iter::successors(root.token_at_offset(end).right_biased(), |token| {
        token.next_token()
    })
    .skip_while(|token| token.kind().is_trivia());
    let after = next.next();
    // `a +` before `List<String> x = b;`
    let is_type_argument = after.as_ref().is_some_and(|token| token.text() == "<")
        || user
            .and_then(ast::BinaryExpr::cast)
            .and_then(|binary| binary.op_token())
            .is_some_and(|op| matches!(op.text(), "<" | ">" | ">>" | ">>>"));
    // `config.` before `this.x = y;`
    let is_qualifier = after.is_some_and(|token| token.text() == ".")
        && next
            .take_while(|token| token.kind().is_trivia())
            .any(|token| token.text().contains('\n'));
    let last_token = |n: &SyntaxNode| {
        std::iter::successors(n.last_token(), |token| token.prev_token())
            .map(|token| token.kind())
            .find(|kind| !kind.is_trivia())
    };
    let declaration = name.ancestors().find(|n| {
        // The value of `default -> x;` is a part of the statement with the switch expression
        (ast::Stmt::can_cast(n.kind())
            && n.parent()
                .is_none_or(|parent| parent.kind() != SyntaxKind::FOR_INIT)
            && !(typeck::is_switch_expr_value_arm(n)
                && last_token(n) == Some(SyntaxKind::SEMICOLON)))
            || matches!(
                n.kind(),
                SyntaxKind::FIELD_DECL | SyntaxKind::METHOD_DECL | SyntaxKind::ENUM_CONSTANT
            )
    });
    let Some(declaration) = declaration else {
        return true;
    };
    let last = last_token(&declaration);
    let is_complete = match declaration.kind() {
        SyntaxKind::ENUM_CONSTANT => {
            matches!(last, Some(SyntaxKind::R_PAREN | SyntaxKind::R_CURLY))
        }
        SyntaxKind::LOCAL_VAR_DECL
        | SyntaxKind::EXPR_STMT
        | SyntaxKind::RETURN_STMT
        | SyntaxKind::THROW_STMT
        | SyntaxKind::YIELD_STMT
        | SyntaxKind::ASSERT_STMT
        | SyntaxKind::DO_WHILE_STMT
        | SyntaxKind::FIELD_DECL => last == Some(SyntaxKind::SEMICOLON),
        _ => matches!(last, Some(SyntaxKind::SEMICOLON | SyntaxKind::R_CURLY)),
    };
    is_declaration
        || is_type_argument
        || is_qualifier
        || is_resource
        || !is_complete
        || ast::ExprStmt::cast(declaration).is_some_and(|stmt| typeck::is_not_a_statement(&stmt))
}

/// Whether the next token is an identifier, on the same line unless `on_any_line`.
fn is_followed_by_name(root: &SyntaxNode, range: TextRange, on_any_line: bool) -> bool {
    let first = root.token_at_offset(range.end()).right_biased();
    std::iter::successors(first, |token| token.next_token())
        .find(|token| !token.kind().is_trivia() || !on_any_line && token.text().contains('\n'))
        .is_some_and(|token| token.kind() == SyntaxKind::IDENT)
}

fn not_a_value(name: &str, package: bool) -> (String, DiagnosticCode) {
    (
        if package {
            base_db::tr!(
                "这里需要一个值，`{name}` 是包名",
                "Expected a value, but `{name}` is a package"
            )
        } else {
            base_db::tr!(
                "这里需要一个值，`{name}` 是类型名",
                "Expected a value, but `{name}` is a type"
            )
        },
        DiagnosticCode::UnresolvedName,
    )
}

fn unresolved_name(name: &str) -> (String, DiagnosticCode) {
    (
        base_db::tr!("无法解析符号 `{name}`", "Cannot resolve symbol `{name}`"),
        DiagnosticCode::UnresolvedName,
    )
}

fn unresolved_field(name: &str, receiver: &str) -> (String, DiagnosticCode) {
    (
        base_db::tr!(
            "类型 `{receiver}` 上没有字段 `{name}`",
            "No field `{name}` on type `{receiver}`"
        ),
        DiagnosticCode::UnresolvedField,
    )
}

/// 解析不了的 `name` 是 `X.y`、`X.class`、`X::m` 里的 `X`，由 import 或者本身就是全限定名，
/// 指向 [`hir::class_in_replaced_jar`]。
fn names_class_in_replaced_jar(view: &View<'_>, name: &str, range: TextRange) -> bool {
    let in_replaced_jar = if name.contains('.') {
        let segments: Vec<hir::Name> = name.split('.').map(hir::Name::new).collect();
        hir::class_in_replaced_jar(view.db, view.file, &segments)
    } else {
        let scope = hir::file_scope(view.db, view.file);
        scope.imports().iter().any(|import| {
            !import.is_on_demand
                && import.segments.last().is_some_and(|last| last == name)
                && ((!import.is_static
                    && hir::class_in_replaced_jar(view.db, view.file, &import.segments))
                    || hir::explicit_import_in_replaced_jar(
                        view.db,
                        view.file,
                        &import.segments,
                        import.is_static,
                    ) == Some(true))
        })
    };
    if !in_replaced_jar {
        return false;
    }
    let first = view.root.token_at_offset(range.end()).right_biased();
    let mut next = std::iter::successors(first, |token| token.next_token())
        .map(|token| token.kind())
        .filter(|kind| !kind.is_trivia());
    match next.next() {
        Some(SyntaxKind::COLON_COLON) => true,
        Some(SyntaxKind::DOT) => {
            matches!(next.next(), Some(SyntaxKind::IDENT | SyntaxKind::CLASS_KW))
        }
        _ => false,
    }
}

/// 推断时发现的错误。写了一半的语句里的错误由调用方去掉（要看整个文件的语法错误）。
fn infer_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for body in &view.bodies {
        view.db.unwind_if_revision_cancelled();
        let result = body.result(view);
        for (range, kind) in result.diagnostics() {
            let (message, code) = match kind {
                InferDiagnosticKind::UnresolvedName { name }
                    if names_class_in_replaced_jar(view, name, range) =>
                {
                    continue
                }
                InferDiagnosticKind::UnresolvedName { name } => unresolved_name(name),
                InferDiagnosticKind::NotAValue { .. } | InferDiagnosticKind::NotAType { .. }
                    if is_unfinished(&view.root, range) =>
                {
                    continue
                }
                InferDiagnosticKind::NotAValue { name, package } => not_a_value(name, *package),
                // An import of the name that is not resolved is reported itself
                InferDiagnosticKind::NotAType { name }
                    if !type_names_checkable(view.db, view.file)
                        || known_type_names(view.db, view.file).contains(name.as_str())
                            && !imports_only_members(view.db, view.file, name) =>
                {
                    continue
                }
                InferDiagnosticKind::NotAType { name } => (
                    base_db::tr!(
                        "这里需要一个类型，`{name}` 是变量名",
                        "Expected a type, but `{name}` is a variable"
                    ),
                    DiagnosticCode::UnresolvedType,
                ),
                InferDiagnosticKind::UnresolvedField { name, receiver } => {
                    unresolved_field(name, receiver)
                }
                InferDiagnosticKind::UnresolvedMethod { name, receiver } => (
                    match receiver {
                        Some(receiver) => base_db::tr!(
                            "类型 `{receiver}` 上没有方法 `{name}`",
                            "No method `{name}` on type `{receiver}`"
                        ),
                        None => {
                            base_db::tr!("无法解析方法 `{name}`", "Cannot resolve method `{name}`")
                        }
                    },
                    DiagnosticCode::UnresolvedMethod,
                ),
                InferDiagnosticKind::TypeMismatch { expected, actual } => (
                    base_db::tr!(
                        "类型不匹配：需要 `{expected}`，实际是 `{actual}`",
                        "Type mismatch: expected `{expected}`, found `{actual}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::ArgumentMismatch { name, args } => {
                    let args = args.localize();
                    (
                        base_db::tr!(
                            "`{name}` 没有可以接受实参 ({args}) 的重载",
                            "No overload of `{name}` accepts the arguments ({args})"
                        ),
                        DiagnosticCode::ArgumentMismatch,
                    )
                }
                InferDiagnosticKind::BadOperand { op, operands } => (
                    base_db::tr!(
                        "运算符 `{op}` 不能用于 {operands}",
                        "Operator `{op}` cannot be applied to {operands}"
                    ),
                    DiagnosticCode::BadOperand,
                ),
                InferDiagnosticKind::DuplicateLocal { name } => (
                    base_db::tr!(
                        "变量 `{name}` 已经在这个方法里定义过",
                        "Variable `{name}` is already defined in this method"
                    ),
                    DiagnosticCode::DuplicateVariable,
                ),
                InferDiagnosticKind::AmbiguousCall {
                    name,
                    first,
                    second,
                } => (
                    base_db::tr!(
                        "对 `{name}` 的调用不明确：`{first}` 和 `{second}` 都匹配",
                        "Reference to `{name}` is ambiguous: both `{first}` and `{second}` match"
                    ),
                    DiagnosticCode::AmbiguousCall,
                ),
                InferDiagnosticKind::InvalidMethodRef { reason } => {
                    let reason = reason.localize();
                    (
                        base_db::tr!(
                            "方法引用不合法：{reason}",
                            "Invalid method reference: {reason}"
                        ),
                        DiagnosticCode::TypeMismatch,
                    )
                }
                InferDiagnosticKind::AmbiguousImport { name } => (
                    base_db::tr!(
                        "引用 {name} 有歧义",
                        "reference to {name} is ambiguous"
                    ),
                    DiagnosticCode::AmbiguousImport,
                ),
                InferDiagnosticKind::AmbiguousField { name } => (
                    base_db::tr!(
                        "引用 {name} 有歧义",
                        "reference to {name} is ambiguous"
                    ),
                    DiagnosticCode::AmbiguousField,
                ),
                InferDiagnosticKind::LambdaArity {
                    target,
                    expected,
                    found,
                } => (
                    base_db::tr!(
                        "lambda 有 {found} 个形参，但 `{target}` 的方法需要 {expected} 个",
                        "Lambda has {found} parameter(s), but the method of `{target}` takes {expected}"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::LambdaReturnsValue { target } => (
                    base_db::tr!(
                        "`{target}` 的方法返回 void，lambda 体不能是一个值",
                        "The method of `{target}` returns void, so the lambda body cannot be a value"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::LambdaMissingValue { target, expected } => (
                    base_db::tr!(
                        "lambda 体缺少返回值：`{target}` 的方法要返回 `{expected}`",
                        "Lambda body is missing a return value: the method of `{target}` returns `{expected}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::NotFunctionalInterface { target } => (
                    base_db::tr!(
                        "`{target}` 不是函数式接口",
                        "`{target}` is not a functional interface"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::LambdaParameterMismatch {
                    target,
                    expected,
                    found,
                } => (
                    base_db::tr!(
                        "lambda 形参类型不兼容：`{target}` 的方法需要 `{expected}`，实际是 `{found}`",
                        "Incompatible parameter types in lambda expression: `{target}` expects `{expected}`, found `{found}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::GenericFunctionalMethod { target, method } => (
                    base_db::tr!(
                        "`{target}` 的抽象方法 `{method}` 是泛型方法，不能作为 lambda 的目标类型",
                        "Invalid functional descriptor: method `{method}` in interface `{target}` is generic"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::RepeatedInterface { name } => (
                    base_db::tr!(
                        "交叉类型里重复的接口 `{name}`",
                        "Repeated interface: `{name}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::PrimitiveDereference { ty, method } => (
                    base_db::tr!(
                        "`{ty}` 不是引用类型，不能访问它的成员",
                        "`{ty}` is not a reference type and cannot be dereferenced"
                    ),
                    if *method {
                        DiagnosticCode::UnresolvedMethod
                    } else {
                        DiagnosticCode::UnresolvedField
                    },
                ),
                InferDiagnosticKind::NotAnArray { ty } => (
                    base_db::tr!(
                        "`{ty}` 不是数组类型，不能用下标访问",
                        "Array required, but `{ty}` found"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::NotIterable { ty } => (
                    base_db::tr!(
                        "`{ty}` 既不是数组也不是 `Iterable`，不能用在增强 for 循环里",
                        "For-each not applicable to expression type `{ty}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::PrimitiveLock { ty } => (
                    base_db::tr!(
                        "`{ty}` 不是引用类型，不能作为 synchronized 的锁",
                        "Unexpected type for synchronized: `{ty}` is not a reference type"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::CannotInferVar { name, reason } => {
                    let reason = reason.localize();
                    (
                        base_db::tr!(
                            "无法推断局部变量 `{name}` 的类型：{reason}",
                            "Cannot infer type for local variable `{name}`: {reason}"
                        ),
                        DiagnosticCode::TypeMismatch,
                    )
                }
                InferDiagnosticKind::IntegerLiteralOutOfRange => (
                    base_db::trs!("整数太大", "Integer number too large").to_owned(),
                    DiagnosticCode::IntegerLiteralOutOfRange,
                ),
                InferDiagnosticKind::NotAnEnclosingClass { name } => (
                    base_db::tr!("`{name}` 不是外层类", "`{name}` is not an enclosing class"),
                    DiagnosticCode::NotEnclosingClass,
                ),
                InferDiagnosticKind::StaticMethodViaSuper { name, qualifier } => (
                    base_db::tr!(
                        "`{qualifier}` 的静态接口方法 `{name}` 不能通过 super 调用",
                        "Static interface method `{name}` of `{qualifier}` cannot be invoked via super"
                    ),
                    DiagnosticCode::StaticContext,
                ),
                InferDiagnosticKind::StaticMethodViaInstance { name } => (
                    base_db::tr!(
                        "静态接口方法 `{name}` 不能通过实例调用",
                        "Illegal static interface method call: `{name}` must be called through a type name"
                    ),
                    DiagnosticCode::StaticContext,
                ),
                InferDiagnosticKind::MissingMemberType { name, outer } => (
                    base_db::tr!(
                        "无法解析符号 `{name}`：`{outer}` 里没有这个成员类",
                        "Cannot resolve symbol `{name}`: `{outer}` has no such member type"
                    ),
                    DiagnosticCode::UnresolvedType,
                ),
                InferDiagnosticKind::InterfaceExpected => (
                    base_db::trs!("此处需要接口", "Interface expected here").to_owned(),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::InstanceofTypeParam { ty } => (
                    base_db::tr!(
                        "`instanceof` 后面需要具体类型，不能是类型变量 `{ty}`",
                        "Unexpected type for `instanceof`: type variable `{ty}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::InstanceofPatternUnchecked { from, to } => (
                    base_db::tr!(
                        "`{from}` 不能安全地转换成 `{to}`：模式里不允许未经检查的转换",
                        "`{from}` cannot be safely cast to `{to}`: unchecked conversion is not allowed in a pattern"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::InstanceofUnchecked { from, to } => (
                    base_db::tr!(
                        "`{from}` 不能安全地转换成 `{to}`：`instanceof` 后面需要可具体化的类型",
                        "`{from}` cannot be safely cast to `{to}`: `instanceof` requires a reifiable type"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::RecordPatternArity { required, found } => (
                    base_db::tr!(
                        "记录模式的嵌套模式个数不对：需要 {required}，实际是 {found}",
                        "Incorrect number of nested patterns (required: {required}) (found: {found})"
                    ),
                    DiagnosticCode::InvalidPattern,
                ),
                InferDiagnosticKind::RecordPatternNotRecord { ty } => (
                    base_db::tr!(
                        "解构模式只能用在记录类上，`{ty}` 不是记录类",
                        "deconstruction patterns can only be applied to records, {ty} is not a record"
                    ),
                    DiagnosticCode::InvalidPattern,
                ),
                InferDiagnosticKind::NewTypeVariable { ty } => (
                    base_db::tr!(
                        "不能实例化类型变量 `{ty}`：`new` 后面需要类类型",
                        "Unexpected type: cannot instantiate the type variable `{ty}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::ClassLiteralTypeVariable { ty } => (
                    base_db::tr!(
                        "不能从类型变量 `{ty}` 上取类字面量",
                        "Cannot select from a type variable `{ty}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::ClassLiteralParameterized { ty } => (
                    base_db::tr!(
                        "参数化类型 `{ty}` 的类字面量不合法",
                        "Illegal class literal for the parameterized type `{ty}`"
                    ),
                    DiagnosticCode::TypeMismatch,
                ),
                InferDiagnosticKind::InvalidArrayInitializer { ty } => (
                    base_db::tr!(
                        "`{ty}` 不能用数组初始化器赋初值",
                        "Illegal initializer for `{ty}`"
                    ),
                    DiagnosticCode::InvalidArrayCreation,
                ),
                InferDiagnosticKind::AmbiguousMethodRef {
                    name,
                    first,
                    second,
                } => (
                    base_db::tr!(
                        "方法引用 `{name}` 不明确：`{first}` 和 `{second}` 都匹配",
                        "Method reference `{name}` is ambiguous: both `{first}` and `{second}` match"
                    ),
                    DiagnosticCode::AmbiguousCall,
                ),
                InferDiagnosticKind::StaticMethodInBoundLookup { name, method } => (
                    base_db::tr!(
                        "方法引用不能通过实例限定符引用静态方法 `{method}`",
                        "Static method `{method}` cannot be referenced through a bound lookup (`{name}`)"
                    ),
                    DiagnosticCode::UnresolvedMethod,
                ),
                InferDiagnosticKind::InaccessibleMethodRef { name, class } => (
                    base_db::tr!(
                        "方法 `{name}` 在 `{class}` 中不可访问",
                        "`{name}` is not accessible in `{class}`"
                    ),
                    DiagnosticCode::InaccessibleMember,
                ),
            };
            out.push(Diagnostic {
                range,
                message,
                severity: Severity::Error,
                code,
                unused: false,
            });
        }
    }
}

/// 类及其所有祖先是否都解析成功：只有这样，"继承来的成员类型里也没有"才是确定的。
pub(crate) fn hierarchy_is_resolved(db: &dyn Db, class: hir::ClassId) -> bool {
    hierarchy_is_resolved_tracked(db, base_db::workspace(db), class)
}

/// 按类缓存：每个方法调用、每个带类型实参的名字都要判断一次。
#[salsa::tracked(returns(clone))]
fn hierarchy_is_resolved_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
    class: hir::ClassId,
) -> bool {
    std::iter::once(class)
        .chain(hir::all_supers(db, class).iter().copied())
        .all(|c| {
            hir::class_header(db, c).is_some_and(|data| {
                let declared = data.superclass.iter().count() + data.interfaces.len();
                hir::class_supertypes(db, c).len() == declared
            })
        })
}

/// `import static C.name` brings in a static field or method, and certainly no import brings in a type of
/// that name.
fn imports_only_members(db: &dyn Db, file: SourceFile, name: &hir::Name) -> bool {
    let platform = hir::Platform::of_file(db, file);
    hir::imports_static_member(db, file, name)
        && hir::item_tree(db, file).imports.iter().all(|import| {
            let path = &import.segments[..];
            let (path, is_member) = match path.split_last() {
                _ if import.is_on_demand => (path, false),
                Some((last, path)) if last == name => (path, true),
                _ => return true,
            };
            if !import.is_static && !import.is_on_demand {
                return false;
            }
            let Some(class) = hir::resolve_import_class_visible(db, file, path) else {
                // `import java.util.*`
                return !import.is_static;
            };
            let receiver = hir::Ty::class(class);
            hir::static_members_are_known(db, platform, class)
                && hir::member_type(db, class, name).is_none()
                && (!is_member
                    || hir::lookup_field(db, platform, &receiver, name).is_some()
                    || !hir::lookup_methods(db, platform, &receiver, name).is_empty())
        })
}

/// 按需 import 和模块导入都解析得了：只有这样，解析不了的简单名才确定是错的。
#[salsa::tracked(returns(clone))]
fn type_names_checkable(db: &dyn Db, file: SourceFile) -> bool {
    let platform = hir::Platform::of_file(db, file);
    let tree = hir::item_tree(db, file);
    let on_demand_ok = tree.imports.iter().filter(|i| i.is_on_demand).all(|i| {
        package_exists(db, platform, &i.segments.join("/"))
            || resolve_qualified_class(db, platform, &i.segments)
                .is_some_and(|class| !hir::only_in_library_file(db, file, class))
    });
    on_demand_ok
        && tree
            .module_imports
            .iter()
            .all(|module| hir::module_graph(db, file).get(module).is_some())
}

/// 文件里声明的类型名、类型参数名，以及单类型 import 带进来的名字（解析不了的 import 已经
/// 单独报过）。每次编辑后重新计算，但方法体里的编辑通常不改变它。按文件 LRU 淘汰，避免
/// 大工程所有文件的集合常驻。
#[salsa::tracked(returns(clone), lru = 256)]
fn known_type_names(db: &dyn Db, file: SourceFile) -> Arc<FxHashSet<String>> {
    let tree = hir::item_tree(db, file);
    let mut known: FxHashSet<String> = tree
        .imports
        .iter()
        .filter(|i| !i.is_on_demand)
        // 静态导入非静态成员类型并没有把这个名字带进作用域
        .filter(|i| {
            if !i.is_static {
                return true;
            }
            let Some((last, qualifier)) = i.segments.split_last() else {
                return true;
            };
            let Some(class) = hir::resolve_import_class_visible(db, file, qualifier) else {
                return hir::explicit_import_in_replaced_jar(db, file, &i.segments, true)
                    .unwrap_or(true);
            };
            hir::member_type(db, class, last).is_none_or(|member| {
                hir::class_header(db, member).is_none_or(|data| data.flags.is_static())
            })
        })
        .filter_map(|i| i.segments.last().map(|s| s.to_string()))
        .collect();
    let root = base_db::parse(db, file).syntax_node();
    for node in root.descendants() {
        if matches!(
            node.kind(),
            SyntaxKind::CLASS_DECL
                | SyntaxKind::INTERFACE_DECL
                | SyntaxKind::ENUM_DECL
                | SyntaxKind::RECORD_DECL
                | SyntaxKind::ANNOTATION_TYPE_DECL
        ) {
            if let Some(name) = node.children().find_map(ast::Name::cast) {
                known.insert(name.text().to_string());
            }
        }
        // 匿名类体里声明的类型参数（泛型方法的 `<P_IN>`）作用域解析不全，仍然按已知处理
        if node.kind() == SyntaxKind::TYPE_PARAM
            && node.ancestors().any(|ancestor| {
                ancestor.kind() == SyntaxKind::CLASS_BODY
                    && ancestor
                        .parent()
                        .is_some_and(|parent| parent.kind() == SyntaxKind::NEW_EXPR)
            })
        {
            if let Some(name) = node.children().find_map(ast::Name::cast) {
                known.insert(name.text().to_string());
            }
        }
    }
    Arc::new(known)
}

/// 类型位置上解析不了的类型名：声明的类型、类型实参、`new`、强制转换、`throws`、`catch`、
/// 注解名等。
///
/// 只报确定的：带限定符的名字只在限定符解析成已知的类（继承链完整）或已知的包时才报；
/// 没有登记成类的匿名类里的名字只在能确定它不是父类型继承来的成员类型时才报
/// （`outer.new Inner() { ... }`、枚举常量的类体里一律不报）；有按需 import 解析不了的文件不报。
/// `infer`: the ones that say nothing in a statement that is not finished.
fn unresolved_types(view: &View<'_>, out: &mut Vec<Diagnostic>, infer: &mut Vec<Diagnostic>) {
    let (db, file, sema) = (view.db, view.file, &view.sema);
    if !type_names_checkable(db, file) {
        return;
    }
    // 文件里声明的和 import 带进来的名字：只在遇到解析不了的名字时才读（加一条 import 会
    // 改变它，读了它的体都得重新检查）
    let mut known: Option<Arc<FxHashSet<String>>> = None;

    let mut resolved_hierarchy: FxHashMap<hir::ClassId, bool> = FxHashMap::default();
    let mut resolved_names: FxHashMap<(hir::TypeScope, hir::Name), bool> = FxHashMap::default();
    for node in view.nodes() {
        // 限定注解名（`@java.lang.Missing`、`@Outer.Missing`）
        if let Some(annotation) = ast::Annotation::cast(node.clone()) {
            if let Some(name) = annotation.name().filter(|name| name.qualifier().is_some()) {
                let names = annotation_name_refs(&name);
                let known = known
                    .get_or_insert_with(|| known_type_names(db, file))
                    .clone();
                if let Some(diagnostic) =
                    unresolved_qualified_names(db, sema, file, &names, &known, annotation.syntax())
                {
                    out.push(diagnostic);
                }
                continue;
            }
        }
        let name_ref = if let Some(class_ty) = ast::ClassType::cast(node.clone()) {
            if node
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::CLASS_TYPE)
            {
                continue;
            }
            if class_ty.qualifier().is_some() {
                let names = known
                    .get_or_insert_with(|| known_type_names(db, file))
                    .clone();
                if let Some(diagnostic) =
                    unresolved_qualified_type(db, sema, file, &class_ty, &names)
                {
                    out.push(diagnostic);
                }
                continue;
            }
            class_ty.name_ref()
        } else if let Some(annotation) = ast::Annotation::cast(node.clone()) {
            // 注解名是 `QualifiedName`，不是 `ClassType`：只查简单名 `@Foo`
            annotation
                .name()
                .filter(|name| name.qualifier().is_none())
                .and_then(|name| name.name_ref())
        } else {
            continue;
        };
        let Some(name_ref) = name_ref else {
            continue;
        };
        let name = name_ref.text();
        if name == "var" {
            continue;
        }
        if may_inherit_from_anonymous_class(sema, file, &node) {
            continue;
        }
        // `outer.new Inner()`：`Inner` 是 `outer` 的类型的成员，不按简单名解析
        let qualified_new = node.parent().is_some_and(|p| {
            p.kind() == SyntaxKind::NEW_EXPR && p.children().any(|c| ast::Expr::can_cast(c.kind()))
        });
        if qualified_new {
            continue;
        }
        let scope = sema.type_scope(file, &node);
        if name == "__" && is_lombok_onx_placeholder(db, &scope, &node) {
            continue;
        }
        // 同一个作用域里同一个名字只解析一次
        let resolved = *resolved_names
            .entry((scope, name.clone()))
            .or_insert_with(|| hir::resolve_simple_type(db, &scope, &name).is_some());
        if resolved || hir::borrowed_simple_type(db, file, &name).is_some() {
            continue;
        }
        // 文件里声明的名字：解析不到时一般当作"拿不准"放过。但同名局部类声明在引用之后时，
        // 这个名字此刻确实不可见（javac: cannot find symbol），要照常报。
        let known_here = known
            .get_or_insert_with(|| known_type_names(db, file))
            .contains(name.as_str())
            && !hir::local_class_declared_later(db, &scope, &name);
        // `when` of a static import is mostly a call that broken code around it turns into a type: only a
        // name after it on the same line shows a declaration
        let imported_member = known_here && imports_only_members(db, file, &name);
        if known_here && !imported_member
            || imported_member
                && (is_unfinished(&view.root, name_ref.syntax().text_range())
                    || !is_followed_by_name(&view.root, name_ref.syntax().text_range(), false))
        {
            continue;
        }
        let on_demand = hir::on_demand_import_candidates(db, file, &name);
        // 外围各层类的继承链必须完整，否则名字可能是没解析出来的父类型的成员类型。
        // 类自己的成员类型在类头里不参与解析，所以类头里的名字从外层类查起：否则类头里
        // 解析不了的父类型（`implements Missing`）让自己的继承链不完整，从而永远不报。
        // 记录的组件也写在类头里
        let in_header = scope.in_class_header
            || node
                .ancestors()
                .take_while(|n| n.kind() != SyntaxKind::CLASS_BODY)
                .any(|n| n.kind() == SyntaxKind::RECORD_DECL);
        let mut enclosing = if in_header {
            scope.class.and_then(|class| hir::outer_class(db, class))
        } else {
            scope.class
        };
        let mut reliable = true;
        while let Some(class) = enclosing {
            let ok = *resolved_hierarchy
                .entry(class)
                .or_insert_with(|| hierarchy_is_resolved(db, class))
                && (!imported_member || hir::static_members_are_known(db, view.platform, class));
            if !ok {
                reliable = false;
                break;
            }
            enclosing = hir::outer_class(db, class);
        }
        if !reliable {
            continue;
        }
        let ambiguous = if on_demand.len() > 1 {
            on_demand
        } else {
            hir::module_import_candidates(db, file, &name)
        };
        let message = if ambiguous.len() > 1 {
            let names: Vec<String> = ambiguous
                .iter()
                .map(|class| class.binary_name(db).replace(['/', '$'], "."))
                .collect();
            base_db::tr!(
                "类型 `{name}` 不明确：导入同时带进了 {}",
                "Type `{name}` is ambiguous: imports bring in {}",
                names.join(", ")
            )
        } else {
            base_db::tr!("无法解析类型 `{name}`", "Cannot resolve type `{name}`")
        };
        let out = if imported_member {
            &mut *infer
        } else {
            &mut *out
        };
        out.push(Diagnostic {
            range: name_ref.syntax().text_range(),
            message,
            severity: Severity::Error,
            code: DiagnosticCode::UnresolvedType,
            unused: false,
        });
    }
}

/// Lombok 的 javac7/8 onX 写法：构造器注解的 `onConstructor`/`onConstructor_`，
/// Getter/Setter/With/Wither/WithBy 的 `onMethod`/`onMethod_`，以及
/// Setter/With/Wither/EqualsAndHashCode 的 `onParam`/`onParam_`。
/// Lombok 在 javac 解析注解类型前移除 `@__` 包装，因此 `__` 无需解析。
fn is_lombok_onx_placeholder(db: &dyn Db, scope: &hir::TypeScope, node: &SyntaxNode) -> bool {
    let Some(arg) = node.parent().and_then(ast::AnnotationArg::cast) else {
        return false;
    };
    let Some(key) = arg.name_ref() else {
        return false;
    };
    let Some(owner) = arg
        .syntax()
        .parent()
        .and_then(|p| p.parent())
        .and_then(ast::Annotation::cast)
    else {
        return false;
    };
    let Some(name) = owner.name() else {
        return false;
    };
    let Some(hir::TypeNs::Class(class)) = hir::resolve_type_path(db, scope, &name.segments())
    else {
        return false;
    };
    hir::lombok_onx_element(&class.binary_name(db), key.text().as_str()).is_some()
}

/// 节点在没有登记成类的匿名类（`outer.new Inner() { ... }`）里面：简单名可能是它的父类型继承来的
/// 成员类型。
fn may_inherit_from_anonymous_class(
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &syntax::SyntaxNode,
) -> bool {
    node.ancestors().any(|ancestor| {
        ancestor.kind() == SyntaxKind::CLASS_BODY
            && ancestor.parent().is_some_and(|owner| {
                matches!(
                    owner.kind(),
                    SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
                )
            })
            && sema.anonymous_class_of_body(file, &ancestor).is_none()
    })
}

/// 带限定符的类型名 `a.b.Missing` / `Outer.Missing`：从左往右逐段解析，第一段按简单名
/// 解析（解析不了时当作包名），之后每段是上一段的类的成员类型，或上一段的包里的类 / 子包。
/// 某一段在一个继承链完整的类里找不到成员类型，或者在一个已知的包里既不是类也不是子包时报错。
fn unresolved_qualified_type(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class_ty: &ast::ClassType,
    known: &FxHashSet<String>,
) -> Option<Diagnostic> {
    let mut names = Vec::new();
    let mut cur = Some(class_ty.clone());
    while let Some(ty) = cur {
        names.push(ty.name_ref()?);
        cur = ty.qualifier();
    }
    names.reverse();
    if may_inherit_from_anonymous_class(sema, file, class_ty.syntax()) {
        return None;
    }
    unresolved_qualified_names(db, sema, file, &names, known, class_ty.syntax())
}

/// 限定名 `a.b.Missing` / `Outer.Missing` 从第一段开始逐段解析。第一段解析不成类型时
/// 当作包名；包不存在就说明整个限定名不可能成立，报在第一个找不到的段上。
fn unresolved_qualified_names(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    names: &[ast::NameRef],
    known: &FxHashSet<String>,
    anchor: &SyntaxNode,
) -> Option<Diagnostic> {
    let platform = sema.platform(file);
    enum Prefix {
        Class(hir::ClassId),
        /// 包名，以及它是不是已知的包（`java` 这样只有子包的前缀不一定登记过）
        Package(String, bool),
    }
    let (first, rest) = names.split_first()?;
    let first_text = first.text();
    let scope = sema.type_scope(file, anchor);
    let mut prefix = match hir::resolve_simple_type(db, &scope, &first_text) {
        Some(hir::TypeNs::Class(class)) => Prefix::Class(class),
        Some(hir::TypeNs::TypeParam(_)) => return None,
        None => {
            // 文件里声明或 import 了这个名字却解析不出来：拿不准，不当作包
            if known.contains(first_text.as_str()) {
                return None;
            }
            // `Shared.Inner`：`Shared` 只在编译这个模块时才有，成员类型还是要存在
            let members: Vec<hir::Name> = rest.iter().map(|name| name.text()).collect();
            if hir::borrowed_simple_type(db, file, &first_text)
                .and_then(|class| hir::borrowed_member_type(db, file, class, &members))
                .is_some()
            {
                return None;
            }
            Prefix::Package(
                first_text.to_string(),
                package_exists(db, platform, &first_text),
            )
        }
    };
    for (idx, name) in rest.iter().enumerate() {
        let text = name.text();
        prefix = match prefix {
            Prefix::Class(class) => match hir::member_type(db, class, &text) {
                Some(member) => Prefix::Class(member),
                None => {
                    let supers = hir::all_supers_from(db, platform, class);
                    let mut classes = std::iter::once(class).chain(supers.iter().copied());
                    if !hierarchy_is_resolved(db, class)
                        || typeck::lombok_involved(db, class)
                            && classes.any(|class| hir::lombok_may_add_static(db, class, &text))
                    {
                        return None;
                    }
                    return Some(unresolved_segment(&names[..idx + 2], name));
                }
            },
            Prefix::Package(package, true) => {
                let qualified = format!("{package}/{text}");
                if let Some(class) = hir::lookup_class(db, platform, &qualified)
                    .filter(|&class| !hir::only_in_library_file(db, file, class))
                    .or_else(|| hir::lookup_class_from(db, Some(file), &qualified))
                {
                    Prefix::Class(class)
                } else if package_exists(db, platform, &qualified) {
                    Prefix::Package(qualified, true)
                } else {
                    return Some(unresolved_segment(&names[..idx + 2], name));
                }
            }
            // 前缀本身不是已知的包：限定名不可能是合法的类型名
            Prefix::Package(_, false) => return Some(unresolved_segment(&names[..idx + 2], name)),
        };
    }
    None
}

/// 注解名是 `QualifiedName`，也需要同样的逐段检查。
fn annotation_name_refs(name: &ast::QualifiedName) -> Vec<ast::NameRef> {
    let mut res = Vec::new();
    let mut cur = Some(name.clone());
    while let Some(q) = cur {
        if let Some(name) = q.name_ref() {
            res.push(name);
        }
        cur = q.qualifier();
    }
    res.reverse();
    res
}

fn unresolved_segment(path: &[ast::NameRef], name: &ast::NameRef) -> Diagnostic {
    let path = path
        .iter()
        .map(|n| n.text().to_string())
        .collect::<Vec<_>>()
        .join(".");
    Diagnostic {
        range: name.syntax().text_range(),
        message: base_db::tr!("无法解析类型 `{path}`", "Cannot resolve type `{path}`"),
        severity: Severity::Error,
        code: DiagnosticCode::UnresolvedType,
        unused: false,
    }
}

/// 除 import 以外，文件里出现过的全部标识符，加上文档注释里引用的类型（`{@link Foo}`、
/// `@see Foo`、`@throws Foo` 的第一段，还有 `///` 注释里的 `[Foo]`）。普通注释里的词不算：注释掉的代码不再用到它导入的类。
pub fn used_identifiers(cu: &ast::CompilationUnit) -> FxHashSet<String> {
    let mut used = FxHashSet::default();
    // 只需要名字和是否位于 import 内，直接遍历绿树，不为每个 token 创建游标。
    let green = cu.syntax().green();
    let mut stack = vec![(green.children(), false)];
    // 连续的 `///` 行合起来是一条文档注释（JEP 467）
    let mut markdown = String::new();
    while let Some((children, in_import)) = stack.last_mut() {
        let Some(child) = children.next() else {
            stack.pop();
            continue;
        };
        let in_import = *in_import;
        let kind = SyntaxKind::from_u16(child.kind().0);
        if let syntax::NodeOrToken::Token(token) = &child {
            let text = token.text();
            if kind == SyntaxKind::LINE_COMMENT && text.starts_with("///") {
                markdown.push_str(text);
                markdown.push('\n');
            } else if !markdown.is_empty()
                && !(kind == SyntaxKind::WHITESPACE && text.matches('\n').count() < 2)
            {
                use_doc_types(&markdown, &mut used);
                markdown.clear();
            }
        }
        match child {
            syntax::NodeOrToken::Node(node) => {
                stack.push((
                    node.children(),
                    in_import || kind == SyntaxKind::IMPORT_DECL,
                ));
            }
            syntax::NodeOrToken::Token(token) if kind == SyntaxKind::IDENT && !in_import => {
                if !used.contains(token.text()) {
                    used.insert(token.text().to_owned());
                }
            }
            syntax::NodeOrToken::Token(token)
                if kind.is_trivia()
                    && token.text().starts_with("/**")
                    && token.text() != "/**/" =>
            {
                use_doc_types(token.text(), &mut used);
            }
            _ => {}
        }
    }
    if !markdown.is_empty() {
        use_doc_types(&markdown, &mut used);
    }
    used
}

/// 文档注释里引用的类型，只记第一段。
fn use_doc_types(comment: &str, used: &mut FxHashSet<String>) {
    for target in ide_db::doc_links::doc_targets(comment) {
        let ty = match target {
            ide_db::doc_links::DocTarget::Type(path) => path,
            ide_db::doc_links::DocTarget::Member { ty, .. } => ty,
            _ => continue,
        };
        if let Some(first) = ty.into_iter().next() {
            used.insert(first);
        }
    }
}

/// 暂停（`true`）或恢复本 crate 所有带 LRU 查询的上限（和各自属性里的值一致），
/// 见 `ide::AnalysisHost::release_replaced_results`。
pub fn suspend_lru(db: &mut dyn Db, suspend: bool) {
    let cap_64 = if suspend { usize::MAX } else { 64 };
    let cap_256 = if suspend { usize::MAX } else { 256 };
    let cap_2048 = if suspend { usize::MAX } else { 2048 };
    used_identifiers_in_file::set_lru_capacity(db, cap_64);
    bodies_tracked::set_lru_capacity(db, cap_256);
    known_type_names::set_lru_capacity(db, cap_256);
    body_basic::set_lru_capacity(db, cap_2048);
    body_full::set_lru_capacity(db, cap_2048);
    may_be_static::suspend_lru(db, suspend);
}

/// 同 [`used_identifiers`]，按文件缓存：整理 import 的代码操作和未使用 import 的诊断
/// 在同一次编辑上共用一次遍历。
#[salsa::tracked(returns(clone), lru = 64)]
pub fn used_identifiers_in_file(db: &dyn Db, file: SourceFile) -> Arc<FxHashSet<String>> {
    let cu = base_db::parse(db, file).tree();
    Arc::new(used_identifiers(&cu))
}

fn import_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    config: &DiagnosticsConfig,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let cu = base_db::parse(db, file).tree();
    let used = used_identifiers_in_file(db, file);
    let mut seen: FxHashSet<(bool, bool, String)> = FxHashSet::default();
    // JLS 7.5.1：单类型 import 的简单名不能和本编译单元的顶层类型重名。
    let top_level: FxHashSet<String> = cu
        .type_decls()
        .filter_map(|decl| decl.name())
        .map(|name| name.text().to_string())
        .collect();
    let package_name = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| name.text())
        .unwrap_or_default();
    // 单类型 import 的简单名 -> 最近一次导入的全名。相同的 import 写两遍是合法的，
    // 只有简单名相同而全名不同才报错。
    let mut single_type: FxHashMap<String, String> = FxHashMap::default();

    let access = module_access::module_access(db, file);
    // Only files in a named module need the module graph.
    let access_graph = access.as_ref().map(|_| hir::module_graph(db, file));
    for import in cu.imports() {
        let Some(name) = import.name() else { continue };
        // 模块导入：模块不存在、或者当前模块没有读取它时报错（类路径上一个模块也没有时说明没找到
        // JDK，不报）；不提示"未使用"
        if import.is_module() {
            let graph = hir::module_graph(db, file);
            let module = name.text();
            if graph.get(&module).is_none() && !graph.is_empty() {
                out.push(Diagnostic {
                    range: name.syntax().text_range(),
                    message: base_db::tr!("找不到模块 `{}`", "Module `{}` not found", module),
                    severity: Severity::Error,
                    code: DiagnosticCode::UnresolvedImport,
                    unused: false,
                });
            } else if !graph.is_empty() {
                if let Some(message) = access
                    .as_ref()
                    .and_then(|access| access.check_module_import(&module))
                {
                    out.push(Diagnostic {
                        range: name.syntax().text_range(),
                        message,
                        severity: Severity::Error,
                        code: DiagnosticCode::UnresolvedImport,
                        unused: false,
                    });
                }
            }
            continue;
        }
        let segments = name.segments();
        let Some(last) = segments.last() else {
            continue;
        };
        let range = import.syntax().text_range();
        let is_static = import.is_static();
        let on_demand = import.is_on_demand();

        // 单类型 import 至少要有一个包名：`import A;` 是从无名包导入，javac 直接报
        // `'.' expected`。
        if !is_static && !on_demand && segments.len() < 2 {
            out.push(Diagnostic {
                range: name.syntax().text_range(),
                message: base_db::tr!(
                    "不能从无名包导入类型 `{}`",
                    "cannot import type `{}` from the unnamed package",
                    name.text()
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnresolvedImport,
                unused: false,
            });
            continue;
        }
        // 能否解析
        // 只认这个文件看得到的类和包（模块依赖之外的、主代码里的测试类都不算）
        let resolved = if on_demand {
            hir::resolve_import_class_visible(db, file, &segments).is_some()
                || (!is_static && hir::package_visible_from(db, file, &segments.join("/")))
        } else if is_static {
            // 只确认类存在；成员可能是继承来的或由注解处理器生成
            segments.len() >= 2
                && hir::resolve_import_class_visible(db, file, &segments[..segments.len() - 1])
                    .is_some()
        } else {
            hir::resolve_import_class_visible(db, file, &segments).is_some()
                || hir::class_in_replaced_jar(db, file, &segments)
        };
        let resolved = resolved
            || (!on_demand
                && hir::explicit_import_in_replaced_jar(db, file, &segments, is_static).is_some());
        if !resolved && !borrowed_import(db, file, &segments, is_static, on_demand) {
            out.push(Diagnostic {
                range: name.syntax().text_range(),
                message: base_db::tr!(
                    "无法解析 import `{}`",
                    "Cannot resolve import `{}`",
                    name.text()
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnresolvedImport,
                unused: false,
            });
            continue;
        }

        // 无名包里的类型不能被 import（类和成员类型都不行）
        let imported_class = if on_demand {
            None
        } else if is_static {
            hir::resolve_import_class_visible(db, file, &segments[..segments.len() - 1])
        } else {
            hir::resolve_import_class_visible(db, file, &segments)
        };
        if imported_class
            .and_then(|class| hir::class_header(db, class))
            .is_some_and(|data| data.package().is_empty())
        {
            out.push(Diagnostic {
                range: name.syntax().text_range(),
                message: base_db::tr!(
                    "不能从无名包导入 `{}`",
                    "cannot import `{}` from the unnamed package",
                    name.text()
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnresolvedImport,
                unused: false,
            });
            continue;
        }

        // 命名模块里只能导入读得到、并且导出了的包里的类
        if let (Some(access), Some(graph)) = (&access, &access_graph) {
            let class_segments = if is_static && !on_demand {
                &segments[..segments.len() - 1]
            } else {
                &segments[..]
            };
            let message = match hir::resolve_import_class_visible(db, file, class_segments) {
                Some(class) => access.check_class(db, graph, class),
                None if on_demand && !is_static => access.check_package(graph, &segments.join("/")),
                None => None,
            };
            if let Some(message) = message {
                out.push(Diagnostic {
                    range: name.syntax().text_range(),
                    message,
                    severity: Severity::Error,
                    code: DiagnosticCode::InaccessibleMember,
                    unused: false,
                });
                continue;
            }
        }

        // 单个静态导入 `import static Type.member;`：成员必须存在并且是静态的。
        // 按需导入（`Type.*`）没法逐个确认，不在这里检查。
        if is_static && !on_demand {
            if let Some(class) =
                hir::resolve_import_class_visible(db, file, &segments[..segments.len() - 1])
            {
                static_import_member(
                    db,
                    file,
                    platform,
                    class,
                    last.as_str(),
                    name.syntax().text_range(),
                    out,
                );
            }
        }

        // JLS 7.5.1：单类型 import 之间、以及和本文件的顶层类型之间不能简单名相同。
        // 按需 import 和静态 import 不参与；解析不了的 import 已经单独报过。
        if !is_static && !on_demand {
            let simple = last.as_str();
            let full = name.text();
            let duplicate = single_type
                .get(simple)
                .is_some_and(|previous| previous != &full);
            single_type.insert(simple.to_owned(), full.clone());
            // `package p; import p.List; class List {}` 导入的就是本文件里的类型，javac 接受。
            let imports_self =
                !package_name.is_empty() && full == format!("{package_name}.{simple}");
            if duplicate {
                out.push(Diagnostic {
                    range: name.syntax().text_range(),
                    message: base_db::tr!(
                        "简单名相同的类型已由 `{}` 的单类型 import 定义过",
                        "a type with the same simple name is already defined by the single-type-import of `{}`",
                        simple
                    ),
                    severity: Severity::Error,
                    code: DiagnosticCode::ConflictingImport,
                    unused: false,
                });
            } else if !imports_self && top_level.contains(simple) {
                out.push(Diagnostic {
                    range: name.syntax().text_range(),
                    message: base_db::tr!(
                        "`{}` 已经在这个编译单元里定义过",
                        "`{}` is already defined in this compilation unit",
                        simple
                    ),
                    severity: Severity::Error,
                    code: DiagnosticCode::ConflictingImport,
                    unused: false,
                });
            }
        }

        if !config.unused_imports {
            continue;
        }
        let duplicate = !seen.insert((is_static, on_demand, name.text()));
        let unused = duplicate || (!on_demand && !used.contains(last.as_str()));
        if unused {
            out.push(Diagnostic {
                range,
                message: if duplicate {
                    base_db::tr!("重复的 import `{}`", "Duplicate import `{}`", name.text())
                } else {
                    base_db::tr!("未使用的 import `{}`", "Unused import `{}`", name.text())
                },
                severity: Severity::Hint,
                code: DiagnosticCode::UnusedImport,
                unused: true,
            });
        }
    }
}

/// 命名模块里，声明和表达式里提到的类型也必须在读得到、并且导出了的包里（JLS §7.7）。
///
/// 处理 [`ast::ClassType`]（字段 / 形参 / 类型实参 / 强制转换 / extends / implements / throws /
/// catch / 记录组件等所有写类型的位置）、注解类型和 lambda / 方法引用的目标函数式接口。import 行由
/// [`import_diagnostics`] 负责，这里跳过。只在没有语法错误时调用。
fn module_type_visibility_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    let Some(access) = module_access::module_access(db, file) else {
        return;
    };
    let graph = hir::module_graph(db, file);
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    // 同一个成员里已经写出来的类型：那里已经报过，目标类型不再重复报。
    // 例如 `api.setFn(x -> x)` 和 `api.setFn(Foo::bar)` 的目标类型没有写出来。
    let mut mentioned: FxHashSet<(TextRange, hir::ClassId)> = FxHashSet::default();
    let mut functional_exprs: Vec<(ast::Expr, TextRange)> = Vec::new();
    for node in root.descendants() {
        if node
            .ancestors()
            .any(|ancestor| ancestor.kind() == SyntaxKind::IMPORT_DECL)
        {
            continue;
        }
        if let Some(class_ty) = ast::ClassType::cast(node.clone()) {
            // 限定名逐段展开成嵌套的 ClassType，只看最外层：类型实参是独立的节点
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == SyntaxKind::CLASS_TYPE)
            {
                continue;
            }
            let ty = sema.resolve_type(file, &ast::Type::ClassType(class_ty.clone()));
            let hir::Ty::Class(class, _) = ty else {
                continue;
            };
            mentioned.insert((member_range(&node), class));
            if let Some(message) = access.check_class(db, &graph, class) {
                out.push(Diagnostic {
                    range: class_ty.syntax().text_range(),
                    message,
                    severity: Severity::Error,
                    code: DiagnosticCode::InaccessibleMember,
                    unused: false,
                });
            }
        } else if let Some(annotation) = ast::Annotation::cast(node.clone()) {
            let Some(name) = annotation.name() else {
                continue;
            };
            let scope = sema.type_scope(file, annotation.syntax());
            let Some(hir::TypeNs::Class(class)) =
                hir::resolve_type_path(db, &scope, &name.segments())
            else {
                continue;
            };
            mentioned.insert((member_range(&node), class));
            if let Some(message) = access.check_class(db, &graph, class) {
                out.push(Diagnostic {
                    range: name.syntax().text_range(),
                    message,
                    severity: Severity::Error,
                    code: DiagnosticCode::InaccessibleMember,
                    unused: false,
                });
            }
        } else if let Some(expr @ (ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))) =
            ast::Expr::cast(node.clone())
        {
            functional_exprs.push((expr, member_range(&node)));
        }
    }
    // lambda / 方法引用的目标函数式接口：写在别处的目标类型已经报过时不重复
    for (expr, member) in functional_exprs {
        let Some(hir::Ty::Class(class, _)) = sema.type_of_expr(file, &expr) else {
            continue;
        };
        if mentioned.contains(&(member, class)) {
            continue;
        }
        if let Some(message) = access.check_class(db, &graph, class) {
            out.push(Diagnostic {
                range: expr.syntax().text_range(),
                message,
                severity: Severity::Error,
                code: DiagnosticCode::InaccessibleMember,
                unused: false,
            });
        }
    }
}

/// 节点所在的成员声明（方法、构造器、字段、枚举常量、初始化块）的范围；不在这样的成员里时
/// 用节点自己的范围。用来把同一个成员里写出来的类型归到一起。
fn member_range(node: &SyntaxNode) -> TextRange {
    node.ancestors()
        .find(|ancestor| {
            matches!(
                ancestor.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::FIELD_DECL
                    | SyntaxKind::ENUM_CONSTANT
                    | SyntaxKind::INITIALIZER_BLOCK
            )
        })
        .map_or_else(|| node.text_range(), |member| member.text_range())
}

/// 解析不了的 import 指向的是 [`hir::borrowed_class`]（或它的成员、它的包）：编译时是有的，不报。
/// 单个静态导入的成员要由归属模块的那一份直接声明、是静态的并且可访问。
fn borrowed_import(
    db: &dyn Db,
    file: SourceFile,
    segments: &[hir::Name],
    is_static: bool,
    on_demand: bool,
) -> bool {
    if !hir::borrows_sources(db, base_db::workspace(db)) {
        return false;
    }
    let platform = hir::Platform::of_file(db, file);
    if on_demand || !is_static {
        if hir::borrowed_qualified_type(db, file, segments).is_some() {
            return true;
        }
        if !on_demand || is_static {
            return false;
        }
        let classes = hir::package_classes(db, platform, &segments.join("/"));
        let mut borrowed = classes.iter().filter(|name| {
            let class = std::slice::from_ref(*name);
            hir::borrowed_qualified_type(db, file, &[segments, class].concat()).is_some()
        });
        // 别的按需导入也带进同名的类型时，用到它有歧义
        let used = used_identifiers_in_file(db, file);
        let unique = |name: &hir::Name| {
            !used.contains(name.as_str())
                || hir::on_demand_import_candidates(db, file, name).is_empty()
        };
        return borrowed.next().is_some_and(unique) && borrowed.all(unique);
    }
    let Some((member, qualifier)) = segments.split_last() else {
        return false;
    };
    let Some(class) = hir::borrowed_qualified_type(db, file, qualifier) else {
        return false;
    };
    let usable = |flags: hir::Modifiers| {
        flags.is_static()
            && match flags.visibility() {
                hir::Visibility::Public => true,
                hir::Visibility::Private => false,
                _ => hir::class_header(db, class)
                    .is_some_and(|data| data.package() == hir::file_scope(db, file).package()),
            }
    };
    hir::borrowed_member_type(db, file, class, std::slice::from_ref(member))
        .and_then(|member| hir::class_header(db, member))
        .is_some_and(|data| data.flags.is_static())
        || hir::class_data(db, class).is_some_and(|data| {
            let fields = data.fields.iter().map(|field| (&field.name, field.flags));
            let methods = data
                .methods
                .iter()
                .map(|method| (&method.name, method.flags));
            fields
                .chain(methods)
                .any(|(name, flags)| name == member && usable(flags))
        })
}

/// 单个静态导入 `import static Type.member;` 的成员检查：成员必须存在，并且至少有一个
/// 同名的静态字段 / 方法（成员类型也算）。继承来的静态成员同样合法。
///
/// 只在继承层次完全解析、不涉及 Lombok 时下结论：注解处理器可能凭空生成成员，
/// 拿不准时宁可放过。
fn static_import_member(
    db: &dyn Db,
    file: SourceFile,
    platform: hir::Platform,
    class: hir::ClassId,
    member: &str,
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    if !hierarchy_is_resolved(db, class) || typeck::lombok_involved(db, class) {
        return;
    }
    let scope = hir::file_scope(db, file);
    let package = scope.package();
    let receiver = hir::Ty::class(class);
    let accessible =
        |flags, declaring| static_import_accessible(db, class, declaring, flags, package);
    let mut found_static = false;
    let field = match hir::inherited_field(db, platform, &receiver, member) {
        hir::InheritedField::One(field) => Some(field),
        hir::InheritedField::None => None,
        hir::InheritedField::Ambiguous => {
            // One import may name several inherited fields. Preserve the original
            // conservative handling when there is no unique field to test.
            if hir::lookup_field(db, platform, &receiver, member).is_some_and(|field| {
                hir::field_flags(db, field.id).is_none_or(|flags| flags.is_static())
            }) {
                return;
            }
            None
        }
    };
    if let Some(field) = field {
        let Some(flags) = hir::field_flags(db, field.id) else {
            return;
        };
        if flags.is_static() {
            found_static = true;
            if accessible(flags, field.id.class) {
                return;
            }
        }
    }
    for method in hir::lookup_methods(db, platform, &receiver, member) {
        if let Some(data) = hir::method_data(db, method.id) {
            if data.flags.is_static() {
                found_static = true;
                if accessible(data.flags, method.id.class) {
                    return;
                }
            }
        }
    }
    // Member types can be inherited along multiple paths. Usually the existing
    // member lookup already finds the accessible declaration; only inspect
    // alternate paths when the first candidate is inaccessible or non-static.
    if let Some(nested) = hir::member_type(db, class, member) {
        let Some(data) = hir::class_header(db, nested) else {
            return;
        };
        if data.flags.is_static() {
            found_static = true;
            let declaring = hir::outer_class(db, nested).unwrap_or(class);
            if accessible(data.flags, declaring) {
                return;
            }
        }
        let mut pending = vec![class];
        let mut visited = FxHashSet::default();
        while let Some(current) = pending.pop() {
            if !visited.insert(current) {
                continue;
            }
            if let Some(nested) = hir::nested_class(db, current, member) {
                let Some(data) = hir::class_header(db, nested) else {
                    return;
                };
                if data.flags.is_static() {
                    let declaring = hir::outer_class(db, nested).unwrap_or(current);
                    if accessible(data.flags, declaring) {
                        return;
                    }
                }
                // A declaration hides ancestors on this path, but another path
                // might still provide an accessible static member type.
                continue;
            }
            pending.extend(hir::direct_supers(db, current).iter().copied());
        }
    }
    let (message, code) = if found_static {
        (
            base_db::tr!(
                "不能访问静态导入的成员 `{}`",
                "Static import member `{}` is not accessible",
                member
            ),
            DiagnosticCode::InaccessibleMember,
        )
    } else {
        (
            base_db::tr!(
                "无法解析静态导入的成员 `{}`",
                "Cannot resolve static import member `{}`",
                member
            ),
            DiagnosticCode::UnresolvedImport,
        )
    };
    out.push(Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code,
        unused: false,
    });
}

/// JLS 7.5.3: access at an import declaration is not inside a class body,
/// even if the compilation unit later declares a subclass of the qualifier.
fn static_import_accessible(
    db: &dyn Db,
    qualifier: hir::ClassId,
    declaring: hir::ClassId,
    flags: hir::Modifiers,
    package: &str,
) -> bool {
    use hir::Visibility;
    let declaring_name = declaring.binary_name(db);
    if declaring_name.contains('\\') || package.contains('\\') {
        // Package comparison is uncertain for unnormalized Unicode escapes.
        return true;
    }
    let declaring_package = declaring_name
        .rsplit_once('/')
        .map_or("", |(package, _)| package);
    match flags.visibility() {
        Visibility::Public => true,
        Visibility::Private => false,
        Visibility::Protected => declaring_package == package,
        Visibility::Package => {
            if declaring_package != package {
                return false;
            }
            // A package-private declaration is not inherited through a class
            // in a different package, even if a later subclass returns to the
            // original package. Named imports use the qualifier's members.
            let mut pending = vec![qualifier];
            let mut visited = FxHashSet::default();
            while let Some(current) = pending.pop() {
                if current == declaring {
                    return true;
                }
                if !visited.insert(current) {
                    continue;
                }
                let name = current.binary_name(db);
                if name.contains('\\') {
                    return true;
                }
                if name.rsplit_once('/').map_or("", |(package, _)| package) != declaring_package {
                    continue;
                }
                pending.extend(hir::direct_supers(db, current).iter().copied());
            }
            false
        }
    }
}

/// 可以简化的写法（快速修复用）。
pub fn simplification_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let view = View::file(db, file);
    let mut res = Vec::new();
    inspections::simplifications(&view, &mut res);
    field_final::field_may_be_final(&view, &mut res);
    redundant_modifiers::redundant_modifiers(view.nodes(), &mut res);
    jumps::redundant_jumps(view.nodes(), &mut res);
    res
}

/// 未使用的局部变量和私有成员，以及从未被读到的赋值（快速修复用）。
pub fn unused_symbols(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let view = View::file(db, file);
    let mut res = Vec::new();
    dead_stores::dead_stores(&view, &mut res);
    unused_locals(&view, &mut res);
    unused_private_members(db, file, &mut res);
    res
}

/// 缺少 `return` 的方法（诊断的范围）。语法有错时不判断。
pub fn missing_returns(db: &dyn Db, file: SourceFile) -> Vec<TextRange> {
    if !syntax_diagnostics(db, file).is_empty() {
        return Vec::new();
    }
    let mut res = Vec::new();
    let view = View::file(db, file);
    flow::flow_diagnostics(Some(&view), view.nodes(), &mut res);
    res.into_iter()
        .filter(|d| d.code == DiagnosticCode::MissingReturn)
        .map(|d| d.range)
        .collect()
}

/// 声明了但从未读写的局部变量。
fn unused_locals(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for body in &view.bodies {
        let result = body.result(view);
        let mut used = vec![false; result.locals().len()];
        for (_, resolution) in result.resolutions() {
            if let hir::Resolution::Local(id) = resolution {
                if let Some(slot) = used.get_mut(*id as usize) {
                    *slot = true;
                }
            }
        }
        for (id, (local, used)) in result.locals().iter().zip(used).enumerate() {
            // 形参、catch 参数、lambda 参数、模式变量没用到很常见，不提示；
            // `for (E e : xs) n++;` 这种只为计数的遍历也一样
            let reportable = local.kind == hir::LocalKind::Local;
            // `ignored` / `unused` 是"有意不用"的约定名字
            let intentionally_unused = local.name.starts_with('_')
                || matches!(&*local.name, "ignored" | "ignore" | "unused");
            if used || !reportable || intentionally_unused {
                continue;
            }
            out.push(Diagnostic {
                range: result.local_decl_range(id as u32),
                message: base_db::tr!(
                    "局部变量 `{}` 从未被使用",
                    "Local variable `{}` is never used",
                    local.name
                ),
                severity: Severity::Hint,
                code: DiagnosticCode::UnusedLocal,
                unused: true,
            });
        }
    }
}

/// 私有方法里从没用到的形参。私有方法不参与覆写，形参可以放心删掉；带注解的方法可能是
/// 框架的入口、被方法引用的方法签名受函数式接口约束、序列化方法的签名是固定的，都不提示。
fn unused_parameters(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    const SERIALIZATION: &[&str] = &[
        "readObject",
        "writeObject",
        "readObjectNoData",
        "readResolve",
        "writeReplace",
    ];
    let db = view.db;
    for file_body in &view.bodies {
        let body = file_body.id;
        let hir::BodyId::Method(method) = body else {
            continue;
        };
        let Some(method_data) = hir::method_data(db, method) else {
            continue;
        };
        if method_data.is_constructor
            || method_data.flags.visibility() != hir::Visibility::Private
            || !method_data.has_body
            || method_data.params.is_empty()
            || SERIALIZATION.contains(&&*method_data.name)
            || view.may_reference_method(&method_data.name)
        {
            continue;
        }
        let Some(decl) = ast::MethodDecl::cast(file_body.node.clone()) else {
            continue;
        };
        if decl
            .modifier_list()
            .is_some_and(|m| m.annotations().next().is_some())
        {
            continue;
        }
        let Some(params) = decl.param_list() else {
            continue;
        };
        let params_range = params.syntax().text_range();
        let result = file_body.result(view);
        let mut used = vec![false; result.locals().len()];
        for (_, resolution) in result.resolutions() {
            if let hir::Resolution::Local(id) = resolution {
                if let Some(slot) = used.get_mut(*id as usize) {
                    *slot = true;
                }
            }
        }
        for (id, (local, used)) in result.locals().iter().zip(used).enumerate() {
            let decl_range = result.local_decl_range(id as u32);
            let intentionally_unused = local.name.starts_with('_')
                || matches!(&*local.name, "ignored" | "ignore" | "unused");
            if used
                || local.kind != hir::LocalKind::Param
                || !params_range.contains_range(decl_range)
                || intentionally_unused
            {
                continue;
            }
            out.push(Diagnostic {
                range: decl_range,
                message: base_db::tr!(
                    "形参 `{}` 从未被使用",
                    "Parameter `{}` is never used",
                    local.name
                ),
                severity: Severity::Hint,
                code: DiagnosticCode::UnusedParameter,
                unused: true,
            });
        }
    }
}

/// 没有任何引用的私有字段和私有方法。带注解的成员可能被框架反射使用，不提示。
fn unused_private_members(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    use hir::{Definition, FieldId, MethodId, Visibility};

    let tree = hir::item_tree(db, file);
    let root = base_db::parse(db, file).syntax_node();
    let has_annotation = |range: TextRange| {
        let node = match root.covering_element(range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(node) => node,
                None => return true,
            },
        };
        // 字段的声明节点是 VARIABLE_DECLARATOR，注解挂在外层的 FIELD_DECL 上
        // 范围可能正好落在名字 token 上：NAME → VARIABLE_DECLARATOR → FIELD_DECL
        node.ancestors()
            .take(3)
            .filter_map(|n| n.children().find_map(ast::ModifierList::cast))
            .any(|mods| mods.annotations().next().is_some())
    };

    for class_data in tree.classes.iter() {
        // 类上有注解（Lombok、JPA、序列化框架 …）时成员可能被间接使用
        if !class_data.annotations.is_empty() {
            continue;
        }
        // 局部类（及其成员类）的成员在外层的体里就地推断，类体里的引用解析成局部符号，
        // 按成员查引用会漏掉
        let in_local_class = class_data.flags.contains(hir::Modifiers::LOCAL_CLASS)
            || class_data
                .binary_name
                .split('$')
                .skip(1)
                .any(|part| part.starts_with(|c: char| c.is_ascii_digit()));
        if in_local_class {
            continue;
        }
        let class = hir::class_in_file(db, file, &class_data.binary_name);
        let mut candidates: Vec<(Definition, &str, &str)> = Vec::new();
        for (idx, field) in class_data.fields.iter().enumerate() {
            // 记录的组件通过同名的访问器使用，字段本身看不到引用
            let record_component =
                class_data.kind == hir::ClassKind::Record && !field.flags.is_static();
            if field.flags.visibility() == Visibility::Private
                && !field.flags.contains(hir::Modifiers::SYNTHETIC)
                && field.name != "serialVersionUID"
                && !record_component
            {
                let def = Definition::Field(FieldId {
                    class,
                    idx: idx as u32,
                });
                candidates.push((def, field.name.as_str(), base_db::trs!("字段", "field")));
            }
        }
        for (idx, method) in class_data.methods.iter().enumerate() {
            let serialization_hook = matches!(
                method.name.as_str(),
                "readObject" | "writeObject" | "readResolve" | "writeReplace" | "readObjectNoData"
            );
            if method.flags.visibility() == Visibility::Private
                && !method.is_constructor
                && !method.flags.contains(hir::Modifiers::SYNTHETIC)
                && !serialization_hook
            {
                let def = Definition::Method(MethodId {
                    class,
                    idx: idx as u32,
                });
                candidates.push((def, method.name.as_str(), base_db::trs!("方法", "method")));
            }
        }
        for (def, name, what) in candidates {
            let Some(source) = def.source(db) else {
                continue;
            };
            if has_annotation(source.full_range) {
                continue;
            }
            // 私有成员只可能在本文件里被引用
            if !ide_db::search::has_reference_in_file(db, file, &def, name) {
                out.push(Diagnostic {
                    range: source.focus_range,
                    message: base_db::tr!(
                        "私有{what} `{name}` 从未被使用",
                        "Private {what} `{name}` is never used"
                    ),
                    severity: Severity::Hint,
                    code: DiagnosticCode::UnusedPrivateMember,
                    unused: true,
                });
            }
        }
    }
}

/// 紧凑源文件：不能声明包，必须有可以启动的 `main`（`void main()` 或 `void main(String[])`）。
fn compact_source_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    let sema = Semantics::new(db);
    let Some(class) = sema.implicit_class(file) else {
        return;
    };
    let cu = base_db::parse(db, file).tree();
    if let Some(package) = cu.package() {
        out.push(Diagnostic {
            range: package.syntax().text_range(),
            message: base_db::trs!(
                "紧凑源文件不能声明包",
                "A compact source file cannot have a package declaration"
            )
            .to_owned(),
            severity: Severity::Error,
            code: DiagnosticCode::CompactSourceFile,
            unused: false,
        });
    }
    let Some(data) = hir::class_data(db, class) else {
        return;
    };
    let launchable = data.methods.iter().enumerate().any(|(idx, method)| {
        if method.is_constructor
            || method.name != "main"
            || method.flags.visibility() == hir::Visibility::Private
        {
            return false;
        }
        let sig = hir::method_sig(
            db,
            hir::MethodId {
                class,
                idx: idx as u32,
            },
        );
        sig.ret == hir::Ty::Void
            && match sig.params.as_slice() {
                [] => true,
                [hir::Ty::Array(element)] => element
                    .as_class()
                    .is_some_and(|c| c.binary_name(db) == "java/lang/String"),
                _ => false,
            }
    });
    if launchable {
        return;
    }
    // 报在第一个顶层方法 / 字段的名字上
    let anchor = cu
        .syntax()
        .children()
        .filter(|n| matches!(n.kind(), SyntaxKind::METHOD_DECL | SyntaxKind::FIELD_DECL))
        .find_map(|n| {
            n.descendants()
                .find(|d| d.kind() == SyntaxKind::NAME)
                .map(|name| name.text_range())
        });
    if let Some(range) = anchor {
        out.push(Diagnostic {
            range,
            message: base_db::trs!(
                "紧凑源文件没有可以启动的 `main` 方法（`void main()` 或 `void main(String[] args)`）",
                "The compact source file has no launchable `main` method (`void main()` or `void main(String[] args)`)"
            )
            .to_owned(),
            severity: Severity::Error,
            code: DiagnosticCode::CompactSourceFile,
            unused: false,
        });
    }
}

/// 一个文件的全部诊断，按位置排序。
/// 文件的诊断。默认配置下的结果按文件缓存在 salsa 里：同一版本的文件上的多次请求
/// （推送、拉取、整个工程的诊断、代码操作里的压制和修复）只算一次。
pub fn diagnostics(db: &dyn Db, file: SourceFile, config: &DiagnosticsConfig) -> Vec<Diagnostic> {
    if *config == DiagnosticsConfig::default() {
        return default_diagnostics(db, file, base_db::lang())
            .as_ref()
            .clone();
    }
    compute_diagnostics(db, file, config, Split::Bodies)
}

/// 在指定界面语言下运行检查，结束后恢复线程原来的语言。缓存键带语言，但查询体里
/// 读线程语言的地方（推断错误、体上的文案）必须按缓存键的语言执行。
fn with_lang<T>(lang: base_db::Lang, f: impl FnOnce() -> T) -> T {
    let previous = base_db::lang();
    base_db::set_lang(lang);
    let result = f();
    base_db::set_lang(previous);
    result
}

/// 默认配置下的诊断（缓存）。
pub fn cached_diagnostics(db: &dyn Db, file: SourceFile) -> std::sync::Arc<Vec<Diagnostic>> {
    default_diagnostics(db, file, base_db::lang())
}

/// 整个文件一起检查（不按体缓存）得到的诊断。和 [`diagnostics`] 的结果应当完全相同，
/// 用来核对按体划分的检查。
#[doc(hidden)]
pub fn whole_file_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    config: &DiagnosticsConfig,
) -> Vec<Diagnostic> {
    compute_diagnostics(db, file, config, Split::WholeFile)
}

/// 默认配置下的诊断（缓存）。语言是缓存键的一部分：不同窗口的同一文件
/// 不能互相复用已经按另一种界面语言缓存的文案。
///
/// 不设 LRU 上限：`workspace/diagnostic` 每次请求都会遍历所有文件，淘汰任意一项都会让
/// 整个工程重新计算诊断。
#[salsa::tracked(returns(clone))]
fn default_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    lang: base_db::Lang,
) -> std::sync::Arc<Vec<Diagnostic>> {
    with_lang(lang, || {
        std::sync::Arc::new(compute_diagnostics(
            db,
            file,
            &DiagnosticsConfig::default(),
            Split::Bodies,
        ))
    })
}

fn compute_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    config: &DiagnosticsConfig,
    split: Split,
) -> Vec<Diagnostic> {
    let platform = hir::Platform::of_file(db, file);
    let mut res = timing::timed("syntax_diagnostics", || syntax_diagnostics(db, file));
    let syntax_ok = res.is_empty();

    let ws = workspace(db);
    let is_workspace_file = ws
        .files(db)
        .get(file.file_id(db))
        .is_some_and(|entry| matches!(entry.kind, FileKind::Workspace { .. }));
    // 没有 JDK 时连 `String` 都解析不了，语义诊断没有意义
    let has_jdk = hir::lookup_class(db, platform, "java/lang/Object")
        .is_some_and(|class| !hir::only_in_library_file(db, file, class));

    // 各个整文件检查共用一次体节点定位和同一份语义缓存。
    let view = std::cell::LazyCell::new(|| View::file(db, file));
    let mut groups = Groups::default();
    if config.semantic && is_workspace_file {
        if has_jdk {
            match split {
                Split::Bodies => body_groups(&view, syntax_ok, &mut groups),
                Split::WholeFile => {
                    basic_groups(&view, &mut groups);
                    if syntax_ok {
                        checked_groups(&view, &mut groups);
                    }
                }
            }
        } else {
            timing::timed("language_level::feature_diagnostics", || {
                language_level::feature_diagnostics(&view, &mut groups.features)
            });
        }
        res.append(&mut groups.features);
    }
    if config.semantic && is_workspace_file && has_jdk {
        // 写了一半的语句里的推断错误没有意义
        let parse = base_db::parse(db, file);
        let errors: Vec<TextSize> = parse.errors().iter().map(|e| e.range.start()).collect();
        let root = parse.syntax_node();
        res.extend(
            groups
                .infer
                .drain(..)
                .filter(|d| !in_incomplete_statement(&root, &errors, d.range)),
        );
        res.append(&mut groups.unresolved);
        if syntax_ok {
            res.append(&mut groups.typeck);
            // 注解的 `@Target` 检查看的是声明，整文件做
            timing::timed("annotation_targets::annotation_target_diagnostics", || {
                annotation_targets::annotation_target_diagnostics(db, file, &mut res)
            });
            timing::timed("annotation_use::annotation_use_diagnostics", || {
                annotation_use::annotation_use_diagnostics(db, file, &mut res)
            });
            timing::timed("annotation_use::safe_varargs_diagnostics", || {
                annotation_use::safe_varargs_diagnostics(db, file, &mut res)
            });
            timing::timed("lombok_rules::lombok_diagnostics", || {
                lombok_rules::lombok_diagnostics(db, file, &mut res)
            });
            timing::timed("typeck::initializer_references", || {
                typeck::initializer_references(&view, &mut res)
            });
        }
        timing::timed("import_diagnostics", || {
            import_diagnostics(db, file, config, &mut res)
        });
        if syntax_ok {
            timing::timed("module_type_visibility", || {
                module_type_visibility_diagnostics(db, file, &mut res)
            });
        }
        module_info::module_info_diagnostics(db, file, &mut res);
        module_info::declared_package_diagnostics(db, file, &mut res);
        compact_source_diagnostics(db, file, &mut res);
        duplicate_class::duplicate_class_diagnostics(db, file, &mut res);
        // 残缺的语法树上做流分析只会得到误报
        if config.inspections && syntax_ok {
            res.append(&mut groups.inspections);
            file_inspections(&view, &mut res);
        }
        if config.unused_symbols {
            res.append(&mut groups.unused);
            timing::timed("unused_private_members", || {
                unused_private_members(db, file, &mut res)
            });
        }
    }
    if config.semantic && is_workspace_file {
        // 不需要 JDK：只比对包声明和文件在源码根下的目录
        timing::timed("package_mismatch", || {
            package_mismatch::package_mismatch_diagnostics(db, file, &mut res)
        });
    }
    timing::timed("suppress::remove_suppressed", || {
        suppress::remove_suppressed_in_file(db, file, &mut res)
    });
    // 各组的诊断拼在一起，顺序和检查的先后无关：同一个范围上的按内容排
    res.sort_by(|a, b| {
        (a.range.start(), a.range.end(), a.code.as_str(), &a.message)
            .cmp(&(b.range.start(), b.range.end(), b.code.as_str(), &b.message))
            .then_with(|| (a.severity as u8, a.unused).cmp(&(b.severity as u8, b.unused)))
    });
    res.dedup();
    debug_assert!(res
        .iter()
        .all(|d| d.severity == Severity::Error || RULES.contains(&d.code.as_str())));
    res
}

/// 诊断怎么算：各个体分别检查、按体缓存（默认），还是整个文件一起检查（用来核对前者）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Split {
    Bodies,
    WholeFile,
}

/// 按种类分组的诊断：文件的诊断按配置和有没有语法错误挑出需要的组。
#[derive(Default, Clone, PartialEq, Eq, Debug)]
struct Groups {
    /// 语言级别不支持的写法
    features: Vec<Diagnostic>,
    /// 推断时发现的错误（写了一半的语句里的由调用方去掉）
    infer: Vec<Diagnostic>,
    /// 解析不了的类型名
    unresolved: Vec<Diagnostic>,
    /// 类型检查（只在没有语法错误时）
    typeck: Vec<Diagnostic>,
    /// 流分析和表达式检查（只在没有语法错误时）
    inspections: Vec<Diagnostic>,
    /// 未使用的局部变量和形参
    unused: Vec<Diagnostic>,
}

impl Groups {
    fn all(&self) -> impl Iterator<Item = &Diagnostic> {
        self.features
            .iter()
            .chain(&self.infer)
            .chain(&self.unresolved)
            .chain(&self.typeck)
            .chain(&self.inspections)
            .chain(&self.unused)
    }

    /// 把 `other` 的诊断挪到 `offset` 处加进来。
    fn extend_shifted(&mut self, other: &Groups, offset: TextSize) {
        fn shift(to: &mut Vec<Diagnostic>, from: &[Diagnostic], offset: TextSize) {
            to.extend(from.iter().map(|d| Diagnostic {
                range: d.range + offset,
                ..d.clone()
            }));
        }
        shift(&mut self.features, &other.features, offset);
        shift(&mut self.infer, &other.infer, offset);
        shift(&mut self.unresolved, &other.unresolved, offset);
        shift(&mut self.typeck, &other.typeck, offset);
        shift(&mut self.inspections, &other.inspections, offset);
        shift(&mut self.unused, &other.unused, offset);
    }

    /// 范围都换算成相对于 `member` 的起点；有范围落在 `member` 之外时为 `None`。
    fn relative_to(mut self, member: TextRange) -> Option<Groups> {
        if !self.all().all(|d| member.contains_range(d.range)) {
            return None;
        }
        for diags in [
            &mut self.features,
            &mut self.infer,
            &mut self.unresolved,
            &mut self.typeck,
            &mut self.inspections,
            &mut self.unused,
        ] {
            for d in diags.iter_mut() {
                d.range -= member.start();
            }
        }
        Some(self)
    }
}

/// 语法有没有错误都要做的检查。
fn basic_groups(view: &View<'_>, groups: &mut Groups) {
    timing::timed("language_level::feature_diagnostics", || {
        language_level::feature_diagnostics(view, &mut groups.features)
    });
    timing::timed("infer_diagnostics", || {
        infer_diagnostics(view, &mut groups.infer)
    });
    timing::timed("unresolved_types", || {
        unresolved_types(view, &mut groups.unresolved, &mut groups.infer)
    });
    timing::timed("unused_locals", || unused_locals(view, &mut groups.unused));
    timing::timed("unused_parameters", || {
        unused_parameters(view, &mut groups.unused)
    });
}

/// 只在没有语法错误时做的检查：类型检查，以及能按体划分的流分析和表达式检查。
fn checked_groups(view: &View<'_>, groups: &mut Groups) {
    timing::timed("typeck::typeck_diagnostics", || {
        typeck::typeck_diagnostics(view, &mut groups.typeck)
    });
    timing::timed("var_usage::var_diagnostics", || {
        var_usage::var_diagnostics(view, &mut groups.typeck)
    });
    timing::timed("literals::literal_diagnostics", || {
        literals::literal_diagnostics(view, &mut groups.typeck)
    });
    timing::timed("declaration_syntax::declaration_diagnostics", || {
        declaration_syntax::declaration_diagnostics(view, &mut groups.typeck)
    });
    timing::timed("placement::placement_diagnostics", || {
        placement::placement_diagnostics(view, &mut groups.typeck)
    });
    timing::timed("type_declarations::type_declaration_diagnostics", || {
        type_declarations::type_declaration_diagnostics(view, &mut groups.typeck)
    });
    let out = &mut groups.inspections;
    timing::timed("flow::flow_diagnostics", || {
        flow::flow_diagnostics(Some(view), view.nodes(), out)
    });
    timing::timed("flow::expression_inspections", || {
        flow::expression_inspections(view, out)
    });
    timing::timed("exceptions::exception_diagnostics", || {
        exceptions::exception_diagnostics(view, out)
    });
    timing::timed("unchecked::unchecked_diagnostics", || {
        unchecked::unchecked_diagnostics(view, out)
    });
    timing::timed("nullness::nullness_diagnostics", || {
        nullness::nullness_diagnostics(view, out)
    });
    timing::timed("inspections::deprecated_usages", || {
        inspections::deprecated_usages(view, out)
    });
    timing::timed("inspections::simplifications", || {
        inspections::simplifications(view, out)
    });
    timing::timed("dead_stores::dead_stores", || {
        dead_stores::dead_stores(view, out)
    });
    timing::timed("format_strings::format_string_diagnostics", || {
        format_strings::format_string_diagnostics(view, out)
    });
    timing::timed("log_placeholders::log_placeholder_diagnostics", || {
        log_placeholders::log_placeholder_diagnostics(view, out)
    });
    timing::timed("suspicious_calls::suspicious_calls", || {
        suspicious_calls::suspicious_calls(view, out)
    });
    timing::timed("ignored_results::ignored_results", || {
        ignored_results::ignored_results(view, out)
    });
    timing::timed("arrays::array_diagnostics", || {
        arrays::array_diagnostics(view, out)
    });
    timing::timed("loops::loop_diagnostics", || {
        loops::loop_diagnostics(view, out)
    });
    timing::timed("recursion::infinite_recursion", || {
        recursion::infinite_recursion(view, out)
    });
    timing::timed("collections::mismatched_collections", || {
        collections::mismatched_collections(view, out)
    });
    timing::timed("probable_bugs::probable_bugs", || {
        probable_bugs::probable_bugs(view, out)
    });
    timing::timed("may_be_static::methods_may_be_static", || {
        may_be_static::methods_may_be_static(view, out)
    });
    timing::timed("lambdas::lambdas_to_method_refs", || {
        lambdas::lambdas_to_method_refs(view, out)
    });
    timing::timed("optionals::unchecked_optional_gets", || {
        optionals::unchecked_optional_gets(view, out)
    });
    timing::timed("exceptions::redundant_throws_diagnostics", || {
        exceptions::redundant_throws_diagnostics(view, out)
    });
    timing::timed("boxing::unnecessary_boxing", || {
        boxing::unnecessary_boxing(view, out)
    });
    timing::timed("diamond::redundant_diamond_args", || {
        diamond::redundant_diamond_args(view, out)
    });
    timing::timed("redundancy::redundancies", || {
        redundancy::redundancies(view, out)
    });
    timing::timed("redundant_modifiers::redundant_modifiers", || {
        redundant_modifiers::redundant_modifiers(view.nodes(), out)
    });
    timing::timed("empty_blocks::empty_blocks", || {
        empty_blocks::empty_blocks(view.nodes(), out)
    });
    timing::timed("jumps::redundant_jumps", || {
        jumps::redundant_jumps(view.nodes(), out)
    });
}

/// 要看整个文件的检查项：字段在各个体里的用法、配置文件里的属性。`view` 是整个文件。
fn file_inspections(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    timing::timed("unchecked::varargs_declaration_diagnostics", || {
        unchecked::varargs_declaration_diagnostics(view, out)
    });
    timing::timed("assignment::check_classes", || {
        assignment::check_classes(view, out)
    });
    timing::timed("field_final::field_may_be_final", || {
        field_final::field_may_be_final(view, out)
    });
    timing::timed("collections::mismatched_collection_fields", || {
        collections::mismatched_collection_fields(view, out)
    });
    timing::timed("field_local::field_can_be_local", || {
        field_local::field_can_be_local(view, out)
    });
    timing::timed("spring::unresolved_properties", || {
        spring::unresolved_properties(view.db, view.file, out)
    });
}

/// 源码不到这么多字节的体不单独缓存，和体之外的部分一起检查：这样的体（常量的初值、
/// 简单的 getter 等）很多，每个都单独缓存时记下的依赖占的内存比重新检查它们的开销划不来。
/// 本 crate 的测试里每个体都单独检查，覆盖体的语法树上的检查。
const MIN_CACHED_BODY_LEN: u32 = if cfg!(test) { 1 } else { 512 };

/// 各个体的检查结果（较大的体按体缓存）加上其余部分的检查结果。
fn body_groups(view: &View<'_>, syntax_ok: bool, groups: &mut Groups) {
    let db = view.db;
    // 没有语法错误时一个体的全部检查放在一个查询里：两部分用到的签名级查询大都相同，
    // 合在一起记的依赖少得多
    let query: BodyQuery = if syntax_ok { body_full } else { body_basic };
    let (mut kept, mut cached) = (Vec::new(), Vec::new());
    timing::timed("bodies", || {
        for entry in &view.bodies {
            let (body, node) = (entry.id, entry.node.clone());
            if u32::from(node.text_range().len()) < MIN_CACHED_BODY_LEN {
                kept.push((body, node));
                continue;
            }
            db.unwind_if_revision_cancelled();
            let checks = match hir::body_key(db, body) {
                Some(key) => query(db, body_in_lang(db, key, base_db::lang())),
                None => BodyChecks::Escaped,
            };
            match checks {
                BodyChecks::Empty => cached.push((body, node)),
                BodyChecks::Found(found) => {
                    groups.extend_shifted(&found, hir::body_member(&node).text_range().start());
                    cached.push((body, node));
                }
                // 体的语法树表示不了检查结果：和其余部分一起在文件的语法树上检查
                BodyChecks::Escaped => kept.push((body, node)),
            }
        }
    });
    let rest = View::rest(db, view.file, kept, &cached);
    timing::timed("rest::basic", || basic_groups(&rest, groups));
    if syntax_ok {
        timing::timed("rest::checked", || checked_groups(&rest, groups));
    }
}

type BodyQuery = for<'db> fn(&'db dyn Db, BodyInLang<'db>) -> BodyChecks;

/// 一个体、一种文案语言：[`body_basic`] 和 [`body_full`] 的键，跟着体的声明走（见 [`hir::ClassKey`]）。
#[salsa::tracked]
struct BodyInLang<'db> {
    #[returns(copy)]
    body: BodyId,
    #[returns(copy)]
    lang: base_db::Lang,
}

#[salsa::tracked(returns(clone))]
fn body_in_langs<'db>(db: &'db dyn Db, key: hir::BodyKey<'db>) -> [BodyInLang<'db>; 2] {
    [base_db::Lang::Zh, base_db::Lang::En].map(|lang| BodyInLang::new(db, key.id(db), lang))
}

/// 繁体中文的键单独建：只在用到时才有，不给其他语言的每个体多占一份内存。
#[salsa::tracked(returns(clone))]
fn body_in_zh_hant<'db>(db: &'db dyn Db, key: hir::BodyKey<'db>) -> BodyInLang<'db> {
    BodyInLang::new(db, key.id(db), base_db::Lang::ZhHant)
}

fn body_in_lang<'db>(
    db: &'db dyn Db,
    key: hir::BodyKey<'db>,
    lang: base_db::Lang,
) -> BodyInLang<'db> {
    match lang {
        base_db::Lang::Zh => body_in_langs(db, key)[0],
        base_db::Lang::En => body_in_langs(db, key)[1],
        base_db::Lang::ZhHant => body_in_zh_hant(db, key),
    }
}

/// 一个体单独检查的结果。大多数体没有诊断，不占额外的内存。
#[derive(Clone, PartialEq, Eq, Debug)]
enum BodyChecks {
    Empty,
    /// 范围相对于体所在成员的起点
    Found(Arc<Groups>),
    /// 检查结果落在成员之外，体的语法树表示不了
    Escaped,
}

fn full_groups(view: &View<'_>, groups: &mut Groups) {
    basic_groups(view, groups);
    checked_groups(view, groups);
}

/// 文件有语法错误时一个体上的检查（只有语法有没有错误都要做的那些），范围相对于体所在成员
/// 的起点（见 [`hir::BodyTree`]）。
///
/// 只依赖体所在的成员、外层的声明头和签名级的查询：别的体里的编辑、让这个体挪动位置的编辑
/// 都不会让它重新执行。按 LRU 淘汰，避免全工程所有体的检查结果常驻内存。
#[salsa::tracked(returns(clone), lru = 2048)]
fn body_basic<'db>(db: &'db dyn Db, key: BodyInLang<'db>) -> BodyChecks {
    with_lang(key.lang(db), || {
        in_body_tree(db, key.body(db), basic_groups)
    })
}

/// 同 [`body_basic`]，文件没有语法错误时一个体上的全部检查。同样按 LRU 淘汰。
#[salsa::tracked(returns(clone), lru = 2048)]
fn body_full<'db>(db: &'db dyn Db, key: BodyInLang<'db>) -> BodyChecks {
    with_lang(key.lang(db), || in_body_tree(db, key.body(db), full_groups))
}

fn in_body_tree(db: &dyn Db, body: BodyId, check: fn(&View<'_>, &mut Groups)) -> BodyChecks {
    let Some(tree) = hir::body_tree(db, body) else {
        return BodyChecks::Escaped;
    };
    let member = tree.member_range();
    let Some(view) = View::body(db, tree) else {
        return BodyChecks::Escaped;
    };
    let mut groups = Groups::default();
    check(&view, &mut groups);
    match groups.relative_to(member) {
        Some(groups) if groups.all().next().is_none() => BodyChecks::Empty,
        Some(groups) => BodyChecks::Found(Arc::new(groups)),
        None => BodyChecks::Escaped,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use test_fixture::fixture;

    use super::*;

    #[test]
    fn suppression_markers_only_affect_their_own_declarations() {
        for prefix in [
            "",
            "// SuppressWarnings noinspection\n",
            "@SuppressWarnings(\"unused\") ",
            "//noinspection unused\n",
        ] {
            let text =
                format!("class A {{ void f() {{\n{prefix}int first = 1;\nint second = 2;\n}} }}");
            let unused: Vec<_> = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::UnusedLocal)
                .map(|(_, name)| name)
                .collect();
            if prefix.starts_with('@') || prefix.starts_with("//noinspection") {
                assert_eq!(unused, ["second"]);
            } else {
                assert_eq!(unused, ["first", "second"]);
            }
        }
    }

    fn check(text: &str) -> Vec<(DiagnosticCode, String)> {
        check_fixture(fixture(text))
    }

    /// 去掉和语义检查无关的 unused-local 提示。
    fn without_unused(diags: Vec<(DiagnosticCode, String)>) -> Vec<(DiagnosticCode, String)> {
        diags
            .into_iter()
            .filter(|(code, _)| *code != DiagnosticCode::UnusedLocal)
            .collect()
    }

    fn check_fixture(fx: test_fixture::Fixture) -> Vec<(DiagnosticCode, String)> {
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        // 测试里每个体都单独检查（见 MIN_CACHED_BODY_LEN）：结果要和整个文件一起检查的相同
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags
            .into_iter()
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned())
            })
            .collect()
    }

    /// 和 `check` 相同，但返回面向用户的文案，用来断言双语消息。
    fn check_messages(text: &str) -> Vec<(DiagnosticCode, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags.into_iter().map(|d| (d.code, d.message)).collect()
    }

    /// 界面语言切换后，按体缓存的诊断不能复用另一种语言的文案（两种语言各算一次）。
    #[test]
    fn body_diagnostics_cache_is_keyed_by_language() {
        let text = r#"
class Main {
    void m() {
        final int[] a = new int[1];
        a.length = 1;
    }
}
"#;
        let previous = base_db::lang();
        base_db::set_lang(base_db::Lang::Zh);
        let zh: Vec<String> = check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, message)| message)
            .collect();
        base_db::set_lang(base_db::Lang::En);
        let en: Vec<String> = check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, message)| message)
            .collect();
        base_db::set_lang(previous);
        assert_eq!(zh, ["不能给 final 变量 `length` 赋值"]);
        assert_eq!(en, ["Cannot assign a value to final variable `length`"]);
    }

    /// 推断错误的 reason 会和体一起进 salsa 缓存；换界面语言后不能复用另一种语言的
    /// reason。先在中文下算、再在英文下算，英文诊断里不能出现中文。
    #[test]
    fn inference_reason_is_cached_in_both_languages() {
        let text = r#"
class Main {
    void m() {
        var x = null;
    }
}
"#;
        let previous = base_db::lang();
        base_db::set_lang(base_db::Lang::Zh);
        let zh: Vec<String> = check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, message)| message)
            .collect();
        base_db::set_lang(base_db::Lang::En);
        let en: Vec<String> = check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, message)| message)
            .collect();
        base_db::set_lang(previous);
        assert_eq!(zh, ["无法推断局部变量 `x` 的类型：初始值是 null"]);
        assert_eq!(
            en,
            ["Cannot infer type for local variable `x`: variable initializer is 'null'"]
        );
    }

    /// 和 `check` 一样，但返回诊断的文案，用来钉住双语提示。
    fn label_messages(text: &str) -> Vec<(DiagnosticCode, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        diagnostics(&fx.db, file, &DiagnosticsConfig::default())
            .into_iter()
            .map(|d| (d.code, d.message))
            .collect()
    }

    #[test]
    fn char_width_after_escapes() {
        for (inner, invalid) in [
            ("ab", true),
            ("水a", true),
            (r"\nX", true),
            (r"\400", true),
            (r"\08", true),
            (r"\0000", true),
            (r"a\u0062", true),
            ("😀", true),
            (r"\0", false),
            (r"\77", false),
            (r"\377", false),
            (r"\s", false),
            (r"\'", false),
            (r"\\", false),
            ("水", false),
            (r"\u0061", false),
        ] {
            let literal = format!("'{inner}'");
            let diagnostics = check(&format!("class A {{ char c = {literal}; }}"));
            let errors: Vec<_> = diagnostics
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::IllegalLiteral)
                .collect();
            let expected = if invalid {
                vec![(DiagnosticCode::IllegalLiteral, literal)]
            } else {
                vec![]
            };
            assert_eq!(errors, expected, "{inner}");
        }
    }

    /// 同 [`check`]，但返回 (代码, 诊断文案)，用来断言消息的确切文本。
    fn integer_literal_messages(text: &str) -> Vec<(DiagnosticCode, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let config = DiagnosticsConfig::default();
        let diags = diagnostics(&fx.db, file, &config);
        assert_eq!(diags, whole_file_diagnostics(&fx.db, file, &config));
        diags.into_iter().map(|d| (d.code, d.message)).collect()
    }

    /// JLS 3.10.1：十进制 int / long 字面量超出范围，或边界值 2147483648 /
    /// 9223372036854775808 不是一元负号的直接操作数；十六进制 / 八进制 / 二进制超过
    /// 32 / 64 位。javac 一律报 `integer number too large`。
    #[test]
    fn reports_out_of_range_integer_literals() {
        let diags = check(
            r#"
class Main {
    // 十进制 int
    int a = 2147483648;
    long b = 2147483648;       // 字面量本身太大，赋给 long 也不行
    int c = 2147483649;
    int d = +2147483648;       // 一元加号不算
    int e = ~2147483648;       // 按位取反不算
    int f = -(2147483648);     // 隔着括号不算
    int g = 1 + 2147483648;    // 不是一元负号的操作数
    int h = -2147483649;       // 即便是一元负号的操作数，值仍然太大
    // 十进制 long
    long i = 9223372036854775808L;
    long j = 9223372036854775809L;
    long k = -9223372036854775809L;
    // 十六进制 / 八进制 / 二进制超出 32 / 64 位
    int l = 0x1_0000_0000;
    int m = 040000000000;
    int n = 0b100000000000000000000000000000000;
    long o = 0x1_0000_0000_0000_0000L;
    long p = 99999999999999999999999999999999999999999L;
}
"#,
        );
        let out_of_range: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IntegerLiteralOutOfRange)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            out_of_range,
            [
                "2147483648",
                "2147483648",
                "2147483649",
                "2147483648",
                "2147483648",
                "2147483648",
                "2147483648",
                "2147483649",
                "9223372036854775808L",
                "9223372036854775809L",
                "9223372036854775809L",
                "0x1_0000_0000",
                "040000000000",
                "0b100000000000000000000000000000000",
                "0x1_0000_0000_0000_0000L",
                "99999999999999999999999999999999999999999L",
            ],
            "{diags:?}"
        );
    }

    /// 这些边界值 javac 都接受，不能误报：int / long 的最大值、最小值的负号写法、
    /// 十六进制 / 八进制 / 二进制占满 32 / 64 位的位模式、下划线、以及合法的长字面量。
    #[test]
    fn accepts_boundary_integer_literals() {
        let diags = check(
            r#"
class Main {
    int a = 2147483647;
    int b = -2147483648;
    int c = 0xFFFFFFFF;
    int d = 0x80000000;
    int e = 2_147_483_647;
    int f = -2_147_483_648;
    int g = 037777777777;
    int h = 020000000000;
    int i = 0b11111111111111111111111111111111;
    int j = 1 + -2147483648;
    long k = 9223372036854775807L;
    long l = -9223372036854775808L;
    long m = 0xFFFFFFFFFFFFFFFFL;
    long n = 0x8000000000000000L;
    long o = 2147483648L;
    long p = 0xFFFFFFFFL;
    long q = 01777777777777777777777L;
}
"#,
        );
        let out_of_range: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IntegerLiteralOutOfRange)
            .collect();
        assert!(out_of_range.is_empty(), "{diags:?}");
    }

    /// 诊断的文案两种语言都要有，且与 javac 的 `integer number too large` 对应。
    #[test]
    fn integer_literal_out_of_range_message() {
        let diags = integer_literal_messages(
            r#"class Main { int a = 2147483648; long b = 9223372036854775808L; }"#,
        );
        let messages: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IntegerLiteralOutOfRange)
            .map(|(_, message)| message.as_str())
            .collect();
        assert_eq!(messages.len(), 2, "{diags:?}");
        for message in messages {
            assert!(
                message == "整数太大" || message == "Integer number too large",
                "unexpected message: {message}"
            );
        }
    }

    /// 和 [`check`] 一样，但连诊断的文案一起返回（构造器修饰符的报错要和 javac 一致）。
    fn constructor_messages(text: &str) -> Vec<(DiagnosticCode, String, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags
            .into_iter()
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned(), d.message)
            })
            .collect()
    }

    /// `<null>` 没有字符串 / 数值 / 布尔操作数时，算术、比较、位运算和逻辑运算都和 javac
    /// 一样报 `bad operand types for binary operator`；字符串拼接（`null + "a"`）是唯一例外。
    #[test]
    fn null_operands_are_bad_for_binary_operators() {
        let diags = check(
            r#"
class Main {
    void f() {
        String s = null + null;
        boolean r = 1 <= null;
        int m = null * 2;
        int a = null & 1;
        int sh = null << 1;
        boolean and = null && true;
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            bad,
            [
                "null + null",
                "1 <= null",
                "null * 2",
                "null & 1",
                "null << 1",
                "null && true",
            ],
            "{diags:?}"
        );
    }

    /// `null + "a"` 是字符串拼接，`null == null` / `null != obj` 是引用比较，`instanceof`
    /// 和条件表达式里的 null 都合法，不该报操作数类型错误；`null == 1` 仍由原有的
    /// primitive-vs-null 路径报 BadOperand，不受这次改动影响。
    #[test]
    fn legal_null_uses_and_existing_primitive_null_equality() {
        let diags = check(
            r#"
class Main {
    void f(Object obj) {
        String s = null + "a";
        boolean a = null == null;
        boolean b = null != "x";
        boolean c = "x" == null;
        boolean d = null instanceof Object;
        var e = null ? null : "a";
        boolean g = obj == null;
        boolean h = null != obj;
        boolean i = null == 1;
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .map(|(_, text)| text.as_str())
            .collect();
        // 只有 `null == 1` 这条原有的 primitive-vs-null 报错，其余合法用法都不报操作数错误
        assert_eq!(bad, ["null == 1"], "{diags:?}");
    }

    /// 限定 this（`Outer.this`）的类型来自声明（JLS 15.8.4，#263）：赋给不兼容的类型要报
    /// `type-mismatch`（javac：incompatible types: O cannot be converted to String），兼容
    /// 的赋值不报。不带限定的 `this` 同样处理。
    #[test]
    fn qualified_this_type() {
        let diags = check(
            r#"
class O {
    class N {
        String bad() { String s = O.this; return s; }
        Object fine() { return O.this; }
        N self() { return N.this; }
        String plain() { String s = this; return s; }
        Object plainFine() { return this; }
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["O.this", "this"], "{diags:?}");
        let enclosing: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(enclosing, Vec::<&str>::new(), "{diags:?}");
    }

    /// `B.this` 的 B 不是当前所在类的词法外层类时报错（#295，javac：not an enclosing class：
    /// B）；B 是某一层外层类时不报。外层类的成员类、别的局部类（javac 里兄弟局部类互相之间
    /// 也不是外层）都不在链上。
    #[test]
    fn qualified_this_enclosing_class() {
        // issue 295 的复现
        let diags = check(
            r#"
class A { Object f() { return B.this; } }
class B { }
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["B"], "{diags:?}");
        let static_context = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .count();
        assert_eq!(static_context, 0, "{diags:?}");

        // 同一个文件里的各种形态：B 是外层类、匿名类和局部类里的外层类，都不报；
        // 外层类的成员类、兄弟局部类不是外层类，要报
        let diags = check(
            r#"
class B {
    class C { Object f() { return B.this; } }
    void g() {
        class L {
            Object f() { return B.this; }
            Object self() { return L.this; }
        }
        class L2 { Object f() { return L.this; } }
        Runnable r = new Runnable() { public void run() { consume(B.this); } };
        r.run();
    }
    static void consume(B b) {}
}
class Other {
    class M { }
    void f() {
        Object o = M.this; o.toString();
    }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["L", "M"], "{diags:?}");
    }

    #[test]
    fn static_local_members_cannot_capture_enclosing_variables() {
        let diags = without_unused(check(
            r#"
interface IntFn { int read(); }
class Capture {
    int outer;
    void run(int param) {
        int local = 7;
        final int constant = 3;
        class A {
            int instance() { return param + local + outer; }
            static int badParam() { return param; }
            static int badLocal() { return local; }
            static int badConstant() { return constant; }
            static int badLambda() { IntFn f = () -> local; return f.read(); }
            static int badField = param;
            static int goodParam(int arg) { return arg; }
            static int goodLocal() { int n = 3; return n+n; }
            static int goodLambda(int arg) { IntFn f = () -> arg; return f.read(); }
            static int goodNested(int arg) { class B { int read() { return arg; } } return new B().read(); }
            static int badNested() { class B { int read() { return local; } } return new B().read(); }
            static class Nested {
                int bad() { return local; }
                int good(int n) { return n; }
            }
            static int shadow(int local) { return local; }
        }
        Object anon = new Object() {
            static int bad() { return param; }
            int good() { return local; }
        };
    }
    static int goodOuterStatic(int arg) { class Local { int read() { return arg; } } return new Local().read(); }
}
"#,
        ));
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            errors,
            ["param", "local", "constant", "local", "param", "local", "local", "param"],
            "{diags:?}"
        );
        assert_eq!(diags.len(), errors.len(), "{diags:?}");
    }

    #[test]
    fn static_capture_does_not_confuse_compact_constructor_parameters() {
        let diags = without_unused(check(
            r#"
record Compact(int value) {
    Compact {
        if (value < 0) throw new RuntimeException();
        class Nested {
            static int bad() { return value; }
            int ok() { return value; }
        }
    }
}
"#,
        ));
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(errors, ["value"], "{diags:?}");
        assert_eq!(diags.len(), errors.len(), "{diags:?}");
    }

    /// 静态上下文里的 `Outer.this` 还是走原有的 `static-context` 诊断（javac：non-static
    /// variable this cannot be referenced from a static context），不再叠加"不是外层类"。
    #[test]
    fn qualified_this_static_context() {
        let diags = check(
            r#"
class O {
    static class S { Object f() { return O.this; } }
    static Object g() { return this; }
}
"#,
        );
        let codes: Vec<_> = diags
            .iter()
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            codes,
            [
                (DiagnosticCode::StaticContext, "O.this"),
                (DiagnosticCode::StaticContext, "this"),
            ],
            "{diags:?}"
        );
    }

    /// 限定 super（`I.super.f()`、`O.super.f()`）的限定符必须是直接父接口或词法外层类
    /// （JLS 15.11.2 / 15.12.1，#271）。javac：not an enclosing class: X。
    #[test]
    fn qualified_super_enclosing_type() {
        // issue 271 的复现：I 不是 C 的父接口、A 只是 B 的父接口（不是 D 的直接父接口）
        let diags = check(
            r#"
interface I { default void f() { } static void s() { } }
interface J { }
class C implements J {
    public void f() { I.super.f(); }
    public void g() { I.super.s(); }
}
interface A { default void f() { } }
interface B extends A { }
class D implements B { public void f() { A.super.f(); } }
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["I", "I", "A"], "{diags:?}");

        // 类限定符必须是词法外层类：父类不是外层类
        let diags = check(
            r#"
class A { void f() { } }
class B extends A { void g() { A.super.f(); } }
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["A"], "{diags:?}");

        // 接口限定符只看最内层类的直接父接口：外层类实现了 I，内层类不算；
        // 接口嵌套在自己里面、内层类直接实现它时是合法的
        let diags = check(
            r#"
interface I { default void f() { } }
class O implements I {
    class N {
        void a() { I.super.f(); }
    }
}
interface Outer {
    default void f() { }
    class Inner implements Outer {
        void b() { Outer.super.f(); }
    }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["I"], "{diags:?}");

        // 直接父接口但方法是 static：javac：illegal static interface method call
        let diags = check(
            r#"
interface S { static void s() { } }
class E implements S { void g() { S.super.s(); } }
"#,
        );
        let static_super: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(static_super, ["s"], "{diags:?}");
    }

    /// 合法的限定 super：直接实现的接口里的 default 方法；内层类里用外层类的 `X.super`
    /// 访问 X 的父类成员；直接实现的接口用 `A.super.f()`。都不该报错。
    #[test]
    fn qualified_super_allowed() {
        let diags = check(
            r#"
interface I { default void f() { } }
class C implements I {
    public void f() { I.super.f(); }
    class Inner {
        String s() { return C.super.toString(); }
    }
}
interface A { default void f() { } }
class E implements A { public void f() { A.super.f(); } }
interface J { default void g() { } }
interface K extends J { }
class F implements K { public void g() { K.super.g(); } }
"#,
        );
        let codes: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::NotEnclosingClass | DiagnosticCode::StaticContext
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(codes, Vec::<(DiagnosticCode, &str)>::new(), "{diags:?}");
    }

    /// #681：`C.super.m()` 在 `C` 自身内部是合法的（JLS 15.11.2），调用的是 `C` 的父类方法；
    /// javac 接受，`CPlatformWindow.super.dispose()` 这类写法在 JDK 源码里真实存在。
    /// 类限定符是当前类时不能被判成 not-enclosing-class。
    #[test]
    fn qualified_super_current_class() {
        let diags = check(
            r#"
class A { void dispose() {} }
class C extends A {
    void dispose() { C.super.dispose(); }
    String s() { return C.super.toString(); }
}
"#,
        );
        let enclosing: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(enclosing, Vec::<&str>::new(), "{diags:?}");

        // 边界：限定符是父类而非当前类、也不是词法外层类时，仍要报错（防止过度放宽）
        let diags = check(
            r#"
class P { void f() {} }
class Q extends P { void g() { P.super.f(); } }
"#,
        );
        let enclosing: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(enclosing, ["P"], "{diags:?}");
    }

    /// #648：`Outer.super.x` 指的是外层类的父类，不能绕过字段隐藏；通过 `T.super.m(...)`
    /// 的调用照常检查实参；类限定符不是外层类时不解析成员。
    #[test]
    fn qualified_super_member_lookup() {
        let diags = check(
            r#"
class QA { int x = 1; }
class QB extends QA {
  String x = "b";
  class Inner { void m() { int v = QB.super.x; } }
}
class RA { void foo(int x) {} }
class RB extends RA {
  void foo(String s) {}
  class Inner { void m() { RB.super.foo("x"); } }
}
class TA { int foo(int x) { return x; } }
class TB extends TA {
  String foo(String s) { return s; }
  class Inner { void m() { String s = TB.super.foo("x"); } }
}
interface IA { default int g(int x) { return x; } }
interface IB extends IA { default String g(String s) { return s; } }
class IC implements IB { void m() { IC.super.g(1); } }
class JC implements IB { void m() { JC.super.g("x"); } }
"#,
        );
        // 字段隐藏：`QB.super.x` 是 QA.x（int），不该报类型不匹配
        assert!(
            !diags
                .iter()
                .any(|(code, text)| *code == DiagnosticCode::TypeMismatch
                    && text.contains("QB.super")),
            "{diags:?}"
        );
        let mismatches = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .count();
        assert_eq!(mismatches, 2, "{diags:?}");
        let enclosing = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEnclosingClass)
            .count();
        assert_eq!(enclosing, 2, "{diags:?}");
    }

    /// 按路径给 fixture 里的文件指定模块和源码根（没列出的都算模块 0 的 main 源码根），
    /// 让它们分属不同的 javac 编译上下文。
    fn assign_modules(fx: &mut test_fixture::Fixture, roots: &[(&str, u32, SourceRootKind)]) {
        let mut entries = Vec::new();
        for file in &fx.files {
            let (module, root) = roots
                .iter()
                .find(|(path, _, _)| *path == file.path)
                .map(|(_, module, root)| (*module, *root))
                .unwrap_or((0, SourceRootKind::Main));
            entries.push((
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(module)),
                        root,
                    },
                },
            ));
        }
        let module = |name: &str| ModuleData {
            name: name.to_owned(),
            root: std::path::PathBuf::from(format!("/{name}")),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let count = roots
            .iter()
            .map(|(_, module, _)| *module as usize + 1)
            .max()
            .unwrap_or(0)
            .max(2);
        let project = ProjectGraph {
            modules: (0..count).map(|i| module(&format!("m{i}"))).collect(),
            ..ProjectGraph::default()
        };
        let db = &mut fx.db;
        let ws = workspace(db);
        let mut all = (**ws.files(db)).clone();
        for (file_id, entry) in entries {
            all.insert(file_id, entry);
        }
        ws.set_files(db).to(Arc::new(all));
        ws.set_project(db).to(Arc::new(project));
    }

    /// 同 [`assign_modules`]，另外让模块之间按 `(依赖方, 被依赖方)` 建立编译期依赖。
    fn assign_modules_with_deps(
        fx: &mut test_fixture::Fixture,
        roots: &[(&str, u32, SourceRootKind)],
        deps: &[(u32, u32)],
    ) {
        assign_modules(fx, roots);
        assign_module_dependencies(fx, deps);
    }

    /// 源码目录 /m0 归模块 0，模块 1 编译时也读它（Gradle 的 `compileJava { source … }`、`srcDir`）。
    /// 模块 1 和依赖它的模块 2 里不报这些类不存在；目录里没有的名字、被排除的文件、不编译它的
    /// 模块 3、不由 main / test 编译的文件照常报。已经看得到同名的类时一切照旧：模块 4 依赖模块 0，模块 5 先依赖
    /// 模块 6，模块 8 的类路径上有一个目录。模块 7 是命名模块。
    #[test]
    fn classes_borrowed_from_another_module_are_not_reported_missing() {
        use DiagnosticCode::{
            ConflictingImport, UnresolvedImport, UnresolvedMethod, UnresolvedName, UnresolvedType,
        };
        let cases: &[(&str, &str, &[DiagnosticCode])] = &[
            ("/m1/a/Single.java", "import demo.Shared; class Single { Shared s; Object o = Shared.K; Object p = new Shared().nope(); }", &[]),
            ("/m1/a/OnDemand.java", "import demo.*; class OnDemand { @Mark Shared s; Object o = Shared.K; Shared.Inner i; }", &[]),
            ("/m1/a/Static.java", "import static demo.Shared.K; import static demo.Shared.f; import static demo.Shared.Inner; class Static { Object o = K; Inner i; }", &[]),
            ("/m1/a/StaticOnDemand.java", "import static demo.Shared.*; class StaticOnDemand { Object o = K; Inner i; }", &[]),
            ("/m1/a/Nested.java", "import demo.Shared.Inner; class Nested { Inner i; }", &[]),
            ("/m1/a/Qualified.java", "class Qualified { demo.Shared s; Object o = demo.Shared.K; }", &[]),
            ("/m1/demo/Same.java", "class Same { @Mark Shared s; Object o = Shared.K; Shared.Inner i; Hidden h; Object c = Shared.class; Runnable r = Shared::f; java.util.function.Supplier<Shared> n = Shared::new; }", &[]),
            ("/m2/a/App.java", "import demo.Shared; class App { Shared s; }", &[]),
            ("/m1/a/Missing.java", "import demo.Nope; class Missing { Absent a; Object o = demo.Gone.K; Object p = Gone.K; }", &[UnresolvedImport, UnresolvedType, UnresolvedName, UnresolvedName]),
            ("/m1/a/MissingMember.java", "import demo.Shared.Nope; import static demo.Shared.nope; import static demo.Shared.instance; import static demo.Shared.secret; class MissingMember {}", &[UnresolvedImport; 4]),
            ("/m1/demo/Value.java", "class Value { Object o = Shared; Object p = demo.Shared; Shared.Nope n; }", &[UnresolvedName, UnresolvedName, UnresolvedType]),
            ("/m1/a/Members.java", "import demo.Shared; class Members { Object a = Shared.Inner.class, b = demo.Shared.Inner.class; Runnable r = Shared.Inner::new; }", &[]),
            ("/m1/a/NoMember.java", "import demo.*; class NoMember { Object a = Shared.Gone.class, b = demo.Shared.Gone.class; Runnable r = Shared.Gone::new; }", &[UnresolvedName; 3]),
            ("/m1/a/Clash.java", "import demo.Shared; import other.Shared; class Clash {}", &[ConflictingImport]),
            ("/m1/b/Local.java", "import demo.Shared; class Local {} class Shared {}", &[ConflictingImport]),
("/m1/a/Inherits.java", "import demo.Plain; import demo.Holder; class Inherits extends Holder { Plain.OnlyHere a; static class Nested { Plain.OnlyHere b; } }", &[]),
            ("/m1/a/ThisSuper.java", "import demo.*; class ThisSuper { Object a = Shared.Gone.this; String b = demo.Shared.Gone.super.toString(); }", &[UnresolvedName; 2]),
            ("/m1/a/StarClash.java", "import demo.sub.*; import other.*; class StarClash { Deep d; }", &[UnresolvedImport]),
            ("/m1/a/StarUnused.java", "import demo.sub.*; import other.*; class StarUnused {}", &[]),
            ("/m1/a/Inaccessible.java", "import demo.Hidden; class Inaccessible {}", &[UnresolvedImport]),
            ("/m1/a/Excluded.java", "import demo.skip.Excluded; class Excluded1 {}", &[UnresolvedImport]),
            ("/m1/extra/OtherSet.java", "import demo.Shared; class OtherSet {}", &[UnresolvedImport]),
            ("/m2/tests/OfTest.java", "import demo.Shared; class OfTest {}", &[]),
            ("/m1/a/BinaryName.java", "import demo.Shared$Inner; class BinaryName {}", &[UnresolvedImport]),
            ("/m1/a/Inherited.java", "import demo.Child.Inner; import static demo.Child.K; class Inherited {}", &[UnresolvedImport; 2]),
            ("/m2/a/First.java", "import static demo.Twice.FIRST; class First {}", &[]),
            ("/m1/a/Twice.java", "import demo.Twice; class Twice1 {}", &[UnresolvedImport]),
            ("/m1/tests/InTest.java", "import demo.Shared; class InTest { Shared s; }", &[]),
            ("/m3/a/Other.java", "import demo.Shared; class Other { Object o = Shared.K; }", &[UnresolvedImport, UnresolvedName]),
            ("/m2/a/Deep.java", "import demo.sub.Deep; class Deep1 {}", &[]),
            ("/m5/a/Before.java", "import demo.Shared; import demo.Shared.Inner; import demo.sub.Deep; class Before {}", &[UnresolvedImport; 2]),
            ("/m5/a/Star.java", "import demo.sub.*; class Star { Deep d; }", &[UnresolvedType]),
            ("/m7/a/Modular.java", "import demo.Shared; class Modular {}", &[UnresolvedImport]),
            ("/m8/a/ClassDir.java", "import demo.Shared; import demo.Child; class ClassDir {}", &[UnresolvedImport]),
            ("/m4/a/Sees.java", "import demo.Shared; import demo.Nope; class Sees { Object o = new Shared().nope(); }", &[UnresolvedImport, UnresolvedMethod]),
        ];
        let owned = [
            ("/m0/demo/Shared.java", "public class Shared { public static int K; public static void f() {} public int instance; private static int secret; public static class Inner {} }"),
            ("/m1/other/Shared.java", "public class Shared {}"),
            ("/m1/other/Deep.java", "public class Deep {}"),
            ("/m0/demo/Mark.java", "public @interface Mark {}"),
            ("/m0/demo/Hidden.java", "class Hidden {}"),
            ("/m0/demo/Child.java", "public class Child extends Shared {}"),
            ("/m0/demo/Twice.java", "public class Twice {}"),
            ("/m3/demo/Twice.java", "public class Twice { public static int FIRST; }"),
            ("/m0/demo/skip/Excluded.java", "public class Excluded {}"),
            ("/m0/demo/Plain.java", "public class Plain {}"),
            ("/m0/demo/Holder.java", "public class Holder { public static class Plain { public static class OnlyHere {} } }"),
            ("/m0/demo/sub/Deep.java", "public class Deep {}"),
            ("/m6/demo/Shared$Inner.java", "public class Shared$Inner {}"),
            ("/m6/demo/sub.java", "public class sub {}"),
        ];
        let sources = owned.into_iter().chain(cases.iter().map(|c| (c.0, c.1)));
        let mut text = String::new();
        let mut places = Vec::new();
        for (path, source) in sources {
            let package = path[4..path.rfind('/').unwrap()].replace('/', ".");
            text.push_str(&format!("//- {path}\npackage {package}; {source}\n"));
            let kind = match package.as_str() {
                "tests" => SourceRootKind::Test,
                _ => SourceRootKind::Main,
            };
            places.push((path, path[2..3].parse().unwrap(), kind));
        }
        text.push_str("//- /m7/module-info.java\nmodule m {}\n");
        places.push(("/m7/module-info.java", 7, SourceRootKind::Main));
        let mut fx = fixture(&text);
        assign_modules_with_deps(&mut fx, &places, &[(2, 3), (2, 1), (4, 0), (5, 6), (5, 1)]);
        let class_dir = std::env::temp_dir().join(format!("ja-class-dir-{}", std::process::id()));
        std::fs::create_dir_all(class_dir.join("demo")).unwrap();
        std::fs::write(class_dir.join("demo/Shared.class"), "").unwrap();
        let borrow = |fx: &mut test_fixture::Fixture, test: bool| {
            let ws = workspace(&fx.db);
            let mut project = (**ws.project(&fx.db)).clone();
            let dir = |path: String, excludes: &[&str]| base_db::CompiledDir {
                path: path.into(),
                links: Vec::new(),
                filters: vec![Arc::new(base_db::PathFilter {
                    includes: vec!["**/*.java".to_owned()],
                    excludes: excludes.iter().map(|s| s.to_string()).collect(),
                })],
            };
            // 模块编译自己的 main 和 test；有的模块的 main（或 test）还编译 /m0 和 /m3/demo
            for (module, data) in project.modules.iter_mut().enumerate() {
                data.source_roots = vec![base_db::SourceRoot {
                    path: format!("/m{module}").into(),
                    kind: SourceRootKind::Main,
                }];
                data.compilations = [false, true].map(|tests| {
                    let mut sources = match tests {
                        false => vec![dir(format!("/m{module}"), &["extra/**", "tests/**"])],
                        true => vec![dir(format!("/m{module}/tests"), &[])],
                    };
                    if matches!(module, 1 | 4 | 7 | 8) && tests == test {
                        sources.push(dir("/m0".to_owned(), &["demo/skip/**"]));
                        sources.push(dir("/m3".to_owned(), &["a/**"]));
                    }
                    base_db::Compilation {
                        sources,
                        class_dirs: Vec::from_iter((module == 8).then(|| class_dir.clone())),
                        ..Default::default()
                    }
                });
            }
            ws.set_project(&mut fx.db).to(Arc::new(project));
        };
        let errors = |fx: &test_fixture::Fixture, path: &str| -> Vec<DiagnosticCode> {
            let file = fx.files.iter().find(|f| f.path == path).unwrap();
            diagnostics(&fx.db, file.source, &DiagnosticsConfig::default())
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .map(|d| d.code)
                .collect()
        };
        borrow(&mut fx, false);
        for (path, _, expected) in cases {
            assert_eq!(errors(&fx, path), *expected, "{path}");
        }
        // 只有测试代码编译这个目录：主代码里照常报
        borrow(&mut fx, true);
        assert_eq!(
            errors(&fx, "/m1/a/Single.java"),
            [UnresolvedImport, UnresolvedName]
        );
        assert_eq!(errors(&fx, "/m1/tests/InTest.java"), []);
        std::fs::remove_dir_all(&class_dir).unwrap();
    }

    /// 给 [`assign_modules`] 装好的工程模块加依赖（模块 -> 依赖的模块）。名字解析看的是工程
    /// 模型的依赖；`module-info.java` 的 `requires` 只影响模块可见性检查。
    fn assign_module_dependencies(fx: &mut test_fixture::Fixture, deps: &[(u32, u32)]) {
        let db = &mut fx.db;
        let ws = workspace(db);
        let mut project = (**ws.project(db)).clone();
        for (module, dependency) in deps {
            project.modules[*module as usize]
                .dependencies
                .push(Dependency {
                    target: DependencyTarget::Module(ModuleId(*dependency)),
                    scope: Scope::Compile,
                });
        }
        ws.set_project(db).to(Arc::new(project));
    }

    /// 给 fixture 里的文件装上模块和源码根：文件按路径落在哪个根下取得对应的
    /// [`SourceRootKind`]，没落在任何根下的算 main。包声明和目录的检查靠它拿到目录。
    fn assign_source_roots(fx: &mut test_fixture::Fixture, roots: &[(&str, SourceRootKind)]) {
        let source_roots: Vec<base_db::SourceRoot> = roots
            .iter()
            .map(|(path, kind)| base_db::SourceRoot {
                path: std::path::PathBuf::from(path),
                kind: *kind,
            })
            .collect();
        let mut entries = Vec::new();
        for file in &fx.files {
            let dir = base_db::file_dir(&file.path);
            let root = source_roots
                .iter()
                .filter(|root| {
                    let path = root.path.to_string_lossy().replace('\\', "/");
                    base_db::dir_is_within(&dir, path.trim_end_matches('/'))
                })
                .max_by_key(|root| root.path.components().count())
                .map(|root| root.kind)
                .unwrap_or(SourceRootKind::Main);
            entries.push((
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(0)),
                        root,
                    },
                },
            ));
        }
        let module = ModuleData {
            name: "app".to_owned(),
            root: std::path::PathBuf::from("/app"),
            source_roots,
            compilations: Default::default(),
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            spring_active_profiles: None,
            artifact: None,
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let project = ProjectGraph {
            modules: vec![module],
            ..ProjectGraph::default()
        };
        let db = &mut fx.db;
        let ws = workspace(db);
        let mut all = (**ws.files(db)).clone();
        for (file_id, entry) in entries {
            all.insert(file_id, entry);
        }
        ws.set_files(db).to(Arc::new(all));
        ws.set_project(db).to(Arc::new(project));
    }

    /// 多文件 fixture 里检查指定路径的那个文件（返回诊断的代码和落在的范围文本）。
    fn check_path(text: &str, path: &str) -> Vec<(DiagnosticCode, String)> {
        let fx = fixture(text);
        let file = fx.file_by_path(path).source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags
            .into_iter()
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned())
            })
            .collect()
    }

    /// 多文件模块 fixture：按 `roots`（路径 -> 工程模块）和 `deps`（模块 -> 依赖的模块）装好
    /// 文件，检查 `path` 文件的诊断。
    fn check_path_in_modules(
        text: &str,
        roots: &[(&str, u32)],
        deps: &[(u32, u32)],
        path: &str,
    ) -> Vec<(DiagnosticCode, String)> {
        let mut fx = fixture(text);
        let roots: Vec<(&str, u32, SourceRootKind)> = roots
            .iter()
            .map(|(path, module)| (*path, *module, SourceRootKind::Main))
            .collect();
        assign_modules(&mut fx, &roots);
        assign_module_dependencies(&mut fx, deps);
        let file = fx.file_by_path(path).source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags
            .into_iter()
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned())
            })
            .collect()
    }

    /// 模块可见性不止在 import 上检查：字段类型、形参（含类型实参）、强制转换、extends、
    /// implements、注解和 lambda 的目标接口都要在可读且导出的包里（#537）。
    #[test]
    fn module_visibility_outside_imports() {
        let text = r#"
//- /app/src/main/java/module-info.java
module m.app {
    requires m.core;
}
//- /app/src/main/java/app/Main.java
package app;

@core.internal.Ann
public class Main {
    other.api.T t = null;
    void f(java.util.List<other.api.T> p) { p.get(0); }
    int g() { Object o = (other.api.T) null; return o == null ? 1 : 2; }
    int h(core.api.Api api) { api.setFn(x -> x + 1); return 1; }
}
//- /app/src/main/java/app/Sub.java
package app;

public class Sub extends other.api.Nx { }
//- /app/src/main/java/app/Intf.java
package app;

public class Intf implements other.api.Itf {
    public int m() { return 1; }
}
//- /app/src/main/java/app/Imported.java
package app;

import other.api.Nx;

public class Imported { }
//- /core/src/main/java/module-info.java
module m.core {
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java
package core.api;

public class Api {
    public void setFn(core.internal.Fn f) { }
}
//- /core/src/main/java/core/internal/Fn.java
package core.internal;

public interface Fn {
    int f(int x);
}
//- /core/src/main/java/core/internal/Ann.java
package core.internal;

import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target(ElementType.TYPE)
public @interface Ann { }
//- /other/src/main/java/module-info.java
module m.other {
    exports other.api;
}
//- /other/src/main/java/other/api/T.java
package other.api;

public class T { }
//- /other/src/main/java/other/api/Nx.java
package other.api;

public class Nx { }
//- /other/src/main/java/other/api/Itf.java
package other.api;

public interface Itf {
    int m();
}
"#;
        let roots = [
            ("/app/src/main/java/module-info.java", 0),
            ("/app/src/main/java/app/Main.java", 0),
            ("/app/src/main/java/app/Sub.java", 0),
            ("/app/src/main/java/app/Intf.java", 0),
            ("/app/src/main/java/app/Imported.java", 0),
            ("/core/src/main/java/module-info.java", 1),
            ("/core/src/main/java/core/api/Api.java", 1),
            ("/core/src/main/java/core/internal/Fn.java", 1),
            ("/core/src/main/java/core/internal/Ann.java", 1),
            ("/other/src/main/java/module-info.java", 2),
            ("/other/src/main/java/other/api/T.java", 2),
            ("/other/src/main/java/other/api/Nx.java", 2),
            ("/other/src/main/java/other/api/Itf.java", 2),
        ];
        let inaccessible = |path: &str| -> Vec<String> {
            check_path_in_modules(text, &roots, &[(0, 1), (0, 2)], path)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
                .map(|(_, text)| text)
                .collect()
        };
        // 七种位置：注解、字段类型、形参里的类型实参、强制转换、lambda 的目标接口、extends、implements
        assert_eq!(
            inaccessible("/app/src/main/java/app/Main.java"),
            [
                "core.internal.Ann",
                "other.api.T",
                "other.api.T",
                "other.api.T",
                "x -> x + 1",
            ]
        );
        assert_eq!(
            inaccessible("/app/src/main/java/app/Sub.java"),
            ["other.api.Nx"]
        );
        assert_eq!(
            inaccessible("/app/src/main/java/app/Intf.java"),
            ["other.api.Itf"]
        );
        // import 行由 import 检查负责，类型检查不再重复
        let imported = check_path_in_modules(
            text,
            &roots,
            &[(0, 1), (0, 2)],
            "/app/src/main/java/app/Imported.java",
        );
        let inaccessible_imports: Vec<&String> = imported
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(inaccessible_imports, ["other.api.Nx"], "{imported:?}");
    }

    #[test]
    fn module_method_reference_targets() {
        let text = r#"
//- /app/module-info.java
module m.app { requires m.core; }
//- /app/app/Main.java
package app;
import core.api.Api;
class Main {
    static int inc(int x) { return x + 1; }
    int dec(int x) { return x - 1; }
    void f(Api api) {
        api.hidden(Main::inc);
        api.hidden(this::dec);
        api.supply(StringBuilder::new);
        api.list(Main::inc);
        api.generic(String::length);
        api.unread(Main::inc);
        api.hidden(x -> x + 1);
        api.exposed(Main::inc);
        api.qualified(Main::inc);
        Runnable runnable = System.out::println;
    }
    void written(core.internal.Fn forbidden, Api api) {
        api.hidden(Main::inc);
    }
}
//- /core/module-info.java
module m.core {
    requires m.other;
    exports core.api;
    exports core.qualified to m.app;
}
//- /core/core/api/Api.java
package core.api;
public class Api {
    public void hidden(core.internal.Fn f) {}
    public void supply(core.internal.Make f) {}
    public void list(core.internal.Fn... f) {}
    public void generic(core.internal.Gen<String> f) {}
    public void unread(other.api.Fn f) {}
    public void exposed(Fn f) {}
    public void qualified(core.qualified.Fn f) {}
}
//- /core/core/api/Fn.java
package core.api; public interface Fn { int f(int x); }
//- /core/core/internal/Fn.java
package core.internal; public interface Fn { int f(int x); }
//- /core/core/internal/Make.java
package core.internal; public interface Make { StringBuilder create(); }
//- /core/core/internal/Gen.java
package core.internal; public interface Gen<T> { int f(T s); }
//- /core/core/qualified/Fn.java
package core.qualified; public interface Fn { int f(int x); }
//- /other/module-info.java
module m.other { exports other.api; }
//- /other/other/api/Fn.java
package other.api; public interface Fn { int f(int x); }
"#;
        let roots = [
            ("/app/module-info.java", 0),
            ("/app/app/Main.java", 0),
            ("/core/module-info.java", 1),
            ("/core/core/api/Api.java", 1),
            ("/core/core/api/Fn.java", 1),
            ("/core/core/internal/Fn.java", 1),
            ("/core/core/internal/Make.java", 1),
            ("/core/core/internal/Gen.java", 1),
            ("/core/core/qualified/Fn.java", 1),
            ("/other/module-info.java", 2),
            ("/other/other/api/Fn.java", 2),
        ];
        let checked = |text| {
            check_path_in_modules(
                text,
                &roots,
                &[(0, 1), (0, 2), (1, 2)],
                "/app/app/Main.java",
            )
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
        };
        // The written target type is already diagnosed; do not duplicate it at the reference.
        assert_eq!(
            checked(text),
            [
                "Main::inc",
                "this::dec",
                "StringBuilder::new",
                "Main::inc",
                "String::length",
                "Main::inc",
                "x -> x + 1",
                "core.internal.Fn",
            ]
        );
        // Unknown requires or accessible targets should not add speculative reports.
        let unresolved = text.replace("requires m.core;", "requires m.core; requires m.missing;");
        assert!(checked(&unresolved).is_empty());
        let visible = text
            .replace("requires m.core;", "requires m.core; requires m.other;")
            .replace(
                "exports core.api;",
                "exports core.api; exports core.internal;",
            );
        assert!(checked(&visible).is_empty());
    }

    /// 可读且导出的包、java.base、本模块里的类型不报；import 行的检查保持不变。
    #[test]
    fn module_visibility_accepted_forms() {
        let text = r#"
//- /app/src/main/java/module-info.java
module m.app {
    requires m.core;
    requires m.other;
}
//- /app/src/main/java/app/Main.java
package app;

import other.api.T;
import core.api.Api;

public class Main {
    T t;
    Api api;
    Local local;
    java.util.List<String> list;
    Runnable runnable = () -> { };
    void f() { api.setFn(x -> x + 1); }
}
//- /app/src/main/java/app/Local.java
package app;

public class Local { }
//- /core/src/main/java/module-info.java
module m.core {
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java
package core.api;

public class Api {
    public void setFn(core.api.Fn f) { }
}
//- /core/src/main/java/core/api/Fn.java
package core.api;

public interface Fn {
    int f(int x);
}
//- /core/src/main/java/core/internal/Fn.java
package core.internal;

public interface Fn {
    int f(int x);
}
//- /other/src/main/java/module-info.java
module m.other {
    exports other.api;
}
//- /other/src/main/java/other/api/T.java
package other.api;

public class T { }
"#;
        let roots = [
            ("/app/src/main/java/module-info.java", 0),
            ("/app/src/main/java/app/Main.java", 0),
            ("/app/src/main/java/app/Local.java", 0),
            ("/core/src/main/java/module-info.java", 1),
            ("/core/src/main/java/core/api/Api.java", 1),
            ("/core/src/main/java/core/api/Fn.java", 1),
            ("/core/src/main/java/core/internal/Fn.java", 1),
            ("/other/src/main/java/module-info.java", 2),
            ("/other/src/main/java/other/api/T.java", 2),
        ];
        let diags = check_path_in_modules(
            text,
            &roots,
            &[(0, 1), (0, 2)],
            "/app/src/main/java/app/Main.java",
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// `--add-reads`、`--add-exports`（javac 25 逐条核对过）。
    #[test]
    fn module_compiler_args() {
        let mut fx = fixture(
            r#"
//- /app/module-info.java
module m.app { requires m.core; }
//- /app/app/Main.java
package app;
import core.internal.Fn;
class Main {
    other.api.T t;
    third.api.U u;
    core.internal.Fn fn;
}
//- /app/other/api/Own.java
package other.api;
class Own { }
//- /app/core/internal/Own.java
package core.internal;
class Own { }
//- /core/module-info.java
module m.core { requires m.third; exports core.api; }
//- /core/core/api/Api.java
package core.api;
public class Api { }
//- /core/core/internal/Fn.java
package core.internal;
public interface Fn { }
//- /other/module-info.java
module m.other { requires transitive m.third; exports other.api; }
//- /other/other/api/T.java
package other.api;
public class T { }
//- /third/module-info.java
module m.third { exports third.api; }
//- /third/third/api/U.java
package third.api;
public class U { }
"#,
        );
        let roots: Vec<(String, u32, SourceRootKind)> = fx
            .files
            .iter()
            .map(|file| {
                let modules = ["/app/", "/core/", "/other/", "/third/"];
                let module = modules.iter().position(|dir| file.path.starts_with(dir));
                (
                    file.path.clone(),
                    module.unwrap() as u32,
                    SourceRootKind::Main,
                )
            })
            .collect();
        let roots: Vec<_> = roots.iter().map(|(p, m, k)| (p.as_str(), *m, *k)).collect();
        assign_modules_with_deps(&mut fx, &roots, &[(0, 1), (0, 2), (0, 3)]);
        // [Main.java 里报在哪些行, other.api 的 Own.java, core.internal 的 Own.java]
        let mut check = |set: usize, reads: &[(&str, &str)], exports: &[(&str, &str)]| {
            let owned = |list: &[(&str, &str)]| {
                let owned = list.iter().map(|(a, b)| (a.to_string(), b.to_string()));
                owned.collect::<Vec<_>>()
            };
            let ws = workspace(&fx.db);
            let mut project = (**ws.project(&fx.db)).clone();
            project.modules[0].compilations = Default::default();
            project.modules[0].compilations[set].add_reads = owned(reads);
            project.modules[0].compilations[set].add_exports = owned(exports);
            ws.set_project(&mut fx.db).to(Arc::new(project));
            let codes = |path: &str| {
                let file = fx.files.iter().find(|f| f.path == path).unwrap();
                let text = file.source.text(&fx.db).to_string();
                let found = diagnostics(&fx.db, file.source, &DiagnosticsConfig::default());
                let mut found: Vec<String> = found
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .map(|d| {
                        let line = text[..usize::from(d.range.start())].matches('\n').count() + 1;
                        format!("{line} {}", d.code.as_str())
                    })
                    .collect();
                found.sort();
                found.join(", ")
            };
            [
                codes("/app/app/Main.java"),
                codes("/app/other/api/Own.java"),
                codes("/app/core/internal/Own.java"),
            ]
        };
        let own = "m.app";
        let internal = "m.core/core.internal";
        let split = "1 split-package";
        for (reads, exports, lines, own_other, own_internal) in [
            (None, None, "2456", "", ""),
            // m.third 经由 requires transitive 带进来；新读到的包不能和自己的包同名
            (Some((own, "m.other")), None, "26", split, ""),
            (Some((own, "m.third")), None, "246", "", ""),
            // 没人 requires 的 m.other 在类路径上，可以和自己的包同名
            (Some((own, "ALL-UNNAMED")), None, "26", "", ""),
            (Some((own, "m.missing")), None, "2456", "", ""),
            (Some(("m.core", "m.other")), None, "2456", "", ""),
            (None, Some((internal, own)), "45", "", split),
            (None, Some((internal, "ALL-UNNAMED")), "2456", "", ""),
            // 导出了，但是没有读取
            (None, Some(("m.other/other.api", own)), "2456", "", ""),
        ] {
            let main = lines
                .chars()
                .map(|line| format!("{line} inaccessible-member"));
            let main = main.collect::<Vec<_>>().join(", ");
            let (reads, exports) = (Vec::from_iter(reads), Vec::from_iter(exports));
            let found = check(0, &reads, &exports);
            assert_eq!(
                found,
                [&*main, own_other, own_internal],
                "{reads:?} {exports:?}"
            );
            // 只给测试代码的参数不影响主代码
            assert!(check(1, &reads, &exports)[0].starts_with("2 inaccessible-member, 4"));
        }
    }

    /// `import module M;` 要求当前模块读取 M（#538）。
    #[test]
    fn module_import_requires_readability() {
        let text = r#"
//- /app/src/main/java/module-info.java
module m.app {
}
//- /app/src/main/java/app/Main.java
package app;

import module m.other;
import module java.base;

public class Main { }
//- /other/src/main/java/module-info.java
module m.other {
    exports other.api;
}
//- /other/src/main/java/other/api/T.java
package other.api;

public class T { }
//- /java-base/module-info.java
module java.base {
    exports java.util;
}
"#;
        let roots = [
            ("/app/src/main/java/module-info.java", 0),
            ("/app/src/main/java/app/Main.java", 0),
            ("/other/src/main/java/module-info.java", 1),
            ("/other/src/main/java/other/api/T.java", 1),
            ("/java-base/module-info.java", 2),
        ];
        let diags =
            check_path_in_modules(text, &roots, &[(0, 1)], "/app/src/main/java/app/Main.java");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnresolvedImport, "m.other".to_owned())],
            "{diags:?}"
        );

        // requires 之后同一个 import 是合法的
        let text = text.replace(
            "module m.app {\n}",
            "module m.app {\n    requires m.other;\n}",
        );
        let diags =
            check_path_in_modules(&text, &roots, &[(0, 1)], "/app/src/main/java/app/Main.java");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn local_type_redeclarations_respect_lexical_scope() {
        let diags = check(
            r#"
class Main {
    void same() { class L {} class L {} }
    void nested() { class N {} { record N(int x) {} } }
    void lambda() { class B {} Runnable r = () -> { enum B {} }; }
    void colon(int i) { switch(i) { case 0: class C {} class C {} break; default: break; } }
    void colonNested(int i) { switch(i) { case 0: class D {} { class D {} } break; default: break; } }
    void arrow(int i) { switch(i) { case 0 -> { class E {} class E {} } default -> {} } }
    void tryBlock() { class F {} try { class F {} } finally {} }
    void sibling() { { class L {} } { class L {} } }
    void after() { { class L {} } class L {} }
    void lambdaSibling() { Runnable a = () -> { class L {} }; Runnable b = () -> { class L {} }; }
    void boundary() { class L {} class Other { class L {} void f() { class L {} } } }
    void anonymous() { class L {} Object o = new Object() { class L {} void f() { class L {} } }; }
    void separateCases(int i) { switch(i) { case 0: class L {} break; default: class L {} } }
    void caseScope(int i) { switch(i) { case 0: class L {} break; default: { class L {} } } class L {} }
    void arrowSeparate(int i) { switch(i) { case 0 -> { class L {} } default -> { class L {} } } }
    <T> void typeParameter() { class T {} }
    { class L {} }
    { class L {} }
}
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["L", "N", "B", "C", "D", "E", "F"], "{diags:?}");
    }

    /// 同一个类体里直接声明两个同名字段，javac 报 `already.defined`；嵌套类、匿名类和
    /// 枚举常量的类体各是一个作用域，和外层同名不算。
    #[test]
    fn duplicate_fields_in_one_class_body() {
        let diags = check(
            r#"
class Main {
    int x;
    long x;
    int a, b, a;
    class Inner { int x; }
    Object o = new Object() { int x; int y; int y; };
    void f() { int x = 0; class Local { int x; } }
}
enum E { A { int x; }; int x; }
interface I { int K = 1; int K = 2; }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["x", "a", "y", "K"], "{diags:?}");
    }

    /// 同一个类体里重复声明的方法、成员类型、类型参数、枚举常量和记录组件，javac 都报
    /// `already.defined` / name clash；重载（形参类型不同）不算。
    #[test]
    fn duplicate_declarations_in_one_class_body() {
        let diags = check(
            r#"
class Main {
    void f() {}
    void f() {}
    void f(int x) {}
    void f(java.util.List<String> x) {}
    void f(java.util.List<Integer> x) {}
    <T, T> void g() {}
    class B {}
    interface B {}
    enum E { A, A }
    record R(int x, int x) {}
}
class Generic<T, T> {}
"#,
        );
        // `f(List<String>)` 和 `f(List<Integer>)` 形参不同、擦除后相同，是 name clash
        let mut duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        duplicates.sort_unstable();
        assert_eq!(duplicates, ["A", "B", "T", "T", "f", "x"], "{diags:?}");
        let clashes: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NameClash)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(clashes, ["f"], "{diags:?}");
    }

    /// 同一个编译单元里两个同名的顶层类型（class / interface / enum / record 都算）：
    /// javac 报 `duplicate class`，报在后面的声明上；顶层类和成员类同名不算。
    #[test]
    fn duplicate_top_level_classes_in_one_file() {
        let diags = check(
            r#"
class Dup { }
class Dup { }
interface Dup { }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["Dup", "Dup"], "{diags:?}");

        // 带包名时报文里是点分的全名
        let diags = check(
            r#"
package p;
class Same { }
class Same { }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["Same"], "{diags:?}");
    }

    /// 顶层类和成员类同名、和局部类 / 匿名类同名、以及不同包里的同名顶层类，都是合法的，
    /// 不报 duplicate class。
    #[test]
    fn nested_local_and_other_package_names_are_clean() {
        let diags = check(
            r#"
class Outer {
    class Same { }
}
class Same { }
class WithMembers {
    void f() {
        class Local { }
        Runnable r = new Runnable() { public void run() {} };
        Object l = Local::new;
        Object o = r;
    }
}
class Local { }
"#,
        );
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::DuplicateClass),
            "{diags:?}"
        );

        let diags = check(
            r#"
//- /a/Alpha.java
package a;
class Alpha { }
class Shared { }
//- /b/Beta.java
package b;
class Beta { }
class Shared { }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, Vec::<&str>::new(), "{diags:?}");
    }

    /// #440：局部类和它的词法外层类型同名时 javac 报
    /// `class Use is already defined in package unnamed package`。
    /// 和字段、局部变量、或者同一个编译单元里别的顶层类同名都是合法的。
    #[test]
    fn local_class_conflicting_with_enclosing_type() {
        let diags = check(
            r#"
class Use {
    int L;
    void sameAsEnclosing() { class Use { } }
    void sameAsField() { class L { } }
    void differentTopLevel() { class Other { } }
}
class Other { }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["Use"], "{diags:?}");
    }

    /// 局部类的外层可以是成员类（局部类和外层链上任何一层的类型同名都不行）。
    #[test]
    fn local_class_conflicting_with_enclosing_member_type() {
        let diags = check(
            r#"
class Outer {
    class Inner {
        void f() { class Outer { } }
    }
}
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["Outer"], "{diags:?}");
    }

    #[test]
    fn member_types_cannot_redeclare_enclosing_type_names() {
        let diags = check(
            r#"
class Outer { class Outer {} }
interface Contract { interface Contract {} }
enum Choice { ; enum Choice {} }
record Value() { record Value() {} }
@interface Marker { @interface Marker {} }
class Deep { class Middle { class Deep {} } }
class NestedLocal { void f() { class Local { class NestedLocal {} } } }
class Anon { Object x = new Object() { class Anon {} }; }
enum ConstantBody { A { class ConstantBody {} } }
class Same {} class Unrelated { class Same {} }
class Parent { class Inherited {} } class Child extends Parent { class Inherited {} }
class Siblings { class A { class Shared {} } class B { class Shared {} } }
class TypeParam { class Nested<TypeParam> {} }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            duplicates,
            [
                "Outer",
                "Contract",
                "Choice",
                "Value",
                "Marker",
                "Deep",
                "NestedLocal",
                "Anon",
                "ConstantBody"
            ],
            "{diags:?}"
        );
    }

    /// #438 / #439：局部类的名字只在声明之后可见。声明之前的引用（`new L()`、`L x`、
    /// `extends B`）javac 报 cannot find symbol；声明之后、以及后面的局部类引用前面的
    /// 局部类都合法。
    #[test]
    fn local_class_is_visible_after_its_declaration() {
        let diags = check(
            r#"
class Main {
    void useBefore() { new L(); }
    void useAfter() { class L { } new L(); }
    void fieldBefore() { L x = null; class L { } }
    void extendsBefore() { class A extends B { } class B { } }
    void extendsAfter() { class B { } class A extends B { } }
    void methodOfLaterClass() { class B { } class A { void m() { B b = null; } } }
    void methodOfEarlierClass() { class A { void m() { B b = null; } } class B { } }
}
"#,
        );
        let reported: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedType
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            reported,
            [
                (DiagnosticCode::UnresolvedType, "L"),
                (DiagnosticCode::UnresolvedType, "L"),
                (DiagnosticCode::UnresolvedType, "B"),
                (DiagnosticCode::UnresolvedType, "B"),
            ],
            "{diags:?}"
        );
    }

    /// 外层已有同名类型时，声明之前的引用回退到外层类型（javac 接受）：
    /// 局部类的声明不遮蔽它之前的引用。
    #[test]
    fn local_class_does_not_shadow_before_its_declaration() {
        let diags = check(
            r#"
class B { }
class Main {
    void extendsOuter() { class A extends B { } class B { } }
    void newOuter() { new B(); class B { } }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedType
                )
            })
            .collect();
        assert!(reported.is_empty(), "{diags:?}");
    }

    /// 同一个包、同一个编译上下文里的两个文件声明了同名顶层类：javac 报 duplicate class，
    /// 报在文件号靠后的那个文件里，先声明的文件是干净的。
    #[test]
    fn duplicate_top_level_class_in_another_file_of_the_same_package() {
        let text = r#"
//- /p/C1.java
package p;
class C { }
//- /p/C2.java
package p;
class C { }
"#;
        let diags = check_path(text, "/p/C1.java");
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::DuplicateClass),
            "{diags:?}"
        );
        let diags = check_path(text, "/p/C2.java");
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["C"], "{diags:?}");
    }

    /// 报文里是点分的全名，中英文各一份。
    #[test]
    fn duplicate_class_message_names_the_class() {
        let fx = fixture(
            r#"
package p;
class Same { }
class Same { }
"#,
        );
        let file = fx.file().source;
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        let duplicate = diags
            .iter()
            .find(|d| d.code == DiagnosticCode::DuplicateClass)
            .expect("应有 duplicate class 诊断");
        assert!(
            duplicate.message.contains("重复的类：p.Same")
                || duplicate.message.contains("duplicate class: p.Same"),
            "{}",
            duplicate.message
        );
    }

    /// 不同工程模块、或同一模块的 main 和 test 源码根里的同名顶层类：javac 分开编译，
    /// 都是合法的声明，不报 duplicate class。
    #[test]
    fn same_top_level_name_in_other_modules_or_test_roots_is_clean() {
        let mut fx = fixture(
            r#"
//- /a/src/main/java/p/C.java
package p;
class C { }
//- /a/src/test/java/p/C.java
package p;
class C { }
//- /b/src/main/java/p/C.java
package p;
class C { }
"#,
        );
        assign_modules(
            &mut fx,
            &[
                ("/a/src/test/java/p/C.java", 0, SourceRootKind::Test),
                ("/b/src/main/java/p/C.java", 1, SourceRootKind::Main),
            ],
        );
        let paths = [
            "/a/src/main/java/p/C.java",
            "/a/src/test/java/p/C.java",
            "/b/src/main/java/p/C.java",
        ];
        for path in paths {
            let file = fx.file_by_path(path).source;
            let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
            assert!(
                diags
                    .iter()
                    .all(|d| d.code != DiagnosticCode::DuplicateClass),
                "{path}: {diags:?}"
            );
        }
    }

    #[test]
    fn duplicate_classes_include_generated_sources_of_the_same_compilation() {
        for (first, second, expected) in [
            (SourceRootKind::Main, SourceRootKind::Generated, 1),
            (SourceRootKind::Test, SourceRootKind::GeneratedTest, 1),
            (SourceRootKind::Main, SourceRootKind::GeneratedTest, 0),
            (SourceRootKind::Generated, SourceRootKind::Test, 0),
            (SourceRootKind::Generated, SourceRootKind::GeneratedTest, 0),
        ] {
            let mut fx = fixture(
                r#"
//- /a/first/p/C.java
package p;
class C {}
//- /a/second/p/C.java
package p;
class C {}
"#,
            );
            assign_modules(
                &mut fx,
                &[
                    ("/a/first/p/C.java", 0, first),
                    ("/a/second/p/C.java", 0, second),
                ],
            );
            let count = ["/a/first/p/C.java", "/a/second/p/C.java"]
                .into_iter()
                .map(|path| {
                    let file = fx.file_by_path(path).source;
                    diagnostics(&fx.db, file, &DiagnosticsConfig::default())
                        .iter()
                        .filter(|d| d.code == DiagnosticCode::DuplicateClass)
                        .count()
                })
                .sum::<usize>();
            assert_eq!(count, expected, "{first:?} vs {second:?}");
        }
    }

    /// 同一个上下文里的两个同名顶层类，即使全局索引的主副本在另一个模块里，也要报；
    /// 报在编译顺序靠后的那个文件上，靠前的仍然干净。
    #[test]
    fn duplicate_class_when_primary_copy_is_in_another_module() {
        let mut fx = fixture(
            r#"
//- /a/src/main/java/p/C.java
package p;
class C { }
//- /b/src/main/java/p/C.java
package p;
class C { }
//- /b/src/main/java/p/C2.java
package p;
class C { }
"#,
        );
        assign_modules(
            &mut fx,
            &[
                ("/b/src/main/java/p/C.java", 1, SourceRootKind::Main),
                ("/b/src/main/java/p/C2.java", 1, SourceRootKind::Main),
            ],
        );
        let duplicate_count = |path: &str| {
            let file = fx.file_by_path(path).source;
            diagnostics(&fx.db, file, &DiagnosticsConfig::default())
                .iter()
                .filter(|d| d.code == DiagnosticCode::DuplicateClass)
                .count()
        };
        assert_eq!(duplicate_count("/a/src/main/java/p/C.java"), 0);
        assert_eq!(duplicate_count("/b/src/main/java/p/C.java"), 0);
        assert_eq!(duplicate_count("/b/src/main/java/p/C2.java"), 1);
    }

    /// #427：枚举不能 `new`，带类体的匿名子类也不行。只报枚举不能实例化，不再报私有构造器
    /// 访问不到。
    #[test]
    fn enum_cannot_be_instantiated() {
        let diags = check(
            r#"
enum E { A; }
enum P { A(0); P(int x) { } }
class Use {
    E a = new E();
    E b = new E() {};
    P p = new P(1);
}
"#,
        );
        let instantiations: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AbstractInstantiation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            instantiations,
            ["new E()", "new E() {}", "new P(1)"],
            "{diags:?}"
        );
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::InaccessibleMember),
            "{diags:?}"
        );
    }

    /// #428：常量不带实参时必须有适用的无参构造器；可变参数构造器可以接受零个实参。
    #[test]
    fn enum_constant_must_find_a_no_arg_constructor() {
        let diags = check(
            r#"
enum A { X; A(int x) { } }
enum B { X {}; B(int x) { } }
enum C { X; <T> C(T t) { } }
enum H { X; H(int x) { } H(String s, int... rest) { } }
enum Ok1 { X; }
enum Ok2 { X; Ok2(int... x) { } }
enum Ok3 { X; Ok3(int x) { } Ok3() { } }
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["X", "X", "X", "X"], "{diags:?}");
    }

    /// #429：有常量带类体的抽象枚举，不带类体的常量不能实例化。全部常量都不带类体时仍由
    /// 枚举声明上的 missing-implementation 报。
    #[test]
    fn abstract_enum_constant_without_body() {
        let diags = check(
            r#"
enum E { A { void f() { } }, B; abstract void f(); }
enum C { A { void f() { } }, B { void f() { } }; abstract void f(); }
enum D { A { void f() { } }, B; void f() { } }
enum F { A, B; abstract void f(); }
enum G implements Runnable { A { public void run() {} }, B; }
"#,
        );
        let missing: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MissingImplementation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(missing, ["B", "F", "B"], "{diags:?}");
    }

    /// #430：枚举的构造器、实例初始化块、实例字段初值（含 `this.X`）不能读枚举的非恒定
    /// 静态字段；`static final` 常量、静态嵌套类不受影响。
    #[test]
    fn enum_static_field_reference_from_initializer() {
        let diags = check(
            r#"
enum E1 { A; { int y = X; } static int X = 1; }
enum E2 { A; E2() { int y = X; } static int X = 1; }
enum E3 { A; int f = X; static int X = 1; }
enum E4 { A; E4() { int y = this.X; } static int X = 1; }
enum E5 { A; E5() { int y = X; } static final int X = 1; }
enum E6 { A; E6() { int y = X; } static final Integer X = 1; }
enum E7 { A; static class Nested { int y = X; } static int X = 1; }
"#,
        );
        let references: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalEnumStaticReference)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(references, ["X", "X", "X", "X", "X"], "{diags:?}");
    }

    /// #431：枚举隐式声明的 `values()` / `valueOf(String)` 不能被重新声明；返回类型、
    /// `static`、可见性都不影响，形参不同才是重载。
    #[test]
    fn enum_implicit_members_cannot_be_redeclared() {
        let diags = check(
            r#"
enum A { X; public static A[] values() { return null; } }
enum B { X; public static int values() { return 0; } }
enum C { X; public int values() { return 0; } }
enum D { X; private A[] values() { return null; } }
enum E { X; public static E valueOf(String s) { return null; } }
enum F { X; public static String valueOf(String s) { return null; } }
enum G { X; public String valueOf(String s) { return null; } }
enum K { X; public static <T> T values() { return null; } }
enum Ok1 { X; public A[] values(int i) { return null; } }
enum Ok2 { X; public A valueOf(int i) { return null; } }
enum Ok3 { X; public A valueOf(Object o) { return null; } }
enum Ok4 { X; public A valueOf(String... s) { return null; } }
enum Ok5 { X; int values; int valueOf; @Override public String toString() { return ""; } }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            duplicates,
            ["values", "values", "values", "values", "valueOf", "valueOf", "valueOf", "values"],
            "{diags:?}"
        );
    }

    /// #432：枚举构造器只能是 private（或不写），注解元素只能是 public abstract，记录里的
    /// 方法不能是 native。合法写法（私有枚举构造器、注解的 public/abstract 元素）不报。
    #[test]
    fn member_modifier_rules_for_enum_annotation_and_record() {
        let diags = check(
            r#"
enum A { X; public A() { } }
enum B { X; protected B() { } }
enum C { X; final C() { } }
enum D { X; static D() { } }
enum E { X; synchronized E() { } }
enum F { X; native F(); }
enum G { X; abstract G(); }
enum H { X; strictfp H() { } }
enum Ok { X; private Ok() { } Ok(int x) { this(); } }
@interface I { static int v(); }
@interface J { private int v(); }
@interface K { default int v(); }
@interface L { strictfp int v(); }
@interface OkAnno { public int v(); abstract String s(); int d() default 0; }
record R(int x) { native int x(); }
record S(int x) { native void other(); }
record OkRecord(int x) { static int helper() { return 0; } synchronized void s() { } public int x() { return x; } }
"#,
        );
        let modifiers: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            modifiers,
            ["A", "B", "C", "D", "E", "F", "G", "H", "v", "v", "v", "v", "x", "other"],
            "{diags:?}"
        );
    }

    /// #432：一条修饰符错误里多个修饰符的顺序和 javac 相同。
    #[test]
    fn illegal_member_modifier_messages_match_javac_order() {
        let messages: Vec<_> = check_messages(
            r#"
enum M { X; public native final static strictfp M(); }
@interface N { private static int v(); }
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
        .collect();
        let msg = |modifier: &str| {
            base_db::tr!(
                "修饰符 {} 不能用在这里",
                "modifier {} not allowed here",
                modifier
            )
        };
        assert_eq!(
            messages,
            [
                (
                    DiagnosticCode::IllegalModifiers,
                    msg("public,static,final,native,strictfp")
                ),
                (DiagnosticCode::IllegalModifiers, msg("private,static")),
            ]
        );
    }

    /// #433：记录组件名不能和 Object 的无参方法相同；有参数的 `equals` 不受影响。
    #[test]
    fn record_component_names_clashing_with_object_methods() {
        let diags = check(
            r#"
record A(int hashCode) { }
record B(int toString) { }
record C(int clone) { }
record D(int finalize) { }
record E(int wait) { }
record F(int notify) { }
record G(int notifyAll) { }
record H(int getClass) { }
record Ok1(int equals) { }
record Ok2(int wait0) { }
record Ok3(int hashcode) { }
"#,
        );
        let names: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalRecordComponentName)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "hashCode",
                "toString",
                "clone",
                "finalize",
                "wait",
                "notify",
                "notifyAll",
                "getClass"
            ],
            "{diags:?}"
        );
    }

    /// #434：访问器的返回类型必须和组件类型完全相同，类型变量也不例外；不是协变兼容。
    #[test]
    fn record_accessor_return_type_must_match() {
        let diags = check(
            r#"
interface Box<T> { }
record A<T>(T x) { public String x() { return ""; } }
record B<T extends Number>(T x) { public Number x() { return null; } }
record C(Number x) { public Integer x() { return 0; } }
record D<T>(Box<T> x) { public Box<String> x() { return null; } }
record Ok1<T>(T x) { public T x() { return x; } }
record Ok2<T extends Number>(T x) { public T x() { return x; } }
record Ok3<T>(Box<T> x) { public Box<T> x() { return x; } }
record Ok4(String x) { public String x() { return x; } }
record Ok5(int[] x) { public int x()[] { return x; } }
record Ok6(int... x) { public int[] x() { return x; } }
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["x", "x", "x", "x"], "{diags:?}");
    }

    /// 和上面九组错误对应的合法写法一条都不该报：覆写 `toString` 的枚举、读 `static final`
    /// 常量的枚举构造器、读枚举静态字段的静态嵌套类、返回类型匹配的记录访问器、合法的组件名、
    /// 读组件的紧凑构造器、私有枚举构造器和合法修饰符的注解成员。
    #[test]
    fn legal_enum_and_record_declarations_are_clean() {
        let diags = check(
            r#"
enum Color {
    RED, GREEN;
    private Color() { }
    @Override public String toString() { return name(); }
    int readConstant() { return MAX; }
    static final int MAX = 10;
    static class Nested { int z = MAX; }
}
enum More { A; private More(int x) { } More() { this(0); } }
record Point(int x, String y) {
    static final int ORIGIN = 0;
    Point { if (x < 0) { x = -x; } }
    public int x() { return x; }
    public String y() { return y; }
    int sum() { return x + y.length() + ORIGIN; }
    record Nested(int z) { }
}
record Box<T extends Comparable<T>>(T value) { @Override public T value() { return value; } }
record Names(String... values) { @Override public String[] values() { return values; } }
interface HasName { CharSequence name(); }
record Person(String name) implements HasName { @Override public String name() { return name; } }
record Equals(int equals) { }
@interface Anno {
    int value() default 0;
    public String text();
    abstract Class<?> type() default Object.class;
}
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::AbstractInstantiation
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::MissingImplementation
                        | DiagnosticCode::IllegalEnumStaticReference
                        | DiagnosticCode::DuplicateVariable
                        | DiagnosticCode::IllegalModifiers
                        | DiagnosticCode::IllegalRecordComponentName
                        | DiagnosticCode::TypeMismatch
                        | DiagnosticCode::InvalidCompactConstructor
                )
            })
            .collect();
        assert!(relevant.is_empty(), "{diags:?}");
    }

    /// #435：紧凑构造器里不能有 return，lambda / 局部类里的不算。同一处不再提示多余的
    /// `return`。
    #[test]
    fn compact_constructor_must_not_return() {
        let diags = check(
            r#"
record A(int x) { A { return; } }
record B(int x) { B { if (x > 0) return; } }
record C(int x) { C { switch (x) { default -> { return; } } } }
record D(int x) { D { Runnable r = () -> { return; }; } }
record E(int x) { E { class L { void m() { return; } } } }
record F(int x) { F { { return; } } }
record Ok(int x) { Ok { if (x < 0) throw new IllegalArgumentException(); } }
"#,
        );
        let invalid: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidCompactConstructor)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["A", "B", "C", "F"], "{diags:?}");

        let diags = check(r#"record R(int x) { R { return; } }"#);
        assert_eq!(
            diags,
            [(DiagnosticCode::InvalidCompactConstructor, "R".to_owned())]
        );
    }

    /// 记录体里的字段必须是 static、不能和组件同名；同名无参方法的返回类型要和组件一致。
    #[test]
    fn record_declaration_rules() {
        let diags = check(
            r#"
record Ok(int x) {
    static int count;
    Ok { count++; }
    public int x() { return x; }
}
record Instance(int x) { int y; }
record Accessor(int x) { public String x() { return ""; } }
record Conflict(int x) { static int x = 1; }
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidRecordField
                        | DiagnosticCode::DuplicateVariable
                        | DiagnosticCode::TypeMismatch
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            relevant,
            [
                (DiagnosticCode::InvalidRecordField, "y"),
                (DiagnosticCode::TypeMismatch, "x"),
                (DiagnosticCode::DuplicateVariable, "x"),
            ],
            "{diags:?}"
        );
    }

    /// issue #599：非规范构造器必须用 `this(...)` 委托给同一个记录的另一个构造器（JLS
    /// 8.10.4.1）。显式规范构造器、紧凑构造器和 `this(...)` 委托都不报。
    #[test]
    fn non_canonical_record_constructor_must_delegate() {
        let diags = check(
            r#"
record A(int x) { A(String s) { } }
record B(int x) { B(String s) { super(); } }
record C(int x) { C(String s) { this(1); } }
record D(int x) { D(int x) { this.x = x; } }
record E(int x) { E { } }
record G(int x) { G(String s) { this(Integer.parseInt(s)); } }
"#,
        );
        let invalid: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidRecordConstructor)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["A", "B"], "{diags:?}");
    }

    /// #613：显式规范构造器的声明必须和组件一致：不能有 throws 子句、类型参数、
    /// 不同的形参名、更弱的访问权限，可变参数写法也要和组件一样；紧凑构造器不能调用
    /// `super()`，访问权限也不能比记录弱。
    #[test]
    fn invalid_canonical_record_constructors() {
        let diags = check(
            r#"
record RC1(int x) { RC1(int x) throws Exception { } }
record RC2(int x) { RC2(int y) { this.x = y; } }
record RC3(int x) { <T> RC3(int x) { this.x = x; } }
class RCHost { public record RC6(int x) { RC6(int x) { this.x = x; } } }
record RC7(int... xs) { RC7(int[] xs) { } }
record RC4(int x) { RC4 { super(); } }
public record RC8(int x) { RC8 { } }
class RCHost2 { protected record RC9(int x) { RC9 { } } }
record RC10(int x) { private RC10 { } }
interface RCHost3 { record RC11(int x) { protected RC11 { } } }
enum RCHost4 { A; public record RC12(int x) { RC12 { } } }
class RCHost5 { void m() { record RC13(int x) { private RC13 { } } } }
public record RC14(int x) { private RC14 { super(); } }
class RCHost7 { void m() { interface L { record RC16(int x) { RC16 { } } } } }
@interface RCHost8 { record RC17(int x) { RC17 { } } }
enum RCHost9 { A { void m() { record RC18(int x) { private RC18 { } } } } }
enum RCHost10 { A { public record RC19(int x) { RC19 { } } } }
class RCHost11 { Object o = new Object() { public record RC20(int x) { RC20 { } } }; }
class RCHost12$1 { record RC21(int x) {} }
class RCHost12 { Object o = new Object() { public record RC21(int x) { RC21 { } } }; }
record Ok1(int x) { Ok1(int x) { this.x = x; } }
record Ok2(int x) { Ok2 { } }
record Ok3(int... xs) { Ok3(int... xs) { this.xs = xs; } }
public record Ok4(int x) { public Ok4 { } }
class OkHost { protected record Ok5(int x) { protected Ok5 { } } }
class OkHost2 { private record Ok6(int x) { private Ok6 { } } }
interface OkHost3 { record Ok7(int x) { public Ok7 { } } }
class OkHost4 { void m() { record Ok8(int x) { Ok8 { } } } }
interface OkHost6 { record Ok10(int x) { record Ok11(int y) { Ok11 { } } } }
public record Ok12(int x) { private Misnamed { } }
"#,
        );
        let messages: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidCanonicalConstructor)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            messages,
            [
                "RC1", "RC2", "RC3", "RC6", "RC7", "RC4", "RC8", "RC9", "RC10", "RC11", "RC12",
                "RC13", "RC14", "RC16", "RC17", "RC18", "RC19", "RC20", "RC21"
            ],
            "{diags:?}"
        );
    }

    /// 局部类、匿名类和枚举常量类体里的记录：类名里带 `$` 的类会和它们的二进制名撞上，
    /// 紧凑构造器的访问权限要看记录自己的声明。javac 都接受。
    #[test]
    fn compact_constructor_access_ignores_binary_name_collisions() {
        for text in [
            "class A$1 { public record R(int x) {} }\nclass A { Object o = new Object() { record R(int x) { R { } } }; }",
            "class C { public static class E$1 { public static class R {} } enum E { A { record R(int x) { R { } } }; } }",
            "class D { public static class N$1R {} static class N { void f() { record R(int x) { R { } } } } }",
        ] {
            let diags = check(text);
            assert!(
                !diags
                    .iter()
                    .any(|(code, _)| *code == DiagnosticCode::InvalidCanonicalConstructor),
                "{text}: {diags:?}"
            );
        }
    }

    /// 分词器和 javac 对 `\u` 转义理解可能不一样的文件里，紧凑构造器的访问权限不检查：
    /// javac 把下面注释里的 `\u000a` 之后当成代码，构造器其实是 `public` 的。
    #[test]
    fn compact_constructor_access_skipped_when_escapes_may_differ() {
        let diags =
            check("public record Esc(int x) {\n    // \\u005c\\\\u000a public\n    Esc { }\n}\n");
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::InvalidCanonicalConstructor),
            "{diags:?}"
        );
    }

    /// #614：显式规范构造器必须在每条正常结束的路径上给每个组件赋值，只给形参赋值不算。
    /// 空构造器、部分赋值、条件赋值、提前 return 都要报；`throw` 结束的构造器不报。
    #[test]
    fn canonical_record_constructor_assigns_every_component() {
        let diags = check(
            r#"
record RD1(int x) { RD1(int x) { } }
record RD2(int x, int y) { RD2(int x, int y) { this.x = x; } }
record RD3(int x) { RD3(int x) { x = 5; } }
record RD4(int x) { RD4(int x) { if (x > 0) this.x = x; } }
record RD5(int x) { RD5(int x) { if (x > 0) return; this.x = x; } }
record Ok1(int x) { Ok1(int x) { this.x = x; } }
record Ok2(int x) { Ok2(int x) { if (x > 0) this.x = x; else this.x = -x; } }
record Ok3(int x) { Ok3(int x) { this.x = x; return; } }
record Ok4(int x) { Ok4(int x) { throw new IllegalArgumentException(); } }
record Ok5(int x) { Ok5(String s) { this(Integer.parseInt(s)); } }
"#,
        );
        let messages: Vec<String> = check_messages(
            r#"
record RD1(int x) { RD1(int x) { } }
record RD2(int x, int y) { RD2(int x, int y) { this.x = x; } }
record RD3(int x) { RD3(int x) { x = 5; } }
record RD4(int x) { RD4(int x) { if (x > 0) this.x = x; } }
record RD5(int x) { RD5(int x) { if (x > 0) return; this.x = x; } }
record Ok1(int x) { Ok1(int x) { this.x = x; } }
record Ok2(int x) { Ok2(int x) { if (x > 0) this.x = x; else this.x = -x; } }
record Ok3(int x) { Ok3(int x) { this.x = x; return; } }
record Ok4(int x) { Ok4(int x) { throw new IllegalArgumentException(); } }
record Ok5(int x) { Ok5(String s) { this(Integer.parseInt(s)); } }
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 5, "{diags:?} {messages:?}");
        for (message, variable) in messages.iter().zip(["x", "y", "x", "x", "x"]) {
            let zh = format!("变量 `{variable}` 可能尚未初始化");
            let en = format!("Variable `{variable}` might not have been initialized");
            assert!(message == &zh || message == &en, "{message}");
        }
    }

    /// #615：访问器必须是 public、非 static、非泛型，不能有 throws 子句。
    #[test]
    fn invalid_record_accessors() {
        let diags = check(
            r#"
record RA1(int x) { static int x() { return 0; } }
record RA2(int x) { int x() { return x; } }
record RA3(int x) { <T> T x() { return null; } }
record RA4(int x) { public int x() throws Exception { return x; } }
record RA5(int x) { protected int x() { return x; } }
record Ok1(int x) { public int x() { return x; } }
record Ok2(int x) { public final int x() { return x; } }
"#,
        );
        let messages: Vec<String> = check_messages(
            r#"
record RA1(int x) { static int x() { return 0; } }
record RA2(int x) { int x() { return x; } }
record RA3(int x) { <T> T x() { return null; } }
record RA4(int x) { public int x() throws Exception { return x; } }
record RA5(int x) { protected int x() { return x; } }
record Ok1(int x) { public int x() { return x; } }
record Ok2(int x) { public final int x() { return x; } }
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::InvalidRecordAccessor)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 5, "{diags:?} {messages:?}");
        for (message, record) in messages.iter().zip(["RA1", "RA2", "RA3", "RA4", "RA5"]) {
            let zh = format!("记录 `{record}` 的访问器方法不合法");
            let en = format!("Invalid accessor method in record `{record}`");
            assert!(message == &zh || message == &en, "{message}");
        }
    }

    /// #616：记录组件不能带修饰符，也不能用 `int x[]` 的旧数组写法；注解仍然合法。
    #[test]
    fn invalid_record_components() {
        let diags = check(
            r#"
record RS1(int x[]) { }
record RS2(final int x) { }
record Ok1(@Deprecated int x) { }
record Ok2(int[] x) { }
record Ok3(int... x) { }
"#,
        );
        let components: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidRecordComponent)
            .map(|(_, text)| text.to_string())
            .collect();
        assert_eq!(components, ["x", "final"], "{diags:?}");
    }

    /// #617：紧凑构造器里不能显式给组件字段赋值；给同名形参赋值是合法的（结束时隐式
    /// 赋给字段）。
    #[test]
    fn compact_record_constructor_cannot_assign_component_field() {
        let diags = check(
            r#"
record RF1(int x) { RF1 { this.x = 1; } }
record Ok1(int x) { Ok1 { x = 1; } }
record Ok2(int x) { Ok2 { if (x < 0) x = -x; } }
"#,
        );
        let messages: Vec<String> = check_messages(
            r#"
record RF1(int x) { RF1 { this.x = 1; } }
record Ok1(int x) { Ok1 { x = 1; } }
record Ok2(int x) { Ok2 { if (x < 0) x = -x; } }
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 1, "{diags:?} {messages:?}");
        let zh = "不能给 final 变量 `x` 赋值";
        let en = "Cannot assign a value to final variable `x`";
        assert!(messages[0] == zh || messages[0] == en, "{messages:?}");
    }

    /// #642：记录里只能有静态初始化块，实例初始化块要报错。
    #[test]
    fn instance_initializer_is_not_allowed_in_record() {
        let diags = check(
            r#"
record RI1(int x) { { } }
record Ok(int x) { static { } }
"#,
        );
        let found = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAllowedHere)
            .count();
        let messages: Vec<String> = check_messages(
            r#"
record RI1(int x) { { } }
record Ok(int x) { static { } }
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::NotAllowedHere)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(found, 1, "{diags:?}");
        let zh = "记录里不能有实例初始化块";
        let en = "instance initializers not allowed in records";
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0] == zh || messages[0] == en, "{messages:?}");
    }

    /// 嵌套的同名标签（javac：`label a already in use`）：内层标签上报错，隔着别的标签、
    /// 跨 lambda 体和 switch 表达式的规则块也算嵌套。
    const DUPLICATE_LABEL_CASES: &str = r#"
class Main {
    // issue #294 的原样复现
    void issue() {
        a: while (true) {
            a: while (true) { }
        }
    }
    void f(boolean b) {
        a: while (b) {
            a: while (b) {
                break a;
            }
            break a;
        }
    }
    void deep(boolean b) {
        a: {
            b: {
                a: while (b) {
                    break a;
                }
            }
        }
    }
    Runnable lambda(boolean b) {
        return () -> {
            a: while (b) {
                a: while (b) {
                    break a;
                }
                break a;
            }
        };
    }
    // lambda 体在所标注的语句里面，同名标签照样重复
    void lambdaAcross(boolean b) {
        a: while (b) {
            Runnable r = () -> {
                a: while (b) { break a; }
            };
            break a;
        }
    }
    // switch 表达式的规则块也在所标注的语句里面
    void switchExprAcross(int x, boolean b) {
        a: while (b) {
            int y = switch (x) {
                case 1 -> {
                    a: while (b) { break a; }
                    yield 1;
                }
                default -> 0;
            };
            break a;
        }
    }
}
"#;

    #[test]
    fn duplicate_labels_in_nested_statements() {
        let diags = check(DUPLICATE_LABEL_CASES);
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["a", "a", "a", "a", "a", "a"], "{diags:?}");
        let messages = label_messages(DUPLICATE_LABEL_CASES);
        let messages: Vec<_> = messages
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateLabel)
            .map(|(_, message)| message.as_str())
            .collect();
        assert_eq!(messages.len(), 6);
        assert!(
            messages.iter().all(|message| {
                *message == "标签 `a` 已经被使用" || *message == "Label `a` is already in use"
            }),
            "{messages:?}"
        );
    }

    /// 兄弟标签、不同方法、构造器、初始化块和类体之外的同名标签都不算重复。lambda 体和
    /// switch 表达式的规则块不是边界，但只要标签没有嵌在外层同名标签的语句里就照样接受。
    #[test]
    fn duplicate_labels_across_boundaries_and_siblings() {
        let diags = check(
            r#"
class Main {
    void siblings(boolean b) {
        a: while (b) { break a; }
        a: while (b) { break a; }
    }
    void other(boolean b) { a: while (b) { break a; } }
    static { a: while (true) { break a; } }
    Main() { a: while (true) { break a; } }
    void lambdaSibling(boolean b) {
        a: while (b) { break a; }
        Runnable r = () -> { a: while (b) { break a; } };
        r.run();
    }
    void switchExprSibling(int x, boolean b) {
        a: while (b) { break a; }
        int y = switch (x) {
            case 1 -> {
                a: while (b) { break a; }
                yield 1;
            }
            default -> 0;
        };
        System.out.println(y);
    }
    void classBoundary(boolean b) {
        a: while (b) {
            class Local {
                void g(boolean c) { a: while (c) { break a; } }
            }
            Runnable r = new Runnable() {
                public void run() { a: while (b) { break a; } }
            };
            break a;
        }
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::DuplicateLabel),
            "{diags:?}"
        );
    }

    /// 新检查不影响已有的 `break 标签` / `continue 标签` 解析：能找到标签的跳转不报，
    /// 找不到标签、或者 `continue` 指向非循环标签的照旧报 `MisplacedJump`。
    #[test]
    fn duplicate_labels_keep_misplaced_jump_behavior() {
        let diags = check(
            r#"
class Main {
    void jumps(boolean b) {
        outer:
        for (int i = 0; i < 2; i++) {
            if (b) continue outer;
            break outer;
        }
        block:
        {
            break block;
        }
    }
    void undefined(boolean b) {
        outer: while (b) {
            break missing;
        }
    }
    void badContinue(boolean b) {
        block: { continue block; }
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::DuplicateLabel),
            "{diags:?}"
        );
        let misplaced: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MisplacedJump)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            misplaced,
            ["break missing;", "continue block;"],
            "{diags:?}"
        );
    }

    /// `null` 赋给基本类型（不是数组），javac 报 `prob.found.req`：字段和局部变量的初始值、赋值、
    /// `return` 都算；数组、包装类、同一个声明里带 `[]` 的变量照常接受，条件表达式的分支不报。
    #[test]
    fn null_assigned_to_a_primitive() {
        let diags = check(
            r#"
class Main {
    int x = null;
    long a = 1, b = (null), c[] = null;
    int[] y = null;
    Integer z = null;
    boolean t = true;
    Object o = new Object() { char k = null; };
    int f(boolean c) {
        double d = null;
        x = null;
        int e = c ? null : 1;
        return null;
    }
}
class Broken { void v = null; }
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["null"; 6], "{diags:?}");
    }

    /// #647：`null` 不能转换成基本类型，方法调用和构造器调用的实参也一样；引用类型形参
    /// （包括包装类和数组）照常接受。
    #[test]
    fn null_argument_to_a_primitive_parameter() {
        let diags = check(
            r#"
class NInt { void f(int a) {} void m() { f(null); } }
class NBool { void f(boolean a) {} void m() { f(null); } }
class NLong { void f(long a) {} void m() { f(null); } }
class NChar { void f(char a) {} void m() { f(null); } }
class NCtor { NCtor(int a) {} void m() { new NCtor(null); } }
class Valid {
    void f(Object a) {}
    void g(Integer a) {}
    void h(int[] a) {}
    void m() { f(null); g(null); h(null); }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["f", "f", "f", "f", "NCtor"], "{diags:?}");
    }

    /// 一元 `~` 只接受整型操作数（JLS §15.15.5），结果是一元数值提升后的 int / long。
    /// javac 对 `~1.5`、`~true`、`~"x"` 只报 bad operand，不会再连带报类型不匹配；
    /// `String s = ~0`、`int i = ~0L` 则是赋值类型错误（括号不改变结论）。
    #[test]
    fn unary_complement_rejects_bad_operands_and_assignments() {
        let diags = check(
            r#"
class Main {
    void f() {
        String s = ~0;
        int i = ~0L;
        int j = ~1.5;
        boolean k = ~true;
        String l = ~"x";
        float m = ~1.5f;
        String n = (~0);
    }
}
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::BadOperand | DiagnosticCode::TypeMismatch
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            relevant,
            [
                (DiagnosticCode::TypeMismatch, "~0"),
                (DiagnosticCode::TypeMismatch, "~0L"),
                (DiagnosticCode::BadOperand, "~1.5"),
                (DiagnosticCode::BadOperand, "~true"),
                (DiagnosticCode::BadOperand, "~\"x\""),
                (DiagnosticCode::BadOperand, "~1.5f"),
                (DiagnosticCode::TypeMismatch, "(~0)"),
            ],
            "{diags:?}"
        );
    }

    /// `~` 的结果类型：byte / short / char / int 提升成 int，long 提升成 long，包装类先拆箱；
    /// 操作数不是整型时没有类型，避免连带误报。
    #[test]
    fn unary_complement_result_types() {
        let fx = fixture(
            r#"
class Main {
    void f(long l, byte b, short s, char c, Integer boxed, Long boxedLong, double d) {
        int a = ~0;
        long b1 = ~0L;
        int c1 = ~b;
        int d1 = ~s;
        int e1 = ~c;
        long f1 = ~l;
        int g1 = ~boxed;
        long h1 = ~boxedLong;
        int bad = ~d;
    }
}
"#,
        );
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        let types: Vec<String> = root
            .descendants()
            .filter_map(ast::Expr::cast)
            .filter(|e| matches!(e, ast::Expr::UnaryExpr(_)))
            .map(|e| {
                sema.type_of_expr(file, &e)
                    .map(|ty| ty.display(&fx.db).to_string())
                    .unwrap_or_else(|| "?".to_owned())
            })
            .collect();
        assert_eq!(
            types,
            ["int", "long", "int", "int", "int", "long", "int", "long", "?"],
            "{types:?}"
        );
    }

    /// javac 接受的 `~` 写法：int / long 字面量、强制转换后的 byte、包装类、char / short /
    /// byte / long 形参，结果装箱或常量表达式收窄到 byte，都不该有诊断。
    #[test]
    fn unary_complement_accepts_integral_operands() {
        let diags = check(
            r#"
class Main {
    void f(long l, char ch, short sh, byte by, Integer boxed, Long boxedLong) {
        int a = ~0;
        long b = ~0L;
        int c = ~(byte) 1;
        int d = ~Integer.valueOf(1);
        long e = ~1L;
        long f = ~boxedLong;
        int g = ~boxed;
        int h = ~ch;
        int i = ~sh;
        int j = ~by;
        long k = ~l;
        Object o = ~0;
        Integer box = ~0;
        Number num = ~0;
        byte small = ~0;
    }
}
"#,
        );
        let problems: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::BadOperand
                        | DiagnosticCode::TypeMismatch
                        | DiagnosticCode::UnresolvedName
                        | DiagnosticCode::UnresolvedMethod
                        | DiagnosticCode::UnresolvedType
                        | DiagnosticCode::ArgumentMismatch
                )
            })
            .collect();
        assert!(problems.is_empty(), "{diags:?}");
    }

    /// `null` 不能转换成 int：javac 对 `a[null]` 和 `new int[null]` 都报
    /// `incompatible types: <null> cannot be converted to int`。null 类型不是"简单"类型，
    /// 要在下标 / 长度检查里单独处理。
    #[test]
    fn null_array_index_and_length_are_rejected() {
        let diags = check(
            r#"
class Main {
    void f(int[] a) {
        a[null] = 1;
        Object o = new int[null];
        System.out.println(o);
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["null", "null"], "{diags:?}");
    }

    /// 下标 / 长度的类型检查不误报：int、byte、short、char、拆箱的 Integer，以及
    /// 类型变量（擦除、类型不确定）的表达式都要照常接受。
    #[test]
    fn array_index_and_length_accept_integral_and_erased() {
        let diags = check(
            r#"
class Main<T> {
    T erased;
    void f(int[] a, byte b, short s, char c, Integer boxed) {
        a[0] = 1;
        a[b] = 2;
        a[s] = 3;
        a[c] = 4;
        a[boxed] = 5;
        a[erased] = 6;
        int[] sized = new int[1];
        int[] sized2 = new int[b];
        System.out.println("" + a.length + sized.length + sized2.length);
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert!(mismatches.is_empty(), "{diags:?}");
    }

    #[test]
    fn try_with_resources_rewrite_preserves_scope_and_effective_finality() {
        let diags = check(
            r#"
class Main {
    static class R implements AutoCloseable { public void close() {} }
    void parenthesized() {
        R r = new R();
        try { (r) = new R(); } finally { r.close(); }
    }
    void nestedParens() {
        R r = new R();
        try { ((r)) = new R(); } finally { r.close(); }
    }
    void escapedWrite() {
        R r = new R();
        try { \u0072 = new R(); } finally { r.close(); }
    }
    void escapedLater() {
        R r = new R();
        try { System.out.println(r); } finally { r.close(); }
        \u0072.close();
    }
    void escapedCapturedLater() {
        R r = new R();
        try { System.out.println(r); } finally { r.close(); }
        Runnable x = () -> \u0072.close();
        x.run();
    }
    void ordinary() {
        R r = new R();
        try { System.out.println(r); } finally { r.close(); }
    }
    void otherWrite() {
        R other = new R();
        R r = new R();
        try { (\u006fther) = new R(); System.out.println(r); }
        finally { r.close(); }
        other.close();
    }
}
"#,
        );
        let found = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TryWithResources)
            .count();
        assert_eq!(found, 2, "{diags:?}");
    }

    /// JLS 14.20.3：try-with-resources 的资源必须是 `AutoCloseable`。写出来的类型、
    /// 只有 `close()` 但没实现接口的类、`var` 的初值、直接引用变量的资源表达式都要报。
    #[test]
    fn try_resource_must_be_auto_closeable() {
        let diags = check(
            r#"
class Main {
    static class OnlyClose { public void close() {} }
    void bad() {
        try (String s = "x") { }
        try (final String s = "x") { }
        try (OnlyClose r = new OnlyClose()) { }
        try (var s = "x") { }
        String s = "x";
        try (s) { }
        try (String a = "x"; String b = "y") { }
        try (int i = 1) { }
        try (var i = true) { }
        try (OnlyClose[] array = null) { }
        try (AutoCloseable array[] = null) { }
    }
    <T> void generic(T t) { try (T r = t) { } try (t) { } }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        let expected = [
            "String",
            "String",
            "OnlyClose",
            "var",
            "s",
            "String",
            "String",
            "int",
            "var",
            "OnlyClose[]",
            "AutoCloseable",
            "T",
            "t",
        ];
        assert_eq!(mismatches, expected, "{diags:?}");
    }

    #[test]
    fn body_checks_retain_sparse_and_nested_construct_diagnostics() {
        let diags = check(
            r#"
import java.util.List;
class Features {
    interface F { int run(); }
    static class R implements AutoCloseable { public void close() {} }
    Features() {}
    int ordinary(int x) { x++; int y = x; y += 2; return y; }
    int finalWrite() { final int value = 1; value++; return value; }
    F capture(int captured) { captured++; return () -> captured; }
    Object nested() {
        int local = 1; local++;
        class Local { int run() { return local; } }
        return new Local();
    }
    void resource() { R resource = new R(); resource = new R(); try (resource) {} }
    Object nestedSwitch(int x) {
        return new Object() {
            void f() { switch (x) { case 1: break; case 1: break; } }
        };
    }
    void misplaced() { this(); }
    void array() { List<String>[] array = new List<String>[1]; }
    void noCapture() { int x = 0; x++; }
    int validSwitch(int x) { return switch (x) { case 1 -> 2; default -> 3; }; }
}
"#,
        );
        let captures: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEffectivelyFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(captures, ["captured", "local", "resource"], "{diags:?}");
        for (code, text) in [
            (DiagnosticCode::AssignToFinal, "value"),
            (DiagnosticCode::DuplicateCaseLabel, "1"),
            (DiagnosticCode::MisplacedConstructorCall, "this()"),
            (DiagnosticCode::TypeMismatch, "List<String>"),
        ] {
            assert!(
                diags.iter().any(|(c, t)| *c == code && t == text),
                "{diags:?}"
            );
        }
    }

    #[test]
    fn blank_locals_must_be_effectively_final_at_capture_or_resource() {
        let diags = check(
            r#"
class Capture {
    interface F { int get(); }
    static class R implements AutoCloseable { public void close() {} }
    F twice() { int twice; twice = 1; twice = 2; return () -> twice; }
    F compound() { int compound; compound = 1; compound += 2; return () -> compound; }
    F increment() { int increment; increment = 1; increment++; return () -> increment; }
    F conditional(boolean flag) { int conditional; if (flag) conditional = 1; conditional = 2; return () -> conditional; }
    Object inner() { int inner; inner = 1; inner = 2; return new Object() { int get() { return inner; } }; }
    Object local() { int local; local = 1; local = 2; class L { int get() { return local; } } return new L(); }
    void resource() { R resource; resource = new R(); resource = new R(); try (resource) {} }
    F once() { int once; once = 1; return () -> once; }
    F exclusive(boolean flag) { int exclusive; if (flag) exclusive = 1; else exclusive = 2; return () -> exclusive; }
    F early(boolean flag) { int early; if (flag) { early = 1; return () -> early; } early = 2; return () -> early; }
    Object shadow() { int shadow; shadow = 1; return new Object() { int shadow; int get() { shadow = 2; shadow++; return shadow; } }; }
    void validResource() { R validResource; validResource = new R(); try (validResource) {} }
    int notCaptured() { int notCaptured; notCaptured = 1; notCaptured = 2; return notCaptured; }
}
"#,
        );
        let captures: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEffectivelyFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            captures,
            [
                "twice",
                "compound",
                "increment",
                "conditional",
                "inner",
                "local",
                "resource"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn blank_effective_final_loop_and_deferred_body_controls() {
        let diags = check(
            r#"
class Capture {
    interface F { int get(); }
    interface G { F get(); }
    F loop(int n) { int repeated; do { repeated = 1; } while(n-- > 0); return () -> repeated; }
    G nested() { return () -> { int nested; nested = 1; nested = 2; return () -> nested; }; }
    G nestedValid() { return () -> { int nestedValid; nestedValid = 1; return () -> nestedValid; }; }
    F deferred() { int deferred; return () -> { deferred = 1; return deferred; }; }
    F loopFresh(int n) { F f = () -> 0; while(n-- > 0) { int fresh; fresh = 1; f = () -> fresh; } return f; }
    F shortCircuit(boolean flag) { int ordinary; if (flag && (ordinary = 1) > 0) { return () -> ordinary; } else { return () -> 0; } }
    F choice(int n) { int choice; switch(n) { case 0: choice = 1; break; default: choice = 2; } return () -> choice; }
}
"#,
        );
        let captures: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEffectivelyFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            captures,
            ["repeated", "nested", "deferred", "deferred"],
            "{diags:?}"
        );
    }

    /// #624：资源表达式只能引用 final / effectively final 变量；资源变量不能被重新赋值。
    #[test]
    fn try_resource_expression_must_be_final_variable() {
        let diags = check(
            r#"
class Main {
    static class R implements AutoCloseable { public void close() { } }
    static R make() { return new R(); }
    R field = new R();
    void bad(R[] a) {
        try (make()) { }
        try (a[0]) { }
        try (this.field) { }
        try ((a)) { }
    }
    void assigned() { try (R r = new R()) { r = null; } }
    final R okField = new R();
    void ok(R r) {
        try (r) { }
    }
    void okField() { try (this.okField) { } }
}
"#,
        );
        let resources: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotEffectivelyFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(resources, ["make()", "a[0]", "field", "(a)"], "{diags:?}");
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["r"], "{diags:?}");
    }

    /// #624：资源类型是类型变量时，`close()` 的受检异常按上界传播。
    #[test]
    fn try_resource_type_variable_close_throws() {
        let diags = check(
            r#"
class Main {
    static class R implements AutoCloseable {
        public void close() throws java.io.IOException { }
    }
    static class Quiet implements AutoCloseable { public void close() { } }
    static <T extends AutoCloseable> void generic(T t) { try (T x = t) { } }
    static <T extends R> void bounded(T t) { try (T x = t) { } }
    static <T extends AutoCloseable> void expression(T t) { try (t) { } }
    static <T extends Quiet> void quiet(T t) { try (T x = t) { } }
    static <T extends AutoCloseable> void handled(T t) throws Exception {
        try (T x = t) { }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled.len(), 3, "{diags:?}");
    }

    /// 实现 `AutoCloseable` 的类型、子类、`Closeable`、`var` 和 null 都接受；
    /// 上界能保证 AutoCloseable 的类型变量也合法，未知类型和不确定的上界不下结论。
    #[test]
    fn try_resource_accepts_closeable_and_uncertain_types() {
        let diags = check(
            r#"
class Main {
    interface Closeable extends AutoCloseable {}
    static class Impl implements AutoCloseable { public void close() {} }
    static class Sub extends Impl {}
    static class Direct implements Closeable { public void close() {} }
    void ok() throws Exception {
        try (AutoCloseable a = new Impl()) { }
        try (final AutoCloseable a = new Impl()) { }
        try (Closeable c = new Direct()) { }
        try (Sub s = new Sub()) { }
        try (var a = new Impl()) { }
        try (Impl a = new Impl(); Impl b = new Impl()) { }
        AutoCloseable a = new Impl();
        try (a) { }
        try (AutoCloseable n = null) { }
        try (var n = null) { }
    }
    <T extends AutoCloseable> void generic(T t) throws Exception {
        try (t) { }
    }
    void uncertain() {
        try (Missing m = null) { }
        try (var v = missing()) { }
    }
    <T extends Missing> void uncertainBound(T t) {
        try (t) {}
    }
    <T extends Comparable<Missing>> void uncertainArgument(T t) {
        try (T r = t) {}
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert!(mismatches.is_empty(), "{diags:?}");
    }

    #[test]
    fn switch_string_constants_preserve_utf16_code_units() {
        let diags = check(
            r#"
class CA { void m(String x) { switch (x) { case ""+(char)0xd800: break; case "\\ud800": break; } } }
class CB { void m(String x) { switch (x) { case ""+(char)0xd801: break; case "\\ud801": break; } } }
class CC { void m(String x) { switch (x) { case ""+(char)0xd800: break; case ""+(char)0xd801: break; } } }
class CD { void m(String x) { switch (x) { case ""+(char)0xd800: break; case ""+(char)0xd800: break; } } }
class CE { void m(String x) { switch (x) { case ""+(char)0xd83d+(char)0xde00: break; case "😀": break; } } }
class CF { void m(String x) { switch (x) { case "X"+(char)0xd83d+(char)0xde00: break; case "X😀": break; } } }
class CG { void m(String x) { switch (x) { case ""+(char)0xd83d+(char)0xde00: break; case "\\ud83d\\ude00": break; } } }
class CH { void m(String x) { switch (x) { case ""+(char)0x61: break; case "a": break; } } }
class CI { void m(String x) { switch (x) { case "\uD800": break; case "\ud800": break; } } }
class CJ { void m(String x) { switch (x) { case "\uD83D\uDE00": break; case "😀": break; } } }
class CK { void m(String x) { switch (x) { case """
    \uD800\
    """: break; case "\ud800": break; } } }
"#,
        );
        let dup: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            dup,
            [
                "\"\"+(char)0xd800",
                r#""😀""#,
                r#""X😀""#,
                r#""a""#,
                r#""\ud800""#,
                r#""😀""#,
                r#""\ud800""#
            ],
            "{diags:?}"
        );
    }

    /// 注释里的 `\u000A`（JLS 3.3 在分词前翻译）结束注释：后面的
    /// `int x = 1;` 是真代码，javac 能编译，不该报 Cannot resolve symbol。
    #[test]
    fn unicode_newline_in_comment_reveals_the_declaration() {
        let diags = check(
            r#"
class Main {
    int use() {
        // \u000A int x = 1;
        return x;
    }
}
"#,
        );
        let unresolved: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedName
                        | DiagnosticCode::UnresolvedField
                        | DiagnosticCode::UnresolvedMethod
                )
            })
            .collect();
        assert!(unresolved.is_empty(), "{diags:?}");
    }

    /// 实参是 lambda / 方法引用时，只有与它潜在兼容的重载参与选择（JLS 15.12.2.1）：
    /// lambda 看形参个数和体的形状（`s -> { return s; }`、`() -> "x"` 只与有返回值的函数类型兼容，
    /// `s -> {}` 只与 void 的兼容），方法引用看有没有候选方法匹配函数类型的形参个数。
    /// 先声明的重载都不兼容；选错了返回类型对不上。javac 编译无错误。
    #[test]
    fn functional_arg_shape_rules_out_overloads() {
        let diags = check(
            r#"
interface Consumer<T> { void accept(T t); }
interface Function<T, R> { R apply(T t); }
interface BiFunction<T, U, R> { R apply(T t, U u); }
interface Supplier<T> { T get(); }
interface Runnable { void run(); }
interface Callable<V> { V call() throws Exception; }
public class Main {
    static class Box { Box(String s) {} }
    static int helper(String s) { return 0; }
    int inst(String s) { return 0; }
    static String m(Consumer<String> c) { return "c"; }
    static int m(Function<String, String> f) { return 1; }
    static String r(Runnable r) { return "r"; }
    static int r(Callable<String> c) { return 2; }
    static String a(BiFunction<String, String, Integer> p) { return "a"; }
    static int a(Function<String, Integer> p) { return 3; }
    static String k(Supplier<Object> p) { return "k"; }
    static int k(Function<String, Object> p) { return 4; }
    void use() {
        String a1 = m(s -> {});
        int b = m(s -> { return s; });
        int c = r(() -> "x");
        String d = r(() -> {});
        int f = r(() -> { return "y"; });
        int g = a(Main::helper);
        int h = a(this::inst);
        int i = k(Box::new);
    }
}
"#,
        );
        let wrong: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::AmbiguousCall
                )
            })
            .collect();
        assert!(wrong.is_empty(), "{diags:?}");
    }

    /// 可变参数重载：展开后互相都不更具体时是歧义的（JLS 15.12.2.5）。`f(int, int...)` /
    /// `f(int...)` 收 `f(1)`、`g(int...)` / `g(Integer...)` 收 `g(1)` 和 `g()`、
    /// `k(int, Integer...)` / `k(Integer, int...)` 收 `(1, 2)`、`i(String...)` / `i(Integer...)`
    /// 不收实参、`m(int, int...)` / `m(int...)` 收 `(1, 2)`。
    /// 有一方严格更具体时不报：`h(int...)` 压过 `h(long...)`、`j(String...)` 压过
    /// `j(Object...)`；固定参数个数的重载和只有一个候选的调用也不受影响。
    #[test]
    fn ambiguous_variable_arity_calls() {
        let diags = check(
            r#"
public class Main {
    static void f(int x, int... ys) { }
    static void f(int... ys) { }
    static void g(int... xs) { }
    static void g(Integer... xs) { }
    static void k(int a, Integer... xs) { }
    static void k(Integer a, int... xs) { }
    static void i(String... xs) { }
    static void i(Integer... xs) { }
    static void m(int a, int... xs) { }
    static void m(int... xs) { }

    static void h(int... xs) { }
    static void h(long... xs) { }
    static void j(String... xs) { }
    static void j(Object... xs) { }

    static void fixed(int x) { }
    static void fixed(long x) { }
    static void one(int... xs) { }

    void t() {
        f(1);
        g(1);
        g();
        k(1, 2);
        i();
        m(1, 2);
        h(1);
        j("s");
        fixed(1);
        one(1);
    }
}
"#,
        );
        let ambiguous: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AmbiguousCall)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(ambiguous, ["f", "g", "g", "k", "i", "m"]);
        assert_eq!(diags.len(), 6, "{diags:?}");
    }

    /// 增强 `for` 的变量名后带数组括号（JLS 14.14.2 VariableDeclaratorId）：javac 编译的
    /// 各种拼写都不该有诊断，变量类型按 JLS 10.2 算上括号（`for (String s[] : a)` 里
    /// `s` 是 `String[]`）；`var` 带括号 javac 拒绝，诊断要保留。
    #[test]
    fn enhanced_for_dims_after_the_name() {
        // 合法拼写：头和体内都不报
        let diags = check(
            r#"
public class Main {
    void f(String[][] a, int[][][] c, java.util.List<String> list) {
        for (String s[] : a) {
            System.out.println(s.length);
        }
        for (final String s[] : a) { }
        for (int s[][] : c) { }
        for (int[] s[] : c) { }
        for (String item : list) {
            System.out.println(item.isEmpty());
        }
    }
}
"#,
        );
        let problems: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::UnresolvedName
                )
            })
            .collect();
        assert!(problems.is_empty(), "{diags:?}");

        // `var` 带括号仍然拒绝（javac: "'var' is not allowed as an element type of an array"）
        let diags = check(
            r#"
public class Main {
    void f(String[][] a) {
        for (var s[] : a) {
            System.out.println(s.length);
        }
    }
}
"#,
        );
        assert!(
            diags
                .iter()
                .any(|(code, text)| *code == DiagnosticCode::TypeMismatch && text == "s"),
            "{diags:?}"
        );
    }

    /// switch 表达式有 `null` 结果时不是数值 switch，`long` 结果装箱成 `Long`
    /// （JLS 15.28.1），可以和 `null` 比较，也只有 `take(Object)` 适用。`Integer`、`long`
    /// 和 `null` 的结果是 `Integer` 和 `Long` 的最小上界，不是 `Long`。javac 编译无错误。
    #[test]
    fn switch_expression_with_a_null_result_is_boxed() {
        let diags = check(
            r#"
public class Main {
    static String take(long x) { return ""; }
    static int take(Object x) { return 0; }
    boolean arrow(int k, long l) {
        var v = switch (k) { case 0 -> l; default -> null; };
        return v == null;
    }
    boolean colon(int k, long l) {
        var v = switch (k) {
            case 0: yield l;
            default: yield null;
        };
        return v == null;
    }
    int overload(int k, long l) {
        return take(switch (k) { case 0 -> l; default -> null; });
    }
    boolean bool(int k, boolean b) {
        var v = switch (k) { case 0 -> b; default -> null; };
        return v == null;
    }
    boolean mixed(int k, Integer i, long l) {
        var v = switch (k) { case 0 -> i; case 1 -> l; default -> null; };
        if (v == null) return true;
        return v == i;
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 按源码顺序收集满足条件的表达式的类型（推不出来时是 `?`）。
    fn expr_types(text: &str, keep: fn(&ast::Expr) -> bool) -> Vec<String> {
        let fx = fixture(text);
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        root.descendants()
            .filter_map(ast::Expr::cast)
            .filter(keep)
            .map(|e| {
                sema.type_of_expr(file, &e)
                    .map(|ty| ty.display(&fx.db).to_string())
                    .unwrap_or_else(|| "?".to_owned())
            })
            .collect()
    }

    /// 条件表达式和 switch 表达式的结果类型（JLS §15.25、§15.28.1）：两个装箱数值类型按
    /// javac 的数值规则提升（`Integer` 和 `Long` 是 `long`，`byte` 和 `Byte` 是 `byte`），
    /// 其余是 lub。`null` 分支保留：`b ? null : "a"` 是 `String`，`b ? null : 1` 是 `Integer`。
    #[test]
    fn conditional_and_switch_result_types() {
        let text = r#"
class Main {
    static class P {}
    static class A extends P {}
    static class Z extends P {}
    void f(boolean b, Integer i, Long l, A a, Z z, String s, Boolean bo) {
        var x1 = b ? i : l;
        var x2 = b ? a : z;
        var x3 = b ? null : s;
        var x4 = b ? null : 1;
        var x5 = b ? i : i;
        var x6 = b ? i : 1;
        var x7 = b ? 'a' : 1;
        var x8 = b ? 'a' : 1L;
        var x9 = b ? l : bo;
        var x10 = switch (1) { case 0 -> i; default -> l; };
        var x11 = switch (1) { case 0 -> a; default -> z; };
        var x12 = switch (1) { case 0 -> null; default -> s; };
        var x13 = switch (1) { case 0 -> null; default -> 1; };
        var x14 = switch (1) { case 0 -> i; case 1 -> l; default -> null; };
    }
}
"#;
        assert_eq!(
            expr_types(text, |e| matches!(e, ast::Expr::ConditionalExpr(_))),
            ["long", "Main.P", "String", "Integer", "Integer", "int", "char", "long", "Object",]
        );
        assert_eq!(
            expr_types(text, |e| matches!(e, ast::Expr::SwitchExpr(_))),
            ["long", "Main.P", "String", "Integer", "Number"]
        );
    }

    /// #651：二进制名里的 `$` 只有表示嵌套类时才显示成 `.`；标识符自己带的 `$`
    /// （`Foo$Bar`、`$Foo`、`Foo$`）原样保留。
    #[test]
    fn dollar_in_type_names_is_not_nesting() {
        let text = r#"
class Foo$Bar { }
class D1 { void m() { Foo$Bar x = new Foo$Bar(); } }
class A$B$C { }
class D2 { void m() { A$B$C x = new A$B$C(); } }
class $Foo { }
class D3 { void m() { $Foo x = new $Foo(); } }
class Foo$ { }
class D4 { void m() { Foo$ x = new Foo$(); } }
class Outer { static class Inner$X {} }
class D5 { void m() { Outer.Inner$X x = new Outer.Inner$X(); } }
"#;
        assert_eq!(
            expr_types(text, |e| matches!(e, ast::Expr::NewExpr(_))),
            ["Foo$Bar", "A$B$C", "$Foo", "Foo$", "Outer.Inner$X"]
        );
    }

    /// #162 的复现：条件表达式和 switch 表达式的结果类型是最小上界，静态成员按它查找，
    /// 重载决议和 `==` 都按它检查。javac 25 编译无错误。
    #[test]
    fn conditional_and_switch_reference_results_use_the_lub() {
        let diags = check(
            r#"
class Cond {
    static class P { static Long value = 1L; }
    static class A extends P { static Integer value = 1; }
    static class Z extends P {}
    static String pick(A a) { return ""; }
    static int pick(P p) { return 0; }
    static <T> T choose(T a, T b) { return a; }

    void numeric(boolean b, Integer i, Long l) {
        var n = b ? i : l;
        n = 5L;
    }

    boolean generic(boolean b, Integer i, Long l) {
        var v = choose(b ? i : l, i);
        return v == i;
    }

    int reference(boolean b, A a, Z z) {
        var x = b ? a : z;
        return pick(x);
    }

    int switchResult(int k, A a, Z z) {
        var x = switch (k) { case 0 -> a; default -> z; };
        return pick(x);
    }

    Long staticMember(boolean b, A a, Z z) {
        var x = b ? a : z;
        return x.value;
    }

    boolean unrelated(boolean b, Long l, Boolean bo, Integer i) {
        return (b ? l : bo) == i;
    }

    boolean nested(boolean b, Integer i, Long l, Boolean bo) {
        return (b ? (b ? i : l) : bo) == i;
    }

    boolean nestedNull(int k, boolean b, Integer i, Long l) {
        var v = switch (k) { case 0 -> b ? i : l; default -> null; };
        return v == null;
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 多重 catch 的形参按各备选的最小上界参与重载决议（JLS 14.20）：`A | B` 是 `Base`，
    /// 选 `f(Base)`。javac 编译无错误。
    #[test]
    fn multi_catch_parameter_has_the_lub_type() {
        let diags = check(
            r#"
class Base extends Exception {}
class A extends Base {}
class B extends Base {}
public class Main {
    static String f(A e) { return "a"; }
    static int f(Base e) { return 1; }
    static void g() throws A, B {}
    int use() {
        try {
            g();
        } catch (A | B e) {
            return f(e);
        }
        return 0;
    }
}
"#,
        );
        let wrong: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::AmbiguousCall
                )
            })
            .collect();
        assert!(wrong.is_empty(), "{diags:?}");
    }

    /// 两个同参数个数的泛型构造器竞争、实参里夹着多态表达式（菱形构造）时，
    /// lambda 形参的类型要来自幸存候选解出来的签名，而不是第一个实参的类型。
    /// javac 编译无警告（JLS 18.5.2 / 18.5.4）。
    #[test]
    fn lambda_params_follow_the_surviving_overload_not_the_first_arg() {
        let diags = check(
            r#"
public class Main {
    interface Callable<T> {
        T call() throws Exception;
    }

    interface Textish {
        String asString();
    }

    static final class Wrap implements Textish {
        @Override
        public String asString() {
            return "wrap";
        }
    }

    interface Scalar<S> {
        S value() throws Exception;
    }

    interface Func<A, B> {
        B apply(A a) throws Exception;
    }

    static final class IsBlank implements Scalar<Boolean> {
        final Textish origin;

        IsBlank(Textish text) {
            this.origin = text;
        }

        @Override
        public Boolean value() {
            return true;
        }
    }

    static final class Flattened<X, Y> implements Func<X, Y> {
        final Func<X, Scalar<Y>> origin;

        Flattened(Func<X, Scalar<Y>> origin) {
            this.origin = origin;
        }

        @Override
        public Y apply(X x) throws Exception {
            return this.origin.apply(x).value();
        }
    }

    static final class ScalarOf<T> implements Scalar<T> {
        final Callable<? extends T> origin;

        ScalarOf(Callable<? extends T> origin) {
            this.origin = origin;
        }

        @Override
        public T value() throws Exception {
            return this.origin.call();
        }
    }

    static final class Ternary<T> {
        final T value;

        <X> Ternary(
            X input,
            Func<? super X, Boolean> cond,
            Func<? super X, ? extends T> cons,
            Func<? super X, ? extends T> alter
        ) {
            throw new UnsupportedOperationException();
        }

        <X> Ternary(
            Scalar<? extends X> input,
            Func<? super X, Boolean> cond,
            Func<? super X, ? extends T> cons,
            Func<? super X, ? extends T> alter
        ) throws Exception {
            this.value = cond.apply(input.value()) ? cons.apply(input.value()) : alter.apply(input.value());
        }
    }

    public static void main(String[] args) throws Exception {
        CharSequence cs = new Ternary<>(
            new ScalarOf<>(() -> new Wrap()),
            new Flattened<>(IsBlank::new),
            t -> t,
            t -> t.asString() + "!"
        ).value.toString();
        System.out.println(cs);
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedName
                        | DiagnosticCode::UnresolvedField
                        | DiagnosticCode::UnresolvedMethod
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::AmbiguousCall
                )
            })
            .collect();
        assert!(bad.is_empty(), "{diags:?}");
    }

    /// 泛型类的构造器引用作实参、调用结果又没有目标类型时，类的类型实参由函数类型的形参推出：
    /// `apply(Box::new, "x")` 是 `Box<String>`，不是原始的 `Box`。
    #[test]
    fn generic_constructor_refs_take_type_args_from_functional_inputs() {
        let diags = check(
            r#"
interface Function<A, B> { B apply(A a); }
interface BiFunction<A, B, C> { C apply(A a, B b); }
class Box<T> { T v; Box(T v) { this.v = v; } T get() { return v; } }
class Pair<K, V> {
    K k; V v;
    Pair(K k, V v) { this.k = k; this.v = v; }
    K key() { return k; }
    V value() { return v; }
}
public class Main {
    static <A, B> B apply(Function<A, B> f, A a) { return f.apply(a); }
    static <A, B, C> C apply2(BiFunction<A, B, C> f, A a, B b) { return f.apply(a, b); }
    void m() {
        String w = apply(Box::new, "x").get().trim();
        int q = apply2(Pair::new, "a", 1).value().intValue();
        String r = apply2(Pair::new, "a", 1).key().trim();
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::UnresolvedMethod),
            "{diags:?}"
        );
    }

    /// 数组实参的擦除类型就是它自己：能不能交给基本类型 / 类形参只取决于它是数组。
    /// `new C(new String[0])` 对 `C(Collection)`、`C(int)` 都确定不适用；交给 `Object` 形参
    /// 仍然合法，不报。
    #[test]
    fn array_arguments_are_checked_against_constructor_parameters() {
        let diags = check(
            r#"
import java.util.Collection;

class C<E> {
    C(Collection<? extends E> c) {}
    C(int n) {}
    void bad() {
        new C<String>(new String[0]);
        new C<String>(new int[0]);
    }
}

class D {
    D(Object o) {}
    void good() { new D(new String[0]); }
}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::ArgumentMismatch, "C".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "C".to_owned()),
            ]
        );
    }

    #[test]
    fn annotations_outside_their_target() {
        let diags = check(
            r#"
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target({ElementType.FIELD, ElementType.TYPE_USE})
@interface Col {}

@Target(ElementType.LOCAL_VARIABLE)
@interface Tmp {}

@Target(ElementType.PARAMETER)
@interface Par {}

@Override
class Main {
    @Col int x;
    @Col String name() { return ""; }
    @Col void run() {}
    @Override public String toString() { return ""; }
    void f(@Col String s) {
        @Tmp int a = 0;
        try {} catch (@Par Exception e) {} catch (@Tmp RuntimeException e) {}
    }
    @FunctionalInterface int y;
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        // 类上的 `@Override`、void 方法上的类型注解、catch 形参上的 `@Tmp`、
        // 字段上的 `@FunctionalInterface`
        assert_eq!(
            found,
            ["Override", "Col", "Tmp", "FunctionalInterface"],
            "{diags:?}"
        );
    }

    /// #590：接收者参数的类型 / 名字要和所在的类（构造器是外层类）一致，静态方法不能有。
    #[test]
    fn receiver_parameter_type_and_name_are_checked() {
        let diags = check(
            r#"
class Outer1 { class Inner { Inner(Outer1 Outer1.this, int x) {} } }
class Outer2 { class Inner { Inner(Inner this, int x) {} } }
class Outer3 { void m(int this) {} }
class Outer4 { static void m(Outer4 this) {} }
class Outer5 { class Inner { void m(Outer5 this) {} } }
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidDeclaration | DiagnosticCode::StaticContext
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (DiagnosticCode::InvalidDeclaration, "Inner"),
                (DiagnosticCode::InvalidDeclaration, "this"),
                (DiagnosticCode::InvalidDeclaration, "int"),
                (DiagnosticCode::StaticContext, "this"),
                (DiagnosticCode::InvalidDeclaration, "Outer5"),
            ],
            "{diags:?}"
        );
    }

    /// #590：静态嵌套类没有外层实例，构造器的接收者不能用 `Outer.this` 限定。
    #[test]
    fn static_nested_constructor_receiver_is_not_an_enclosing_instance() {
        let diags = check("class O9 { static class S { S(O9 O9.this) {} } }");
        let found: Vec<(&str, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidDeclaration | DiagnosticCode::StaticContext
                )
            })
            .map(|(code, text)| (code.as_str(), text.as_str()))
            .collect();
        assert_eq!(found, [("static-context", "this")], "{diags:?}");
    }

    #[test]
    fn receiver_parameters_reject_illegal_position_and_shape() {
        use DiagnosticCode::{IllegalModifiers, InvalidDeclaration};
        for (source, expected) in [
            ("record R(R this) {}", (InvalidDeclaration, "this")),
            ("class T { java.util.function.Consumer<T> c = (T this) -> {}; }", (InvalidDeclaration, "this")),
            ("class T { void m(int n, T this) {} }", (InvalidDeclaration, "this")),
            ("class T { void m(T this, T this) {} }", (InvalidDeclaration, "this")),
            ("class T { void m(final T this) {} }", (IllegalModifiers, "final")),
            ("class T { void m(T ... this) {} }", (InvalidDeclaration, "...")),
            ("class T { void m(T this[]) {} }", (InvalidDeclaration, "[")),
            ("class T { class I { I(int n, T T.this) {} } }", (InvalidDeclaration, "this")),
            ("class T { class I { I(T T.this, T T.this) {} } }", (InvalidDeclaration, "this")),
            ("class T { class I { I(final T T.this) {} } }", (IllegalModifiers, "final")),
            ("class T { class I { I(T T.this[]) {} } }", (InvalidDeclaration, "[")),
            ("import java.lang.annotation.*; @Target(ElementType.TYPE_USE) @interface A {} class T { void m(T @A this) {} }", (InvalidDeclaration, "@A")),
            ("import java.lang.annotation.*; @Target(ElementType.TYPE_USE) @interface A {} class T { void m(T @A ... this) {} }", (InvalidDeclaration, "...")),
        ] {
            let diags = check(source);
            let actual: Vec<_> = diags
                .iter()
                .filter(|(code, _)| matches!(code, IllegalModifiers | InvalidDeclaration))
                .map(|(code, text)| (*code, text.as_str()))
                .collect();
            assert_eq!(actual, [expected], "{source}: {diags:?}");
        }
    }

    #[test]
    fn receiver_parameter_shape_keeps_valid_ordinary_and_annotated_parameters() {
        let diags = check(
            r#"
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface A {}
class T<E> {
    class Inner<F> {
        Inner(@A T<E> T.this, final int n, String... values) {}
        void f(T<E>.@A Inner<F> this, final int n) {}
    }
    void f(@A T<E> this, final int n, @A String... values) {}
    void qualified(T<E> T.this) {}
    void ordinary(final int n, String... values) {}
}
"#,
        );
        let actual: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidDeclaration | DiagnosticCode::IllegalModifiers
                )
            })
            .collect();
        assert!(actual.is_empty(), "{diags:?}");
    }

    /// #590：合法的接收者参数写法不能被误报。
    #[test]
    fn accepts_legal_receiver_parameters() {
        let diags = check(
            r#"
class Outer { class Inner { Inner(Outer Outer.this, int x) {} } }
class Plain { void m(Plain this) {} }
class Nested { class Inner { void m(Inner this) {} } }
interface Iface { default void m(Iface this) {} }
class Generic<T> {
    class Inner { Inner(Generic<T> Generic.this) {} }
    void m(Generic<T> this) {}
}
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidDeclaration | DiagnosticCode::StaticContext
                )
            })
            .collect();
        assert!(found.is_empty(), "{diags:?}");
    }

    /// #590：顶层类的构造器不能有接收者参数（javac: receiver parameter not applicable
    /// for constructor of top-level class）。
    #[test]
    fn top_level_constructor_has_no_receiver_parameter() {
        let diags = check("class Top { Top(Top this) {} }");
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidDeclaration)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["Top this"], "{diags:?}");
    }

    /// #589：普通局部变量声明上的注解要求 `@Target` 有 `LOCAL_VARIABLE` 或 `TYPE_USE`，
    /// 只有 `TYPE` 不能放行；局部类声明仍然接受 `TYPE`。
    #[test]
    fn local_variable_declaration_rejects_type_only_annotation() {
        let diags = check(
            r#"
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

@Target(ElementType.TYPE) @interface TypeOnly {}
@Target(ElementType.TYPE_USE) @interface UseOnly {}
@Target(ElementType.LOCAL_VARIABLE) @interface LocalOnly {}

class Main {
    void f() {
        @TypeOnly int a = 0;
        @TypeOnly var b = 0;
        @TypeOnly int[] c = new int[0];
        @TypeOnly final int d = 0, e = 0;
        @UseOnly int ok1 = 0;
        @LocalOnly int ok2 = 0;
        @TypeOnly class Local {}
    }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["TypeOnly", "TypeOnly", "TypeOnly", "TypeOnly"],
            "{diags:?}"
        );
    }

    /// #621：类型位置上的注解也要按 `@Target` 检查；限定类型名只能在最后一段前写注解。
    #[test]
    fn annotation_targets_in_type_contexts() {
        let diags = check(
            r#"
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface A { }
class Q1 { @A java.lang.String f; }
class Q2 { void m(@A java.lang.String s) { } }
class Q3 { Object m() { return new @A java.lang.StringBuilder(); } }
class Q4 { Object m(Object o) { return (@A java.lang.String) o; } }
class Q5 { java.util.List<@A java.lang.String> l; }
class Q6 { void m() throws @A java.io.IOException { } }
class Q7 { void m() { @A java.lang.String s = null; } }
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["A", "A", "A", "A", "A", "A", "A"], "{diags:?}");

        let ok = check(
            r#"
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface A { }
class Ok {
    java.util.@A List<@A String> l;
    void m(@A String s) { }
}
"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
    }

    /// #620：方法引用限定符、无绑定变量的 `instanceof` 和数组维度上可以写类型注解。
    #[test]
    fn type_annotations_in_method_refs_instanceof_and_dims() {
        let diags = check(
            r#"
import java.lang.annotation.*;
import java.util.List;
import java.util.function.Function;
@Target(ElementType.TYPE_USE) @interface A { }
interface IntFunc<T> { T apply(int i); }
class M {
    Function<String, Integer> f = @A String::length;
    Function<String, Integer> g = @A Integer::parseInt;
    IntFunc<String[]> h = @A String[]::new;
    IntFunc<String[]> i = String @A []::new;
    int a @A [] = new int[1];
    int[] b = new int @A [1];
    boolean p(Object o) { return o instanceof @A String; }
    boolean q(Object o) { return o instanceof @A String[]; }
    boolean r(Object o) { return o instanceof @A List<?>; }
    boolean s(Object o) { return o instanceof @A String x; }
}
"#,
        );
        assert!(
            !diags.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::SyntaxError
                    | DiagnosticCode::AnnotationNotApplicable
                    | DiagnosticCode::TypeMismatch
                    | DiagnosticCode::UnresolvedType
            )),
            "{diags:?}"
        );
    }

    #[test]
    fn annotations_without_target_cannot_annotate_type_uses() {
        let diags = check(
            r#"
import java.util.List;
import java.util.function.Function;
import java.lang.annotation.*;
@interface A {}
@Retention(RetentionPolicy.RUNTIME) @interface B {}
@Target(ElementType.TYPE_USE) @interface TU {}
@java.lang.annotation . Target(ElementType.TYPE_USE) @interface WithSpaces {}
@A class Main<@A T> {
    @A String legitimate;
    List<@A String> one;
    List<@B String> two;
    String @A [] three;
    List<@WithSpaces String> four;
    List<@TU String> five;
    <X extends @A Number> void bound() {}
    void thrown() throws @A Exception {}
    boolean inst(Object o) { return o instanceof @A String; }
    Object cast(Object o) { return (@A String)o; }
    Object create() { return new @A String(); }
    Object arr() { return new String @A [1]; }
    Function<String,Integer> ref = @A String::length;
    record Rec(@A String x) {}
    void valid(@A String s) { @A String t = s; }
}
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["A", "B", "A", "A", "A", "A", "A", "A", "A", "A"],
            "{diags:?}"
        );
    }

    #[test]
    fn declaration_annotations_cannot_annotate_array_or_varargs_dimensions() {
        let diags = check(
            r#"
import java.lang.annotation.*;
@interface A {}
@Target({ElementType.FIELD, ElementType.PARAMETER, ElementType.METHOD}) @interface Decl {}
@Target(ElementType.TYPE_USE) @interface TU {}
class Dimensions {
    String one @A [];
    String two @Decl [];
    String ret() @A [] { return null; }
    void args(String @A ... xs) {}
    void params(String xs @Decl []) {}
    Object arr() { return new String @Decl [1]; }
    String good @TU [];
    String good2() @TU [] { return null; }
    void ok(String @TU ... xs) {}
    Object okarr() { return new String @TU [1]; }
}
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["A", "Decl", "A", "A", "Decl", "Decl"], "{diags:?}");
    }

    #[test]
    fn receiver_parameters_require_type_use_annotations() {
        let diags = check(
            r#"
import java.lang.annotation.*;
@interface Plain {}
@Target(ElementType.PARAMETER) @interface Param {}
@Target(ElementType.TYPE_USE) @interface TU {}
@Target({ElementType.PARAMETER,ElementType.TYPE_USE}) @interface Both {}
class Receivers {
    void a(@Plain Receivers this) {}
    void b(@Param Receivers this) {}
    void c(@TU Receivers this) {}
    void d(@Both Receivers this) {}
    void normal(@Plain Receivers r, @Param Receivers s) {}
    class Inner {
        Inner(@Plain Receivers Receivers.this) {}
        Inner(@Param Receivers Receivers.this, int x) {}
        Inner(@TU Receivers Receivers.this, String x) {}
    }
}
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["Plain", "Param", "Plain", "Param"], "{diags:?}");
    }

    /// #621：`TYPE_PARAMETER` 注解不能用在类型实参或类型参数的上界上。
    #[test]
    fn type_parameter_annotation_in_type_context() {
        let diags = check(
            r#"
import java.lang.annotation.*;
import java.util.*;
@Target(ElementType.TYPE_PARAMETER) @interface TP { }
class P1 { List<@TP String> l; }
class P2 { <T extends @TP Number> void m() { } }
class P3 { java.util.function.Function<@TP String, @TP Integer> f; }
class Ok<@TP T> { }
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AnnotationNotApplicable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["TP", "TP", "TP", "TP"], "{diags:?}");
    }

    /// #621：记录模式上不能写类型注解，嵌套组件模式上的注解仍然合法。
    #[test]
    fn annotations_on_record_patterns() {
        let diags = check(
            r#"
import java.lang.annotation.*;
@Target(ElementType.TYPE_USE) @interface A { }
record R(String s) { }
class P1 {
    int m(Object o) {
        return switch (o) {
            case @A R(String s) -> 1;
            default -> 0;
        };
    }
    boolean n(Object o) { return o instanceof R(@A String s); }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidPattern)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["@A"], "{diags:?}");
    }

    /// #621：容器注解能用的位置不能比可重复注解多，保留策略不能更短。
    #[test]
    fn repeatable_container_targets_and_retention() {
        let messages = invalid_annotation_messages(
            r#"
import java.lang.annotation.*;
@Repeatable(AC1.class) @Target(ElementType.METHOD) @interface A1 { }
@Target(ElementType.FIELD) @interface AC1 { A1[] value(); }
class RP1 { @A1 @A1 void m() { } }

@Repeatable(AC2.class) @Retention(RetentionPolicy.RUNTIME) @interface A2 { }
@Retention(RetentionPolicy.CLASS) @interface AC2 { A2[] value(); }
class RP2 { @A2 @A2 void m() { } }
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
//- /Retention.java
package java.lang.annotation;
public @interface Retention { RetentionPolicy value(); }
//- /RetentionPolicy.java
package java.lang.annotation;
public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
"#,
        );
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(messages.iter().any(|m| m.contains("适用")), "{messages:?}");
        assert!(
            messages.iter().any(|m| m.contains("可重复注解")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.contains("保留策略")),
            "{messages:?}"
        );
    }

    #[test]
    fn annotation_element_value_type_mismatches() {
        let diags = check(
            r#"
@interface A1 { int v(); }
@A1(v = "s") class C1 {}
@interface A2 { int v(); }
@A2(v = 1.5) class C2 {}
@interface A3 { int v(); }
@A3(v = null) class C3 {}
@interface A4 { Class<?> value(); }
@A4("x") class C4 {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["\"s\"", "1.5", "null", "\"x\""], "{diags:?}");
    }

    /// #594：注解元素的 `Class<? extends Lib>` 界来自声明（源码或 class 文件），
    /// `String.class` 不满足；`Lib.class`、子类和 `Class<?>` 元素照旧接受。
    #[test]
    fn annotation_class_element_respects_the_declared_bound() {
        let diags = check(
            r#"
class Lib {}
class Sub extends Lib {}
@interface Bound { Class<? extends Lib> value(); }
@interface AnyClass { Class<?> value(); }

@Bound(String.class) class Bad {}
@Bound(Lib.class) class Good1 {}
@Bound(Sub.class) class Good2 {}
@AnyClass(String.class) class Good3 {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["String.class"], "{diags:?}");
    }

    #[test]
    fn annotation_missing_default_value() {
        let diags = check(
            r#"
@interface Ann { int value(); }
@Ann class C {}
@interface WithDefault { int value() default 1; }
@WithDefault class D {}
@interface Multi { int x(); int y() default 2; }
@Multi class E {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["Ann", "Multi"], "{diags:?}");
    }

    #[test]
    fn annotation_unknown_element_name() {
        let diags = check(
            r#"
@interface Ann { int value(); }
@Ann(x = 1) class C {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        // 未知的 x，以及没有给出的 value（javac 两条都报）
        assert_eq!(found, ["Ann", "x"], "{diags:?}");
    }

    #[test]
    fn annotation_duplicate_element() {
        let diags = check(
            r#"
@interface Ann { int value(); }
@Ann(value = 1, value = 2) class C {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["value"], "{diags:?}");
    }

    #[test]
    fn annotation_single_element_shorthand_needs_value() {
        let diags = check(
            r#"
@interface One { int x(); }
@One(1) class C {}
@interface Two { int x(); int y() default 0; }
@Two(1) class D {}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["One", "1", "Two", "1"], "{diags:?}");
    }

    #[test]
    fn legal_annotation_element_values_are_accepted() {
        let diags = check(
            r#"
@interface Inner { int n() default 0; }
@interface E {
    int i();
    int sum();
    int neg();
    char c();
    char c2();
    byte b();
    byte b2();
    short s();
    long l();
    float f();
    double d();
    boolean z();
    String str();
    Class<?> cls();
    Class<?> cls2();
    java.lang.annotation.ElementType e();
    int[] arr();
    int[] single();
    String[] strs();
    String[] strs2();
    Inner nested();
    Inner[] nestedArr();
    String maybe();
    int k();
    int max();
}
class Constants { static final int K = 3; }
@E(i = 1, sum = 1 + 2, neg = -1, c = 'x', c2 = 1, b = 1, b2 = 'x', s = 1, l = 1,
   f = 1, d = 1.5, z = true, str = "a" + "b", cls = String.class, cls2 = int.class,
   e = java.lang.annotation.ElementType.TYPE, arr = {1, 2}, single = 1, strs = "a",
   strs2 = {"b"}, nested = @Inner, nestedArr = @Inner, maybe = "m",
   k = Constants.K, max = Integer.MAX_VALUE)
class C {}
@Deprecated class D {}
@SuppressWarnings("unused") class F {}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn unimported_types_in_annotation_values_are_reported() {
        let errors = errors_in_all_files(
            r#"
//- /pkg/Mode.java
package pkg;
public enum Mode { ASYNC }
//- /pkg/Inner.java
package pkg;
public @interface Inner { Mode mode(); }
//- /pkg/Outer.java
package pkg;
public @interface Outer { Inner nested(); }
//- /use/Main.java
package use;
import pkg.Inner;
import pkg.Outer;
@interface Map {
    int code() default 0;
    Class<?> type() default Object.class;
}
class Main {
    @Outer(nested = @Inner(mode = Mode.ASYNC))
    @Map(code = Missing.CODE, type = Missing.class)
    void run() {}
}
"#,
        );
        let unresolved: Vec<(&str, DiagnosticCode, &str)> = errors
            .iter()
            .filter(|(path, _, _)| path == "/use/Main.java")
            .map(|(path, code, text)| (path.as_str(), *code, text.as_str()))
            .collect();
        assert_eq!(
            unresolved,
            [
                ("/use/Main.java", DiagnosticCode::UnresolvedName, "Mode"),
                ("/use/Main.java", DiagnosticCode::UnresolvedName, "Missing"),
                ("/use/Main.java", DiagnosticCode::UnresolvedName, "Missing"),
            ],
            "{errors:?}"
        );
    }

    #[test]
    fn compiled_generated_sources_in_annotation_values_are_clean() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/app/Map.java
package app;
public @interface Map {
    int code() default 0;
    Class<?> type() default Object.class;
}
//- /app/target/generated-sources/annotations/app/Generated.java
package app;
public class Generated {
    public static final int CODE = 1;
}
//- /app/src/main/java/app/Main.java
package app;
class Main {
    @Map(type = Generated.class, code = Generated.CODE)
    void generated(@Map(type = app.Generated.class) int p) {}
}
"#,
        );
        assign_source_roots(
            &mut fx,
            &[
                ("/app/src/main/java", SourceRootKind::Main),
                (
                    "/app/target/generated-sources/annotations",
                    SourceRootKind::Generated,
                ),
            ],
        );
        let main = fx.file_by_path("/app/src/main/java/app/Main.java").source;
        let diags = diagnostics(&fx.db, main, &DiagnosticsConfig::default());
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn generated_main_does_not_see_ordinary_test_sources() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/demo/Main.java
package demo;
class Main { GeneratedMain g; }
//- /app/src/test/java/demo/TestOnly.java
package demo;
class TestOnly { GeneratedMain g; }
//- /app/target/generated-sources/annotations/demo/GeneratedMain.java
package demo;
class GeneratedMain { TestOnly test; }
"#,
        );
        assign_source_roots(
            &mut fx,
            &[
                ("/app/src/main/java", SourceRootKind::Main),
                ("/app/src/test/java", SourceRootKind::Test),
                (
                    "/app/target/generated-sources/annotations",
                    SourceRootKind::Generated,
                ),
            ],
        );
        for (path, expected) in [
            ("/app/src/main/java/demo/Main.java", 0),
            ("/app/src/test/java/demo/TestOnly.java", 0),
            (
                "/app/target/generated-sources/annotations/demo/GeneratedMain.java",
                1,
            ),
        ] {
            let file = fx.file_by_path(path).source;
            let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
            let unresolved = diags
                .iter()
                .filter(|d| d.code == DiagnosticCode::UnresolvedType)
                .count();
            assert_eq!(unresolved, expected, "{path}: {diags:?}");
        }
    }

    #[test]
    fn generated_test_source_visibility_matches_maven_compilations() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/demo/Main.java
package demo;
class Main { GeneratedMain main; GeneratedTest missing; }
//- /app/src/test/java/demo/Tests.java
package demo;
class Tests { GeneratedMain main; GeneratedTest test; }
//- /app/target/generated-sources/annotations/demo/GeneratedMain.java
package demo;
class GeneratedMain { Tests missing; GeneratedTest missingToo; }
//- /app/target/generated-test-sources/test-annotations/nonmatching/GeneratedTest.java
package demo;
class GeneratedTest { GeneratedMain main; Tests tests; }
"#,
        );
        assign_source_roots(
            &mut fx,
            &[
                ("/app/src/main/java", SourceRootKind::Main),
                ("/app/src/test/java", SourceRootKind::Test),
                (
                    "/app/target/generated-sources/annotations",
                    SourceRootKind::Generated,
                ),
                (
                    "/app/target/generated-test-sources/test-annotations",
                    SourceRootKind::GeneratedTest,
                ),
            ],
        );
        let db = &mut fx.db;
        let ws = workspace(db);
        let mut project = (**ws.project(db)).clone();
        project.modules[0].language_level = Some(17);
        project.modules[0].test_language_level = Some(21);
        ws.set_project(db).to(Arc::new(project));
        for (path, expected, level) in [
            ("/app/src/main/java/demo/Main.java", 1, 17),
            ("/app/src/test/java/demo/Tests.java", 0, 21),
            ("/app/target/generated-sources/annotations/demo/GeneratedMain.java", 2, 17),
            ("/app/target/generated-test-sources/test-annotations/nonmatching/GeneratedTest.java", 0, 21),
        ] {
            let file = fx.file_by_path(path).source;
            assert_eq!(language_level::language_level(&fx.db, file), Some(level));
            let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
            assert_eq!(diags.iter().filter(|d| d.code == DiagnosticCode::UnresolvedType).count(), expected, "{path}: {diags:?}");
            assert!(!diags.iter().any(|d| d.code == DiagnosticCode::PackageMismatch), "{path}: {diags:?}");
        }
    }

    #[test]
    fn generated_test_classes_are_visible_through_test_jar_dependencies_only() {
        let mut fx = fixture(
            r#"
//- /lib/main/demo/GeneratedMain.java
package demo;
public class GeneratedMain {}
//- /lib/test/demo/GeneratedTest.java
package demo;
public class GeneratedTest {}
//- /app/demo/Use.java
package demo;
class Use { GeneratedMain main; GeneratedTest missing; }
//- /test-jar/demo/Use.java
package demo;
class Use { GeneratedTest test; }
"#,
        );
        assign_modules_with_deps(
            &mut fx,
            &[
                (
                    "/lib/main/demo/GeneratedMain.java",
                    0,
                    SourceRootKind::Generated,
                ),
                (
                    "/lib/test/demo/GeneratedTest.java",
                    0,
                    SourceRootKind::GeneratedTest,
                ),
                ("/app/demo/Use.java", 1, SourceRootKind::Main),
                ("/test-jar/demo/Use.java", 2, SourceRootKind::Main),
            ],
            &[(1, 0)],
        );
        let db = &mut fx.db;
        let ws = workspace(db);
        let mut project = (**ws.project(db)).clone();
        project.modules[2].dependencies.push(Dependency {
            target: DependencyTarget::ModuleTests(ModuleId(0)),
            scope: Scope::Compile,
        });
        ws.set_project(db).to(Arc::new(project));
        for (path, expected) in [("/app/demo/Use.java", 1), ("/test-jar/demo/Use.java", 0)] {
            let file = fx.file_by_path(path).source;
            let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
            assert_eq!(
                diags
                    .iter()
                    .filter(|d| d.code == DiagnosticCode::UnresolvedType)
                    .count(),
                expected,
                "{path}: {diags:?}"
            );
        }
    }

    /// #706：Lombok 往手写的构建器类里补存放设置项的字段。构建器实例方法里不加限定的 `label`
    /// 是构建器自己的可变字段，不是外层类的 final 实例字段（不是 static-context，也不是给 final 赋值）。
    #[test]
    fn lombok_builder_fields_in_a_hand_written_builder() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    boolean toBuilder() default false;
    @interface Default {}
}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /app/Example.java
package app;
import java.util.List;
import java.util.Map;
import lombok.Builder;
import lombok.Singular;
import lombok.Value;

@Value
class Example {
    String label;

    @Builder(toBuilder = true)
    private Example(String label) {
        this.label = label;
    }

    public static class ExampleBuilder {
        public ExampleBuilder fill() {
            if (label == null) {
                label = "default";
            }
            return this;
        }
    }
}

@Builder
class Settings {
    @Builder.Default private int size = 3;
    @Singular private List<String> items;
    @Singular private Map<String, Integer> entries;

    static class SettingsBuilder {
        int count() {
            return (size$set ? size$value : 0) + items.size() + entries$key.size() + entries$value.size();
        }
    }
}
"#,
        );
        assert_eq!(errors, Vec::new(), "{errors:?}");
    }

    #[test]
    fn lombok_onx_underscore_annotations_are_accepted() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {
    AnyAnnotation[] onConstructor() default {};
    @interface AnyAnnotation {}
}
//- /lombok/Getter.java
package lombok;
public @interface Getter {
    AnyAnnotation[] onMethod() default {};
    @interface AnyAnnotation {}
}
//- /lombok/Setter.java
package lombok;
public @interface Setter {
    AnyAnnotation[] onMethod() default {};
    AnyAnnotation[] onParam() default {};
    @interface AnyAnnotation {}
}
//- /app/Main.java
package app;
import lombok.*;

@interface Lazy {}
@interface Inject {}

@RequiredArgsConstructor(onConstructor_ = @Lazy)
class ValidSingle {
    @Getter(onMethod_ = {@Lazy, @Deprecated})
    @Setter(onMethod_ = @Inject, onParam_ = @Lazy)
    private String field;

    @RequiredArgsConstructor(onConstructor = @__(@Lazy))
    static class ValidJava7 {}
}

@RequiredArgsConstructor(onConstructor_ = "bad")
class InvalidString {}

@RequiredArgsConstructor(onConstructor = @Lazy)
class MissingUnderscore {}

@RequiredArgsConstructor(onMethod_ = @Lazy)
class WrongElement {}

@RequiredArgsConstructor(onConstructor = @__(@Lazy), onConstructor_ = @Lazy)
class DuplicateOnx {}
"#,
        );
        let invalid: Vec<&str> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(
            invalid,
            ["\"bad\"", "@Lazy", "onMethod_", "onConstructor_"],
            "{errors:?}"
        );
    }

    #[test]
    fn clean_file_has_no_diagnostics() {
        let diags = check(
            r#"
import java.util.List;
import java.util.ArrayList;

class Main {
    int total(List<Integer> xs) {
        int sum = 0;
        for (Integer x : xs) {
            sum += x;
        }
        List<String> names = new ArrayList<>();
        names.add("a");
        return sum + names.size();
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 允许的直接子类型必须写 final / sealed / non-sealed；non-sealed 要有 sealed 直接父类型；
    /// 只有 sealed 类型能写 permits；final + sealed、final + non-sealed、sealed + non-sealed
    /// 都是非法组合。
    #[test]
    fn sealed_modifier_rules() {
        let diags = check(
            r#"
class Main {
    sealed interface Shape permits Final, Sealed, Open, Rec, En, Plain, Abs, Iface, Orphan,
            OpenPermits, FinalSealed, FinalNonSealed, SealedNonSealed {}
    final class Final implements Shape {}
    sealed class Sealed implements Shape permits Leaf {}
    final class Leaf extends Sealed {}
    non-sealed class Open implements Shape {}
    record Rec(int x) implements Shape {}
    enum En implements Shape { A }
    class Plain implements Shape {}
    abstract class Abs implements Shape {}
    interface Iface extends Shape {}
    non-sealed class Orphan {}
    sealed class Base permits OpenPermits {}
    non-sealed class OpenPermits extends Base permits Free {}
    class Free extends OpenPermits {}
    final sealed class FinalSealed {}
    final non-sealed class FinalNonSealed {}
    sealed non-sealed class SealedNonSealed {}
}
"#,
        );
        let sealed: Vec<(&DiagnosticCode, &str)> = diags
            .iter()
            .map(|(code, text)| (code, text.as_str()))
            .collect();
        assert_eq!(
            sealed,
            [
                (&DiagnosticCode::SealedSubtype, "Orphan"),
                (&DiagnosticCode::SealedSubtype, "OpenPermits"),
                (&DiagnosticCode::SealedSubtype, "FinalSealed"),
                (&DiagnosticCode::SealedSubtype, "FinalNonSealed"),
                (&DiagnosticCode::SealedSubtype, "SealedNonSealed"),
                (&DiagnosticCode::SealedSubtype, "Plain"),
                (&DiagnosticCode::SealedSubtype, "Abs"),
                (&DiagnosticCode::SealedSubtype, "Iface"),
                (&DiagnosticCode::SealedSubtype, "non-sealed"),
                (&DiagnosticCode::SealedSubtype, "permits Free"),
                (&DiagnosticCode::SealedSubtype, "sealed"),
                (&DiagnosticCode::SealedSubtype, "non-sealed"),
                (&DiagnosticCode::SealedSubtype, "non-sealed"),
            ],
            "{diags:?}"
        );
    }

    /// 构造器上不能用 `static` / `final` / `native`（JLS 8.8.3）：javac 在构造器名上报
    /// `modifier <x> not allowed here`。一个构造器只报一条，多个非法修饰符按
    /// `static,final,native` 的顺序拼在一起。
    #[test]
    fn rejects_illegal_constructor_modifiers() {
        let diags = constructor_messages(
            r#"
class Main {
    static Main() { }
    final Main(int x) { }
    native Main(String s);
    static final native Main(char c, long n) {}
    strictfp Main(double d) {}
}
"#,
        );
        let msg = |modifier: &str| {
            base_db::tr!(
                "修饰符 {} 不能用在这里",
                "modifier {} not allowed here",
                modifier
            )
        };
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text, message)| (text.as_str(), message.clone()))
            .collect();
        assert_eq!(
            illegal,
            [
                ("Main", msg("static")),
                ("Main", msg("final")),
                ("Main", msg("native")),
                ("Main", msg("static,final,native")),
                ("Main", msg("strictfp")),
            ],
            "{diags:?}"
        );
    }

    /// 合法的写法不该报：访问修饰符、泛型构造器、抽象类的构造器、枚举 / 记录 / 工具类里的
    /// 私有构造器；名字和类名相同但有返回类型的方法是方法，不是构造器。
    #[test]
    fn accepts_legal_constructor_modifiers() {
        let diags = constructor_messages(
            r#"
abstract class AbstractBase {
    protected AbstractBase() {}
}
class Main extends AbstractBase {
    public Main() {}
    protected Main(int x) {}
    private Main(String s) {}
    <T> Main(T t) {}
    @Deprecated Main(char c) {}
    static final native Main Main();
}
enum E {
    A;
    private E() {}
}
record R(int x) {
    private R(int x, int y) { this(x); }
}
class Util {
    private Util() {}
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::IllegalModifiers)
            .collect();
        assert!(illegal.is_empty(), "{diags:?}");
    }

    #[test]
    fn incompatible_generic_interface_inheritance() {
        let diags = check(
            r#"
interface G<T> {}
interface A extends G<String> {}
interface B extends G<Integer> {}
interface Both extends A, B {}
abstract class Parent implements G<String> {}
abstract class Child extends Parent implements B {}
interface C<T> extends G<T> {}
interface D<T> extends C<T> {}
interface Transitive extends D<String>, B {}
interface Raw extends G {}
interface RawMix extends Raw, A {}
interface F<T> extends G<T> {}
interface H<T> extends G<T> {}
interface DifferentVariables<T,U> extends F<T>, H<U> {}
interface RawGeneric<T> extends G<T> {}
interface IndirectRaw extends RawGeneric, A {}
interface Lists extends G<java.util.List<String>> {}
interface IntLists extends G<java.util.List<Integer>> {}
interface NestedArguments extends Lists, IntLists {}
interface Same extends G<String> {}
interface Good extends A, Same {}
interface SameGeneric<U> extends C<U>, D<U> {}
interface SameRaw extends Raw, RawGeneric {}
interface W1 extends G<java.util.List<?>> {}
interface W2 extends G<java.util.List<? extends Object>> {}
interface GoodWildcards extends W1, W2 {}
interface Fixed extends G<String> {}
interface RawBridge<T> extends Fixed {}
interface RawThroughNongeneric extends RawBridge, A {}
interface GoodRawThroughNongeneric extends RawBridge, Raw {}
"#,
        );
        let invalid: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidSupertype)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            invalid,
            [
                "Both",
                "Child",
                "Transitive",
                "RawMix",
                "DifferentVariables",
                "IndirectRaw",
                "NestedArguments",
                "RawThroughNongeneric"
            ],
            "{diags:?}"
        );
    }

    /// `extends` / `implements` 里的类型类别（#264）：`implements` 里写类、接口的 `extends`
    /// 里写类、类的 `extends` 里写接口都要报（javac：`interface expected here` /
    /// `no interface expected here`），继承枚举也要报（javac：`enum classes are not
    /// extensible`），final 类在 `extends` 里还是原来的那条；一个类型至多一条。
    /// 注解类型算接口。minicore 里没有 `java.lang.annotation.Annotation`，
    /// `implements` 注解类型缺 `annotationType()` 的那条靠真 JDK 查（评测场景覆盖）。
    #[test]
    fn supertype_kind_rules() {
        let diags = check(
            r#"
class A { }
final class FA { }
enum E { X }
@interface Ann { }
interface Empty { }
class B implements A { }
interface I extends A { }
class D extends E { }
class G extends Empty { }
class H extends FA { }
class I2 extends java.lang.Runnable { }
class B2 implements String { }
class C2 implements Ann { }
interface J2 extends Ann { }
class G2 implements java.lang.Comparable<G2> { public int compareTo(G2 o) { return 0; } }
class W {
    void f() {
        class L implements A { }
    }
}
"#,
        );
        let relevant: Vec<(&DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidSupertype | DiagnosticCode::IllegalModifiers
                )
            })
            .map(|(code, text)| (code, text.as_str()))
            .collect();
        assert_eq!(
            relevant,
            [
                (&DiagnosticCode::InvalidSupertype, "A"),
                (&DiagnosticCode::InvalidSupertype, "A"),
                (&DiagnosticCode::InvalidSupertype, "E"),
                (&DiagnosticCode::InvalidSupertype, "Empty"),
                (&DiagnosticCode::IllegalModifiers, "FA"),
                (&DiagnosticCode::InvalidSupertype, "java.lang.Runnable"),
                (&DiagnosticCode::InvalidSupertype, "String"),
                (&DiagnosticCode::InvalidSupertype, "A"),
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn repeated_direct_interfaces_use_resolved_type_identity() {
        let diags = check(
            r#"
package p;
interface I<T> {}
interface A extends I<String>, p.I<String> {}
interface B extends I<String>, I<Integer> {}
abstract class C implements I<String>, p.I<String> {}
class Holder { interface N {} }
interface D extends Holder.N, Holder./*comment*/N {}
class Left { interface Choice {} }
class Right { interface Choice {} }
interface Both extends Left.Choice, Right.Choice {}
interface First extends I<String> {}
interface Valid extends I<String>, First {}
class NotInterface {}
interface InvalidKind extends NotInterface, p.NotInterface {}
"#,
        );
        let mut invalid: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidSupertype)
            .map(|(_, text)| text.as_str())
            .collect();
        invalid.sort_unstable();
        assert_eq!(
            invalid,
            [
                "Holder./*comment*/N",
                "I<Integer>",
                "NotInterface",
                "p.I<String>",
                "p.I<String>",
                "p.NotInterface"
            ],
            "{diags:?}"
        );
    }

    /// 只收 `IllegalModifiers` 诊断，按 (名字, 消息) 返回，用来核对报的是哪条规则。
    fn check_illegal_messages(text: &str) -> Vec<(String, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        diagnostics(&fx.db, file, &DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::IllegalModifiers)
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (source[range].to_owned(), d.message)
            })
            .collect()
    }

    fn is_illegal_combination(messages: &[(String, String)], at: &str, a: &str, b: &str) -> bool {
        messages.iter().any(|(name, message)| {
            name == at
                && message.contains(a)
                && message.contains(b)
                && (message.contains("combination") || message.contains("组合"))
        })
    }

    fn is_not_allowed(messages: &[(String, String)], at: &str, modifier: &str) -> bool {
        messages.iter().any(|(name, message)| {
            name == at
                && message.contains(modifier)
                && (message.contains("not allowed") || message.contains("不能用"))
        })
    }

    /// #270：javac 拒绝但此前 analyzer 静默的几种修饰符写法。
    #[test]
    fn remaining_illegal_modifiers() {
        let source = r#"
class C {
    final volatile int x = 1;
    transient void f() {}
    public protected void g() {}
    public protected class N {}
    public protected int y;
    public protected C() {}
}
static class D {}
private class E {}
"#;
        let diags = check(source);
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            illegal,
            ["x", "f", "g", "N", "y", "C", "D", "E"],
            "{diags:?}"
        );

        let messages = check_illegal_messages(source);
        assert!(
            is_illegal_combination(&messages, "x", "final", "volatile"),
            "{messages:?}"
        );
        assert!(is_not_allowed(&messages, "f", "transient"), "{messages:?}");
        assert!(
            is_illegal_combination(&messages, "g", "public", "protected"),
            "{messages:?}"
        );
        assert!(
            is_illegal_combination(&messages, "N", "public", "protected"),
            "{messages:?}"
        );
        assert!(
            is_illegal_combination(&messages, "y", "public", "protected"),
            "{messages:?}"
        );
        assert!(
            is_illegal_combination(&messages, "C", "public", "protected"),
            "{messages:?}"
        );
        assert!(is_not_allowed(&messages, "D", "static"), "{messages:?}");
        assert!(is_not_allowed(&messages, "E", "private"), "{messages:?}");
    }

    /// 顶层类型只禁 static / private / protected；成员类、局部类和匿名类带上这些修饰符
    /// 仍然合法（局部类不能写 static，匿名类不能写修饰符，这里只测成员类）。
    #[test]
    fn remaining_illegal_modifiers_top_level_vs_nested() {
        let diags = check(
            r#"
static class D {}
private class E {}
protected class F {}
class C {
    static class S {}
    private class P {}
    protected class Q {}
    void m() {
        class Local {}
        Object o = new Object() {};
    }
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(illegal, ["D", "E", "F"], "{diags:?}");
    }

    /// 单个访问修饰符、成员类上的 static / private、final 字段（没有 volatile）以及
    /// 顶层的 public / abstract / final / strictfp 都不该报。
    #[test]
    fn remaining_illegal_modifiers_clean_shapes() {
        let diags = check(
            r#"
class C {
    final int x = 1;
    volatile int y;
    transient int z;
    public void a() {}
    protected void b() {}
    private void c() {}
    static class S {}
    private class P {}
}
public class Top {}
abstract class A {}
final class F {}
strictfp class Strict {}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::IllegalModifiers),
            "{diags:?}"
        );
    }

    /// 已有的 abstract/final 检查照常报，且同一处不会再多出一条（包括新检查本可报的
    /// `static not allowed` 和 `public and protected`）。
    #[test]
    fn remaining_illegal_modifiers_do_not_duplicate_existing() {
        let source = r#"
static abstract final class Top {}
class C {
    abstract final void m();
    public protected abstract final class N {}
}
"#;
        let diags = check(source);
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(illegal, ["Top", "m", "N"], "{diags:?}");
        let messages = check_illegal_messages(source);
        assert!(
            is_illegal_combination(&messages, "Top", "abstract", "final"),
            "{messages:?}"
        );
        assert!(!is_not_allowed(&messages, "Top", "static"), "{messages:?}");
        assert!(
            is_illegal_combination(&messages, "m", "abstract", "final"),
            "{messages:?}"
        );
        assert!(
            is_illegal_combination(&messages, "N", "abstract", "final"),
            "{messages:?}"
        );
    }

    #[test]
    fn reports_syntax_errors() {
        let diags = check("class Main { void f() { int x = ; } }");
        assert!(
            diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::SyntaxError),
            "{diags:?}"
        );
    }

    /// 无名包里的类和被 import 的包首段同名时，javac 仍按包路径解析 import（JLS 7.5.1）；
    /// 不能把这个类当成前缀、把后面的段落当成它的成员。
    #[test]
    fn imports_resolve_when_an_unnamed_class_shadows_the_first_package_segment() {
        let diags = check(
            r####"
//- /P11.java
import P11.lib.Lib;
import static P11.lib.Lib.build;
import static P11.lib.Lib.LIMIT;

class P11 {
    Lib lib;
    int limit = LIMIT;
    java.util.List<String> xs = build(String.class);
}
//- /P11/lib/Lib.java
package P11.lib;

public class Lib {
    public static final int LIMIT = 3;
    public static java.util.List<String> build(String type) { return java.util.List.of(type); }
}
"####,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// javac 也拒绝的写法照常报：static on-demand 只能作用于类型，不能作用于包。
    #[test]
    fn static_on_demand_import_of_a_package_is_still_reported() {
        let diags = check(
            r####"
//- /P11.java
import static P11.lib.*;

class P11 { int n = 1; }
//- /P11/lib/Lib.java
package P11.lib;

public class Lib { public static final int LIMIT = 3; }
"####,
        );
        assert_eq!(
            diags,
            vec![(DiagnosticCode::UnresolvedImport, "P11.lib".to_owned())]
        );
    }

    /// 表达式里首段类型名仍遮住同名包（JLS 6.5.3），javac 也报错：不能把这条一起放行。
    #[test]
    fn expression_leading_type_still_shadows_the_same_named_package() {
        let diags = check(
            r####"
//- /P11.java
class P11 {
    void m() { P11.lib.Lib.build("a"); }
}
//- /P11/lib/Lib.java
package P11.lib;

public class Lib { public static void build(String s) {} }
"####,
        );
        assert_eq!(
            diags,
            vec![(DiagnosticCode::UnresolvedField, "lib".to_owned())]
        );
    }

    #[test]
    fn reports_unresolved_and_unused_imports() {
        let diags = check(
            r#"
import java.util.List;
import java.util.Missing;
import java.util.Map;

class Main { Map<String, String> m; }
"#,
        );
        assert!(diags.contains(&(
            DiagnosticCode::UnresolvedImport,
            "java.util.Missing".to_owned()
        )));
        assert!(diags.contains(&(
            DiagnosticCode::UnusedImport,
            "import java.util.List;".to_owned()
        )));
        assert!(
            !diags.iter().any(|(_, text)| text.contains("Map")),
            "{diags:?}"
        );
    }

    #[test]
    fn import_usage_keeps_only_distinct_code_and_doc_names() {
        let cu = ast::CompilationUnit::parse(
            r#"
import a.Unused;
import static b.C.helper;
/** {@link Link#run()} and {@link Link} */
class Main {
    // NotUsed
    void run(Thing item) { item.run(); item.run(); }
}
"#,
        )
        .tree();
        let expected = ["Link", "Main", "Thing", "item", "run"].map(str::to_owned);
        assert_eq!(
            used_identifiers(&cu),
            expected.into_iter().collect::<FxHashSet<_>>()
        );
    }

    #[test]
    fn imports_named_only_in_comments_are_unused_unless_a_doc_comment_links_them() {
        let diags = check(
            r#"
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.Optional;
import java.util.Iterator;
import java.util.ArrayList;

/**
 * Keeps a {@link Map} of entries; see also {@link Set#add(Object)}.
 * An Iterator in prose is not a link.
 * @see Optional
 */
class Main {
    // List<String> names = new ArrayList<>();
    /* Iterator<String> it; */

    /// At most the capacity of the [ArrayList].
    int size;
}
"#,
        );
        let unused: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnusedImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unused,
            ["import java.util.List;", "import java.util.Iterator;"],
            "{diags:?}"
        );
    }

    #[test]
    fn import_usage_reads_markdown_doc_comments() {
        // What counts follows the doc comment parser of JDK 25 (JEP 467).
        let text = r#"
/// A [Link], [some text][Text#run(Param, Array\[\])] and {@link Tag}: Prose is not a link.
///
/// - item
///
///     more about [Listed]: a paragraph of the item
///
/// ```java
/// [Fenced] {@link Fenced}
/// @see Fenced
/// ```
/// @see AfterFence
class Main {
    /// - ```java
    ///   [FencedItem]
    ///   ```
    ///
    /// [Explained]: text, not a definition.
    int field;

    /// ```

    /// [NextComment] and {@code `} `[Ticks]`
    /// {@return a [Returned], after an unclosed ` tick}
    ///
    ///     [Indented]
    ///
    /// `[Ticks]` {@code [Literal]} \[Escaped] [Defined] [Url](https://example.com)
    ///
    /// [Defined]: https://example.com
    ///
    /// @throws Thrown if so
    /// @see Seen#method(Array2[])
    int run() { return 0; }
}
"#;
        let expected = [
            "AfterFence",
            "Array",
            "Array2",
            "Explained",
            "Link",
            "Listed",
            "Main",
            "NextComment",
            "Param",
            "Returned",
            "Seen",
            "Tag",
            "Text",
            "Thrown",
            "field",
            "run",
        ]
        .map(str::to_owned);
        for text in [text.to_owned(), text.replace('\n', "\r\n")] {
            let cu = ast::CompilationUnit::parse(&text).tree();
            assert_eq!(
                used_identifiers(&cu),
                expected.clone().into_iter().collect::<FxHashSet<_>>()
            );
        }
    }

    #[test]
    fn reports_single_type_import_conflicting_with_top_level_type() {
        let diags = check(
            r#"
import java.util.List;
class List {}
"#,
        );
        let conflicts: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConflictingImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(conflicts, ["java.util.List"], "{diags:?}");
    }

    #[test]
    fn reports_two_single_type_imports_with_the_same_simple_name() {
        let diags = check(
            r#"
//- /app/Main.java
import java.util.List;
import other.List;

class Main {}
//- /app/Other.java
package other;
public class List {}
"#,
        );
        let conflicts: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConflictingImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(conflicts, ["other.List"], "{diags:?}");
    }

    /// 同一个简单名的 import 不止两个时，每个和上一个不同的 import 都报。
    #[test]
    fn reports_every_single_type_import_after_the_first() {
        let diags = check(
            r#"
//- /app/Main.java
import java.util.List;
import other.List;
import java.util.List;

class Main {}
//- /app/Other.java
package other;
public class List {}
"#,
        );
        let conflicts: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConflictingImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(conflicts, ["other.List", "java.util.List"], "{diags:?}");
    }

    /// 顶层类型和 import 同时冲突时，第一个 import 报"编译单元里已定义"，
    /// 后面的不同 import 报"单类型 import 已定义"（和 javac 一致）。
    #[test]
    fn top_level_type_and_duplicate_import_report_both_rules() {
        let diags = check(
            r#"
//- /app/Main.java
import java.util.List;
import other.List;
class List {}
//- /app/Other.java
package other;
public class List {}
"#,
        );
        let conflicts: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConflictingImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(conflicts, ["java.util.List", "other.List"], "{diags:?}");

        let messages: Vec<String> = check_messages(
            r#"
//- /app/Main.java
import java.util.List;
import other.List;
class List {}
//- /app/Other.java
package other;
public class List {}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::ConflictingImport)
        .map(|(_, message)| message)
        .collect();
        let unit = |name: &str| {
            [
                format!("`{name}` 已经在这个编译单元里定义过"),
                format!("`{name}` is already defined in this compilation unit"),
            ]
        };
        let single = |name: &str| {
            [
                format!("简单名相同的类型已由 `{name}` 的单类型 import 定义过"),
                format!(
                    "a type with the same simple name is already defined by the single-type-import of `{name}`"
                ),
            ]
        };
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(unit("List").contains(&messages[0]), "{messages:?}");
        assert!(single("List").contains(&messages[1]), "{messages:?}");
    }

    /// 合法的单类型 import：不同简单名、同包另一个文件里的同名类型、
    /// 本文件里嵌套的同名类型、导入本文件自己的顶层类型。
    #[test]
    fn accepts_legal_single_type_imports() {
        let diags = check(
            r#"
//- /app/Main.java
package p;
import java.util.List;
import java.util.Map;

class Main {
    java.util.List<String> names;
    Map<String, String> entries;

    static class List {}
}
//- /app/List.java
package p;
class List {}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::ConflictingImport),
            "{diags:?}"
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );

        let diags = check(
            r#"
//- /app/Self.java
package self;
import self.List;
class List {}
"#,
        );
        assert!(
            !diags.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::ConflictingImport | DiagnosticCode::UnresolvedImport
            )),
            "{diags:?}"
        );
    }

    #[test]
    fn reports_unused_locals_and_private_members() {
        let diags = check(
            r#"
class Main {
    private int used;
    private int unused;
    private void helper() {}
    private void dead() {}
    @Deprecated private int annotated;

    int f(int param) {
        int a = 1;
        int b = 2;
        helper();
        return used + a;
    }
}
"#,
        );
        let unused: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnusedLocal | DiagnosticCode::UnusedPrivateMember
                )
            })
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unused, ["unused", "dead", "b"]);
    }

    #[test]
    fn locals_in_lambda_arguments_are_not_reported_unused_when_retargeted() {
        let diags = check(
            r#"
import java.util.Collection;
import java.util.List;
import java.util.function.Function;

class Converters {
    static <T, E> List<E> toList(Collection<T> items, Function<T, E> mapper) {
        return null;
    }
}

class Box<T> {
    Box(T v) {}
}

class Detail {
    String name;
    void setName(String name) { this.name = name; }
}

class Main {
    void setDetails(List<Detail> details) {}
    void takeBoxes(List<Box<Number>> boxes) {}

    void f(List<String> items) {
        setDetails(Converters.toList(items, item -> {
            Detail detail = new Detail();
            detail.setName(item);
            return detail;
        }));
        // 第一遍返回 List<Box<Integer>> 不是 List<Box<Number>> 的子类型，会触发第二遍重推
        takeBoxes(Converters.toList(items, item -> {
            int used = item.length();
            int dead = used;
            return new Box<>(used);
        }));
    }
}
"#,
        );
        let unused: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnusedLocal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unused, ["dead"], "{diags:?}");
    }

    #[test]
    fn reports_unresolved_name() {
        let diags = check("class Main { int f() { return missing; } }");
        assert!(
            diags.contains(&(DiagnosticCode::UnresolvedName, "missing".to_owned())),
            "{diags:?}"
        );
    }

    fn unresolved(text: &str) -> Vec<String> {
        let diags = check(text).into_iter();
        diags
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedType
                )
            })
            .map(|(_, name)| name)
            .collect()
    }

    #[test]
    fn types_and_packages_are_not_values() {
        for (statement, name) in [
            ("Object x = String;", "String"),
            ("f(Main);", "Main"),
            ("f(Outer.Nested);", "Nested"),
            ("f(java.lang.String);", "String"),
            ("f(java.lang);", "lang"),
            ("if (o == String) { }", "String"),
            ("String = null;", "String"),
            ("for (Object x = String; ; ) { }", "String"),
            ("try (Object i = String) { }", "String"),
            ("Runnable r = () -> f(String);", "String"),
            ("Object x = switch (1) { default -> String; };", "String"),
        ] {
            let text = format!(
                "class Outer {{ static class Nested {{ }} }}
class Main {{ void f(Object o) {{ {statement} }} }}"
            );
            assert_eq!(unresolved(&text), [name], "{statement}");
        }
        assert_eq!(
            unresolved(
                "@interface An { String value(); }
@An(String) class Main { @An(value = Main) int f; }"
            ),
            ["String", "Main"]
        );
        // A variable with the name of a type, and a type where only its members are used
        assert_eq!(
            unresolved(
                "class Main { Object String; void f(Object o) { f(String); f(Main.class); f(java.lang.String.valueOf(1)); } }"
            ),
            [""; 0]
        );
    }

    /// The type that is not loaded may declare the variable.
    #[test]
    fn types_are_not_values_needs_known_supertypes() {
        for (classes, statement) in [
            ("class Outer extends Missing { static class Nested { } }", "f(Outer.Nested);"),
            ("class Outer implements Missing { static class Nested { } }", "f(Outer.Nested);"),
            (
                "class Base extends Missing { } class Outer extends Base { static class Nested { } }",
                "f(Outer.Nested);",
            ),
            (
                "class Outer extends Missing { static class Nested { static class Deep { } } }",
                "f(Outer.Nested.Deep);",
            ),
        ] {
            let text = format!("{classes}
class Main {{ void f(Object o) {{ {statement} }} }}");
            assert_eq!(unresolved(&text), ["Missing"], "{text}");
        }
        assert_eq!(
            unresolved("class Main extends Missing { void f(Object o) { f(String); } }"),
            ["Missing"]
        );
    }

    #[test]
    fn names_of_wrong_kind_need_known_static_imports() {
        for import in ["b.Limits.*", "b.Limits.String"] {
            let text = format!(
                "//- /a/Main.java\npackage a;\nimport static {import};\nimport static b.Api.Tag;\n@interface An {{ int value(); }}\n@An(String) class Main {{ Object a = String; Tag b; Object f(int Tag) {{ return Tag.class; }} }}\n//- /b/Limits.java\npackage b;\npublic class Limits extends Missing {{ public static int String() {{ return 0; }} }}\n//- /b/Api.java\npackage b;\npublic class Api {{ public static void Tag() {{ }} }}\n"
            );
            let names = unresolved(&text);
            let expected: &[&str] = if import.ends_with('*') {
                &[]
            } else {
                &["Tag", "Tag"]
            };
            assert_eq!(names, expected, "{import}");
        }
    }

    /// The class that Lombok generates, or completes, for a `@Builder` on a method.
    #[test]
    fn names_of_wrong_kind_need_known_lombok_members() {
        for text in [
            "class Main { @lombok.Builder(builderClassName = \"Options\") static int f(String s) { return 1; } static int Options; Class<?> g() { return Main.Options.class; } Class<?> h(int Options) { return Options.class; } }",
            "class Main { @lombok.Builder(builderClassName = \"Opts\") static int f(int org) { return org; } static class Opts { int getOrg() { return org; } } }\n//- /org/A.java\npackage org;\nclass A { }",
        ] {
            let text = format!("//- /Main.java\n{text}\n//- /lombok/Builder.java\npackage lombok;\npublic @interface Builder {{ String builderClassName() default \"\"; }}\n");
            assert_eq!(unresolved(&text), [""; 0], "{text}");
        }
    }

    #[test]
    fn names_of_wrong_kind_with_a_logger_or_a_generated_type() {
        let lombok = "//- /lombok/Builder.java\npackage lombok;\npublic @interface Builder { String builderClassName() default \"\"; }\n//- /lombok/extern/slf4j/Slf4j.java\npackage lombok.extern.slf4j;\npublic @interface Slf4j { }\n//- /b/Limits.java\npackage b;\npublic class Limits { public static void Options() { } }\n//- /b/Base.java\npackage b;\npublic class Base { @lombok.Builder(builderClassName = \"Options\") static int f(String s) { return 1; } }\n";
        let with =
            |main: &str| unresolved(&format!("//- /a/Main.java\npackage a;\n{main}\n{lombok}"));
        assert_eq!(
            with("import lombok.extern.slf4j.Slf4j;\n@Slf4j class Main { Object a = String; }"),
            ["String"]
        );
        assert_eq!(
            with("import static b.Limits.Options;\nclass Main { Options a; }"),
            ["Options"]
        );
        for text in [
            "import static b.Limits.Options;\nclass Main extends b.Base { Options a; }",
            "import static b.Limits.Options;\nimport b.Base.*;\nclass Main { Options a; }",
        ] {
            assert_eq!(with(text), [""; 0], "{text}");
        }
    }

    /// Every declaration starts like this: the syntax error or `not-a-statement` says enough.
    #[test]
    fn types_are_values_while_typing() {
        for statement in [
            "String",
            "String;",
            "java.util.List",
            "java.util.List;",
            "String.",
            "String x = String",
            "f(String",
            "f(String)",
            "return String",
            "List<",
            "List<List<Object>",
            "for (int i =",
            "Object[] a = { String }",
            "return new Object[] { String }",
            "return switch (1) { default -> String; }",
            "return switch (1) { default -> String };",
            "return switch (1) { case 1 -> String default -> 1; };",
            "Object a = o +",
            "Object a = o.",
            "o. // comment",
            "o.a.",
            "Object a = this.a.a.",
            "try (String { }",
            "try (java.util.List) { }",
            "for (int i = 0; i <",
            "o.",
            "f(o).",
            "if (String",
            "Object o2 = Main.class == String",
        ] {
            for next in [
                "",
                "return o;",
                "o.hashCode();",
                "this.hashCode();",
                "super.hashCode();",
                "new Main().hashCode();",
                "List<Object> x = null;",
                "List<List<Object>> x = null;",
            ] {
                let text = format!(
                    "import java.util.List;\nclass Main {{ Main a; Object f(Main o) {{ {statement}\n{next} }} }}"
                );
                let wrong_kind = check_messages(&text).into_iter().find(|(_, message)| {
                    message.starts_with("Expected a ") || message.starts_with("这里需要一个")
                });
                assert_eq!(wrong_kind, None, "{statement} before {next}");
            }
        }
    }

    #[test]
    fn variables_are_not_types() {
        for (expr, name) in [
            ("config.class", "config"),
            ("Main.config.class", "config"),
            ("o.class", "o"),
            ("config.this", "config"),
        ] {
            let text =
                format!("class Main {{ static Main config; void f(Object o) {{ f({expr}); }} }}");
            assert_eq!(unresolved(&text), [name], "{expr}");
        }
        for text in [
            // A type of that name exists, or may be inherited
            "class config { } class Main { Object config; void f(Object o) { f(config.class); } }",
            "class Main extends Missing { Object config; void f(Object o) { f(config.class); } }",
        ] {
            let names = unresolved(text);
            assert!(!names.contains(&"config".to_owned()), "{text}: {names:?}");
        }
    }

    #[test]
    fn statically_imported_members_are_not_types() {
        let with = |limits: &str, body: &str| {
            unresolved(&format!(
                "//- /a/Main.java
package a;

import static b.Limits.MAX;

class Main {{ {body} }}
//- /b/Limits.java
package b;

{limits}
"
            ))
        };
        let limits = "public class Limits { public static final int MAX = 1; }";
        assert_eq!(with(limits, "MAX size;"), ["MAX"]);
        assert_eq!(with(limits, "void f(MAX size) { }"), ["MAX"]);
        assert_eq!(with(limits, "void f() { MAX size = null; }"), ["MAX"]);
        // The start of a call, with or without a statement after it
        assert_eq!(
            with(
                limits,
                "void f(int size) { MAX
 size = 1; }"
            ),
            [""; 0]
        );
        assert_eq!(
            with(
                limits,
                "void f() { MAX
 Object size = null; }"
            ),
            [""; 0]
        );
        assert_eq!(with(limits, "void f() { new\n MAX(1); }"), [""; 0]);
        assert_eq!(with(limits, "void f() { new Main<\n MAX(1); }"), [""; 0]);
        // Without the end of the method before them, statements become members
        assert_eq!(
            with(limits, "void f() MAX(1); f(MAX, 2); f(MAX); }"),
            [""; 0]
        );
        assert_eq!(
            with(limits, "void f() { MAX // a\n Object size = null; }"),
            [""; 0]
        );
        assert_eq!(with(limits, "void f() { MAX size = ; }"), [""; 0]);
        for limits in [
            "public class Limits { public static final int MAX = 1; public static class MAX { } }",
            "public class Limits extends Missing { public static final int MAX = 1; }",
            "class Base extends Missing { } public class Limits extends Base { public static final int MAX = 1; }",
            "import lombok.Builder;
@Builder public class Limits { public static final int MAX = 1; }",
        ] {
            assert_eq!(with(limits, "MAX size;"), [""; 0], "{limits}");
        }
    }

    /// catch 可能在 try 体执行到一半时进来：blank final 在 try 里赋过值之后，catch 里再
    /// 赋值就是“可能已经被赋值”。只在一个分支里赋值、以及 finally 里的赋值不报。
    #[test]
    fn blank_final_assigned_in_try_and_catch() {
        let diags = check(
            r#"
class Main {
    static void mayThrow() throws Exception { }

    static class Repro {
        final int x;
        Repro() {
            try { x = 1; } catch (Exception e) { x = 2; }
        }
    }

    static class CleanCatchOnly {
        final int x;
        CleanCatchOnly() {
            try { mayThrow(); } catch (Exception e) { }
            x = 1;
        }
    }

    static class CleanFinally {
        final int x;
        CleanFinally() {
            try { } finally { x = 1; }
        }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["x"], "{diags:?}");
    }

    /// `default` 之后的模式标签和 null 标签永远匹配不到（javac: pattern.dominated）；
    /// 带守卫的模式也一样。常量标签在 default 之后是合法的，不报。
    #[test]
    fn pattern_after_default_is_dominated() {
        let diags = check(
            r#"
class Main {
    int f(Object o) {
        return switch (o) { default -> 0; case String s -> 1; };
    }
    int g(Object o) {
        switch (o) { default: break; case String s: break; }
        return 0;
    }
    int h(Object o) {
        return switch (o) { case null, default -> 0; case String s -> 1; };
    }
    int i(Object o, boolean b) {
        return switch (o) { default -> 0; case String s when b -> 1; };
    }
    int j(Object o) {
        switch (o) { default: break; case null: break; }
        return 0;
    }
}
"#,
        );
        let dominated: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DominatedCase)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            dominated,
            ["String s", "String s", "String s", "String s", "null"],
            "{diags:?}"
        );
    }

    /// #436：数组值不能赋给基本类型变量（javac: incompatible types: int[] cannot be
    /// converted to int），数组类型的变量、记录的可变参数访问器和普通数组也一样；
    /// 数组自己的类型、Object / Cloneable / Serializable 这些父类型照常可以赋值。
    #[test]
    fn rejects_array_to_primitive_assignment() {
        let diags = check(
            r#"
class Main {
    record R(int... xs) { }
    int a = new int[]{1};
    int b = new R(1).xs();
    void f(int[] xs, int[][] grid) {
        int c = xs;
        int d = grid[0];
        long e = new int[]{1};
        String s = new int[]{1};
        int[] ok1 = new int[]{1};
        Object ok2 = new int[]{1};
        Cloneable ok3 = new int[]{1};
        java.io.Serializable ok4 = new int[]{1};
        int ok5 = xs[0];
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "new int[]{1}",
                "new R(1).xs()",
                "xs",
                "grid[0]",
                "new int[]{1}",
                "new int[]{1}",
            ],
            "{diags:?}"
        );
    }

    /// JLS 15.26.2：`E1 op= E2` 的隐式转换目标是 `E1` 的类型。包装类只能把二元运算的结果
    /// 装箱回去，不能把更宽的基本类型收窄装箱（`Integer i; i += 1L;` javac 报
    /// incompatible types）；基本类型左边的隐式收窄不受影响。
    #[test]
    fn compound_assign_to_boxed_variable_rejects_wider_result() {
        let diags = check(
            r#"
class Main {
    void f() {
        Integer i = 1;
        i += 1L;
        i += 1.5;
        i &= 1L;
        Long l = 1L;
        l += 1.5;
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["1L", "1.5", "1L", "1.5"], "{diags:?}");
    }

    /// 包装类结果正好能装箱、以及基本类型左边的复合赋值，都照常通过。
    #[test]
    fn compound_assign_to_boxed_variable_accepts_assignable_result() {
        let diags = check(
            r#"
class Main {
    void f() {
        Integer i = 1;
        i += 1;
        Long l = 1L;
        l += 1;
        Double d = 1.0;
        d += 1;
        int x = 1;
        x += 1L;
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn inspections_report_suspicious_expressions() {
        let diags = check(
            r#"
class Main {
    private int count;
    boolean f(String a, String b, int n) {
        this.count = this.count;
        n = n;
        if (n == n) { return false; }
        return a == b;
    }
    boolean g(String a) { return a == null; }
}
"#,
        );
        let codes: Vec<DiagnosticCode> = diags.iter().map(|(code, _)| *code).collect();
        assert_eq!(
            codes,
            [
                DiagnosticCode::SelfAssignment,
                DiagnosticCode::SelfAssignment,
                DiagnosticCode::SelfComparison,
                DiagnosticCode::StringEquality,
            ],
            "{diags:?}"
        );
    }

    /// JLS 15.21.3：数组和引用类型都不能互相强制转换时，`==` / `!=` 要报错。
    /// 以前数组不是"简单类型"，这类比较直接放过，`Integer == int[]` 漏报。
    #[test]
    fn rejects_incomparable_array_reference_equality() {
        let diags = check(
            r#"
class Main {
    boolean f(Integer i, int[] p, String[] s, long[] l,
              Object[] oa, int[][] grid, long[][] other, String text) {
        boolean a = i == p;
        boolean b = p == i;
        boolean c = p == s;
        boolean d = p == l;
        boolean e = text == p;
        boolean g = oa == p;
        boolean h = grid == other;
        return a | b | c | d | e | g | h;
    }
}
"#,
        );
        let bad: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            bad,
            [
                "i == p",
                "p == i",
                "p == s",
                "p == l",
                "text == p",
                "oa == p",
                "grid == other",
            ],
            "{diags:?}"
        );
    }

    /// 数组和可以互相强制转换的引用类型比较保持干净（不误报）：Object / Cloneable /
    /// Serializable 是数组的父类型，元素可协变的数组、以及 null 都可以比较。
    #[test]
    fn keeps_comparable_array_reference_equality_clean() {
        let diags = check(
            r#"
//- /Main.java
import java.io.Serializable;
class Main {
    boolean f(Object o, int[] a, int[] b, Object[] oa, String[] sa,
              Cloneable c, Serializable ser) {
        boolean t1 = o == a;
        boolean t2 = a == o;
        boolean t3 = a == b;
        boolean t4 = oa == sa;
        boolean t5 = sa == o;
        boolean t6 = c == a;
        boolean t7 = ser == a;
        boolean t8 = null == a;
        boolean t9 = a == null;
        boolean t10 = null != a;
        return t1 | t2 | t3 | t4 | t5 | t6 | t7 | t8 | t9 | t10;
    }
}
//- /java/lang/Cloneable.java
package java.lang;
public interface Cloneable {}
//- /java/io/Serializable.java
package java.io;
public interface Serializable {}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .collect();
        assert!(bad.is_empty(), "{diags:?}");
    }

    /// 拿不准的操作数不报：类型变量、通配符、参数化 / 原生类型、元素类型未知的数组都不下
    /// 结论，避免在继承层次不可靠时误报（`<T extends Serializable>` 的 `t == p` javac 也接受）。
    #[test]
    fn keeps_uncertain_array_equality_operands_clean() {
        let diags = check(
            r#"
class Main {
    <T extends java.io.Serializable> boolean f(T t, T[] ts, java.util.List<String> list,
                                               java.util.List<?> wild, java.util.List raw,
                                               Missing[] marr, int[] p) {
        boolean a = t == p;
        boolean b = ts == p;
        boolean c = list == p;
        boolean d = wild == p;
        boolean e = raw == p;
        boolean g = marr == p;
        return a | b | c | d | e | g;
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .collect();
        assert!(bad.is_empty(), "{diags:?}");
    }

    /// 原来就会报的"无关类"比较（`String == Integer`、`Integer == Long`）不受这次改动影响。
    #[test]
    fn still_reports_unrelated_class_equality() {
        let diags = check(
            r#"
class Main {
    boolean f(String s, Integer i, Long l) {
        boolean a = s == i;
        boolean b = i == l;
        return a | b;
    }
}
"#,
        );
        let bad: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::BadOperand)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(bad, ["s == i", "i == l"], "{diags:?}");
    }

    #[test]
    fn flow_checks_are_skipped_on_broken_code() {
        let diags = check("class Main { int f() { return 1; int x = ; } }");
        let flow_codes = [
            DiagnosticCode::UnreachableCode,
            DiagnosticCode::MissingReturn,
        ];
        assert!(
            diags.iter().all(|(code, _)| !flow_codes.contains(code)),
            "{diags:?}"
        );
    }

    /// 静态导入的成员必须存在并且是静态的（字段、方法或成员类型），继承来的静态成员也
    /// 合法。按需导入没法逐个确认，不检查。
    #[test]
    fn static_import_of_missing_or_instance_member_is_reported() {
        let diags = check(
            r#"
//- /Main.java
import static p.Lib.missing;
import static p.Lib.instanceField;
import static p.Lib.instanceMethod;
import static p.Lib.CONST;
import static p.Lib.staticMethod;
import static p.Lib.Inner;
import static p.Lib.*;
import static p.Sub.inherited;
class Main { void f() { } }
//- /p/Lib.java
package p;
public class Lib {
    public static final int CONST = 1;
    public int instanceField;
    public static void staticMethod() {}
    public void instanceMethod() {}
    public static class Inner {}
    public static int inherited = 2;
}
//- /p/Sub.java
package p;
public class Sub extends Lib {}
"#,
        );
        let unresolved: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unresolved,
            [
                "p.Lib.missing",
                "p.Lib.instanceField",
                "p.Lib.instanceMethod"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn reports_reads_of_unassigned_locals() {
        let diags = check(
            r#"
class Main {
    int f(boolean b, int n) {
        int never;
        int later;
        int ok;
        int both;
        int oneBranch;
        int inLoop;
        int orReturn;
        int inTry;
        ok = 1;
        if (b) { both = 1; } else { both = 2; }
        if (b) { oneBranch = 1; }
        while (n > 0) { inLoop = n; n--; }
        if (b) { orReturn = 1; } else { return 0; }
        try { inTry = Integer.parseInt("1"); } catch (RuntimeException e) { e.toString(); }
        int sum = never + later + ok + both + oneBranch + inLoop + orReturn + inTry;
        later = later + 1;
        return sum + later;
    }
}
"#,
        );
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            uninit,
            ["never", "later", "oneBranch", "inLoop", "inTry"],
            "{diags:?}"
        );
    }

    #[test]
    fn definite_assignment_checks_captured_locals_at_creation() {
        let diags = check(
            r#"
class Main {
    interface F { int get(); }
    static class Base implements F {
        Base(int n) {}
        public int get() { return 0; }
    }

    static F badLambda() { int a; return () -> a; }
    static F badBranch(boolean flag) { int b; if (flag) b = 1; return () -> b; }
    static F badAnonymous() { int c; return new F() { public int get() { return c; } }; }
    static F badLocal() { int d; class L implements F { public int get() { return d; } } d = 1; return new L(); }
    static F badNested() { int e; return () -> new F() { public int get() { return e; } }.get(); }
    static int badAfter() { int f; F action = () -> f; return f; }

    static F goodLambda() { int x; x = 1; return () -> x; }
    static F goodBranch(boolean flag) { int x; if (flag) x=1; else x=2; return () -> x; }
    static F goodAnonymous() { int x; x=1; return new F() { public int get() { return x; } }; }
    static F goodLocal() { int x; x=1; class L implements F { public int get() { return x; } } return new L(); }
    static F goodShadow() { int x; return new F() { int x=1; public int get() { return x; } }; }
    static F goodCtorArgument() { int x; return new Base(x=1) { public int get(){return x;} }; }
    static F assignedInside() { int x; return () -> { x = 1; return x; }; }
}
"#,
        );
        let reads: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reads, ["a", "b", "c", "d", "e", "f", "f"], "{diags:?}");
    }

    #[test]
    fn definite_assignment_has_no_false_positives() {
        let diags = check(
            r#"
class Main {
    int f(boolean b, int n) {
        int viaSwitch;
        switch (n) {
            case 1: viaSwitch = 1; break;
            default: viaSwitch = 2;
        }
        int viaFinally;
        try { n++; } finally { viaFinally = 3; }
        int viaLoop;
        while (true) { viaLoop = 4; break; }
        int viaDo;
        do { viaDo = 5; } while (b);
        int viaThrow;
        if (b) { viaThrow = 6; } else { throw new RuntimeException(); }
        int inLambda;
        inLambda = 7;
        Runnable r = () -> { int copy = inLambda; };
        r.run();
        return viaSwitch + viaFinally + viaLoop + viaDo + viaThrow;
    }
}
"#,
        );
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::UninitializedVariable),
            "{diags:?}"
        );
    }

    /// 循环经普通 `break` 离开时，break 路径上的赋值状态也要参与循环之后的合并（#287）。
    #[test]
    fn loop_break_paths_keep_definite_assignment() {
        let diags = check(
            r#"
class Main {
    static boolean flag = true;
    static int n;

    void whileTrue() {
        int x;
        while (true) { if (flag) break; x = 1; }
        int y = x;
    }

    void doWhileTrue() {
        int x;
        do { if (flag) break; x = 1; } while (true);
        int y = x;
    }

    void forEver() {
        int x;
        for (;;) { if (flag) break; x = 1; }
        int y = x;
    }

    void whileFlag() {
        int x;
        while (flag) { x = 1; break; }
        int y = x;
    }

    void doContinue() {
        int x;
        do { if (flag) continue; x = 1; } while (flag);
        int y = x;
    }

    void doContinueInSwitch() {
        int x;
        do {
            switch (n) {
                case 1: continue;
                default: break;
            }
            x = 1;
        } while (flag);
        int y = x;
    }

    void clean() {
        int a;
        while (true) { a = 1; break; }
        int b = a;
        int c;
        lbl: while (true) { c = 1; if (flag) break lbl; }
        int d = c;
        int e;
        do { e = 1; if (flag) continue; } while (flag);
        int f = e;
        int g;
        while (true) {
            switch (n) { case 1: break; default: break; }
            g = 1;
            break;
        }
        int h = g;
    }
}
"#,
        );
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        // while / do-while / for / while(flag) / do-while 的 continue（含 switch 里的）各一处；其余都干净
        assert_eq!(uninit, ["x", "x", "x", "x", "x", "x"], "{diags:?}");
    }

    /// blank final：break 路径没赋值时构造器仍算没初始化；有一条 break 路径赋值过时，
    /// 循环之后的再次赋值是重复赋值（#287）。
    #[test]
    fn blank_finals_through_loop_breaks() {
        let diags = check(
            r#"
class Main {
    static class Ctor {
        final int f;
        Ctor(boolean c) { while (true) { if (c) break; f = 1; break; } }
    }

    static class CleanCtor {
        final int f;
        CleanCtor(boolean c) { while (true) { f = 1; break; } }
    }

    static class TwiceCtor {
        final int f;
        TwiceCtor(boolean c) { while (true) { if (c) { f = 1; break; } break; } f = 2; }
    }

    void localTwice(boolean c) {
        final int f;
        while (true) { if (c) { f = 1; break; } break; }
        f = 2;
    }
}
"#,
        );
        let uninit_fields: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
            .map(|(_, text)| text.as_str())
            .collect();
        // 只有 Ctor：break 路径跳过了 `f = 1`
        assert_eq!(uninit_fields.len(), 1, "{diags:?}");
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        // TwiceCtor 和 localTwice 的第二条路径上的 `f = 2`
        assert_eq!(assigns, ["f", "f"], "{diags:?}");
    }

    /// 断言可以被禁用，条件和消息里的赋值不能让局部变量在之后算作已赋值（#290）。
    /// 断言里的读取照常报，并且和 javac 一样，条件里报过之后后面的读取还会再报。
    #[test]
    fn assert_assignments_do_not_count_for_definite_assignment() {
        let diags = check(
            r#"
class Main {
    void condition() {
        int x;
        assert (x = 1) > 0;
        int y = x;
    }

    void message() {
        int m;
        assert false : (m = 1);
        int n = m;
    }

    void readInside() {
        int r;
        assert r > 0;
        int s = r;
    }

    void clean(int n) {
        int x;
        x = 0;
        assert x > 0 : "message";
        assert (x = n) > 0;
        int y = x;
        y = 1;
        System.out.println(y);
    }

    void unreachableMessage() {
        int t;
        assert true : t;
    }
}
"#,
        );
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        // 条件、消息之后的读取都还报；断言里的赋值不算数。`assert true : t` 的消息不可达
        assert_eq!(uninit, ["x", "m", "r", "r"], "{diags:?}");
    }

    /// `||` / `&&` 的右边和 `?:` 的分支都可能不执行：那里的赋值不算确定赋值。
    /// 左边一定执行；`if` 条件为 true / false 时的状态分别跟踪，
    /// 所以 `b && (x = 1) > 0` 的 then 分支里 `x` 仍然一定已赋值。
    #[test]
    fn short_circuit_assignments_are_maybe_executed() {
        let diags = check(
            r#"
class Main {
    static boolean flag = true;

    int repro() {
        int a;
        if (flag || (a = 1) > 0) { }
        int x = a;
        int b;
        if (flag && (b = 1) > 0) { }
        int y = b;
        int c;
        int z = flag ? (c = 1) : 2;
        int w = c;
        int d;
        int v = flag ? 2 : (d = 1);
        int u = d;
        return x + y + w + u + z + v;
    }

    int clean(boolean b) {
        int a;
        if ((a = 1) > 0 || b) { }
        int x = a;
        int c;
        if ((c = 1) > 0 && b) { }
        int y = c;
        int d;
        int z = b ? (d = 1) : (d = 2);
        int w = d;
        int e = 0;
        e = 3;
        int v = e;
        return x + y + w + v + z;
    }

    int conditions(boolean b) {
        int a;
        if (b && (a = 1) > 0) { int x = a; }
        int c;
        if (b || (c = 1) > 0) { } else { int y = c; }
        int d;
        while (b || (d = 1) > 0) { }
        int z = d;
        int e;
        do { } while (b || (e = 1) > 0);
        int w = e;
        return z + w;
    }

    int constants() {
        int a;
        if (true || (a = 1) > 0) { }
        int x = a;
        int b;
        if (false || (b = 1) > 0) { }
        int y = b;
        int c;
        int z = false ? (c = 1) : 2;
        int w = c;
        return x + y + w + z;
    }
}
"#,
        );
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uninit, ["a", "b", "c", "d", "a", "c"], "{diags:?}");
    }

    /// 循环条件和赋值分析用同一个常量求值：各种写法的常量条件都认得。
    #[test]
    fn constant_conditions_in_every_form() {
        let flow_errors = |text: &str| {
            let mut diags = check(text);
            diags.retain(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::MissingReturn
                        | DiagnosticCode::UnreachableCode
                        | DiagnosticCode::UninitializedVariable
                )
            });
            diags
        };
        for condition in [
            "010 == 8",
            "0x1p3 == 8",
            "1 < 2",
            "'a' + 1 == 98",
            "(boolean) true",
            "true ? true : false",
            "Main.ON",
            "\"a\" + 1 == \"a1\"",
            "TEXT == \"x\"",
            "local",
            "copy",
            "Shape.ON",
            "(true ? 1 : 1.0) / 2 == 0.5",
            "1.000000059604644775390626f == 0x1.000002p0f",
            "4611686293305294849L == 0x1.000002p62f",
            "a12 != 0",
            r#""\u005cn" == "\n""#,
            r"'\ud800' == '\ud800'",
        ] {
            // 每一层引用三次：结果要重用，不能每次重新展开
            let chain: String = (1..13)
                .map(|i| format!("final int a{i} = a{0} + a{0} + a{0};\n", i - 1))
                .collect();
            let text = |body: &str| {
                format!(
                    r#"
class Main {{
    static final boolean ON = true;
    static final String TEXT = """
        x""";
    int m() {{
        final boolean local = ON;
        final boolean copy = local && true;
        final int a0 = 1;
        {chain}
        interface Shape {{ boolean ON = true; }}
        {body}
    }}
}}
"#
                )
            };
            let loops = text(&format!("while ({condition}) {{ }}"));
            assert_eq!(flow_errors(&loops), [], "{condition}");
            let assigned = text(&format!("int x; if ({condition}) x = 1; return x;"));
            assert_eq!(flow_errors(&assigned), [], "{condition}");
        }
    }

    /// 看起来像常量、其实不是常量表达式的条件：循环能结束，赋值不一定执行。
    #[test]
    fn cyclic_constants_are_expanded_once() {
        let diags = check(
            r#"
class Main {
    static final int A = Main.B + Main.B + Main.B;
    static final int B = A + A + A;
    static final int C = Main.C + Main.C + Main.C;
    int m() {
        while (A != 0 && C != 0) {}
        return 1;
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::UnreachableCode),
            "{diags:?}"
        );
    }

    #[test]
    fn conditions_that_are_not_constant_expressions() {
        for condition in [
            "plain",
            "boxed",
            "late",
            "this.on",
            "trace",
            "through",
            "Main.class == Main.class",
            "1 / 0 == 0",
            "(Boolean) true",
            "(Object) \"a\" == \"a\"",
            "Color.RED == Color.RED",
            "called",
        ] {
            let text = format!(
                r#"
class Main {{
    enum Color {{ RED }}
    static boolean debug;
    final boolean on = true;
    final boolean trace = debug;
    final boolean through = this.on;
    static boolean f() {{ return true; }}
    int m() {{
        boolean plain = true;
        final Boolean boxed = true;
        final boolean late;
        late = true;
        final boolean called = f();
        int x;
        if ({condition}) x = 1;
        return x;
    }}
}}
"#
            );
            let uninit = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
                .count();
            assert_eq!(uninit, 1, "{condition}");
        }
    }

    /// switch 之后只有所有路径都赋值才算确定赋值：某个分支没赋值时要报。
    #[test]
    fn switch_paths_that_do_not_assign_are_reported() {
        let diags = check(
            r#"
class Main {
    void statement(int n) {
        int x;
        switch (n) { case 1: x = 1; break; case 2: break; default: x = 2; }
        int y = x;
    }

    void expression(int n) {
        int x;
        int r = switch (n) { case 1 -> { x = 1; yield 0; } default -> 0; };
        int y = x;
    }

    void arrowStatement(int n) {
        int x;
        switch (n) { case 1 -> x = 1; default -> { } }
        int y = x;
    }

    void missingDefault(int n) {
        int x;
        switch (n) { case 1: x = 1; break; }
        int y = x;
    }

    void blankFinal(int n) {
        final int f;
        switch (n) { case 1: f = 1; break; case 2: break; default: f = 2; }
        System.out.println(f);
    }

    static class Ctor {
        final int f;
        Ctor(int n) {
            switch (n) { case 1: f = 1; break; case 2: break; default: f = 2; }
        }
    }
}
"#,
        );
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UninitializedVariable | DiagnosticCode::UninitializedFinalField
                )
            })
            .map(|(_, text)| text.as_str())
            .collect();
        // 构造器那条的范围是方法体的 `}`
        assert_eq!(uninit, ["x", "x", "x", "x", "f", "}"], "{diags:?}");
    }

    /// 所有路径都赋值的 switch 不能误报：有 `default`、穷尽的 switch 表达式、贯穿、
    /// 以及所有分支都跳走的情形。
    #[test]
    fn switch_paths_that_assign_everywhere_are_clean() {
        let diags = check(
            r#"
class Main {
    int statement(int n) {
        int x;
        switch (n) { case 1: x = 1; break; default: x = 2; }
        return x;
    }

    int expression(int n) {
        int x;
        int r = switch (n) { case 1 -> { x = 1; yield 0; } default -> { x = 2; yield 1; } };
        return x + r;
    }

    int fallthrough(int n) {
        int x;
        switch (n) { case 1: case 2: x = 1; break; default: x = 2; }
        return x;
    }

    int fallthroughIntoDefault(int n) {
        int x;
        switch (n) { case 1: x = 1; default: x = 2; }
        return x;
    }

    int returningCases(int n) {
        int x;
        switch (n) { case 1: x = 1; return x; default: throw new RuntimeException(); }
    }

    static class Ctor {
        final int f;
        Ctor(int n) {
            switch (n) { case 1: f = 1; break; default: f = 2; }
        }
    }
}
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UninitializedVariable | DiagnosticCode::UninitializedFinalField
                )
            })
            .collect();
        assert!(relevant.is_empty(), "{diags:?}");
    }

    /// blank final 的重复赋值按所有路径的并集判断：只要有一条路径赋值过，再赋值就报。
    #[test]
    fn repeated_assignment_to_blank_finals_after_switch() {
        let diags = check(
            r#"
class Main {
    void somePathAssigns(int n) {
        final int f;
        switch (n) { case 1: f = 1; break; case 2: break; default: f = 2; }
        f = 3;
    }

    void noPathAssigns(int n) {
        final int f;
        switch (n) { case 1: break; default: break; }
        f = 1;
        System.out.println(f);
    }

    void arrowSomePathAssigns(int n) {
        final int f;
        int r = switch (n) { case 1 -> { f = 1; yield 0; } default -> 0; };
        f = 2;
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["f", "f"], "{diags:?}");
    }

    #[test]
    fn reports_unhandled_checked_exceptions() {
        let diags = check(
            r#"
import java.io.IOException;

class Main {
    void read() throws IOException { throw new IOException(); }

    void declared() throws IOException { read(); }
    void wider() throws Exception { read(); }
    void caught() {
        try { read(); } catch (IOException e) { e.toString(); }
    }
    void unchecked() { throw new RuntimeException(); }
    void inLambda() { Runnable r = () -> { read(); }; r.run(); }

    void missing() { read(); }
    void wrongCatch() {
        try { read(); } catch (RuntimeException e) { e.toString(); }
    }
    void thrown() { throw new IOException("x"); }
    void inCatch() {
        try { unchecked(); } catch (RuntimeException e) { read(); }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unhandled,
            // 第一条在 lambda 里：`Runnable.run()` 不声明任何受检异常
            ["read", "read", "read", "IOException", "read"],
            "{diags:?}"
        );
    }

    /// #299：隐式默认构造器调用父类构造器时，父类声明的受检异常也要在 `new` 处检查。
    #[test]
    fn default_constructor_inherits_checked_exceptions() {
        let diags = check(
            r#"
class E1 extends Exception {}
class B { B() throws E1 {} }
class D extends B {}
class Use { void u() { new D(); } }
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["D"], "{diags:?}");
    }

    #[test]
    fn default_constructor_inherited_checked_exceptions_handled() {
        let diags = check(
            r#"
class E1 extends Exception {}
class B { B() throws E1 {} }
class D extends B { D() throws E1 {} }
class Plain {}
class Sub extends Plain {}
class Use {
    void caught() { try { new D(); } catch (E1 e) { } }
    void declared() throws E1 { new D(); }
    void plain() { new Sub(); }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert!(unhandled.is_empty(), "{diags:?}");
    }

    /// 没有声明构造器的类链：每一层默认构造器都继承上一层抛出的受检异常。
    #[test]
    fn default_constructor_inherits_checked_exceptions_through_chain() {
        let diags = check(
            r#"
class E1 extends Exception {}
class B { B() throws E1 {} }
class C extends B {}
class D extends C {}
class Use {
    void c() { new C(); }
    void d() { new D(); }
    void caught() { try { new D(); } catch (E1 e) { } }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["C", "D"], "{diags:?}");
    }

    #[test]
    fn checked_exceptions_in_initializer_blocks() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}

    static void thrower() throws E1 {}
    static <T extends Exception> void generic(T t) throws T { throw t; }

    static { thrower(); }
    static { if (System.nanoTime() > 0) throw new E1(); }
    static { try { thrower(); } catch (Exception e) { if (System.nanoTime() > 0) throw e; } }

    static { try { thrower(); } catch (E1 e) { } }
    static { if (System.nanoTime() > 0) throw new IllegalStateException(); }
    static { generic(new IllegalStateException()); }

    class Instance {
        Instance() throws E1 {}
        { if (System.nanoTime() > 0) throw new E1(); }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        // 静态初始化不能声明 throws；实例初始化块由执行它的构造器决定
        assert_eq!(unhandled, ["thrower", "E1", "e"], "{diags:?}");
    }

    /// #298：字段初值、实例初始化块和匿名类字段初值抛出的受检异常也要处理。
    #[test]
    fn checked_exceptions_in_field_and_instance_initializers() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    int x = f();
    { int y = f(); }
    void m() { Object o = new Object() { int z = f(); }; }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["f", "f", "f"], "{diags:?}");
    }

    /// 静态字段初值和静态初始化块一样不能声明 throws（接口的字段隐含静态）。
    #[test]
    fn checked_exceptions_in_static_field_initializers() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    static int x = f();
    static { int y = f(); }
    static Object anon = new Object() { int z = f(); };
    static int caught;
    static { try { caught = f(); } catch (E1 e) { } }

    interface Fields {
        int z = Main.f();
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["f", "f", "f", "f"], "{diags:?}");
    }

    /// 字段初值和实例初始化块要每个会执行它们的构造器都声明；`this(...)` 转调的构造器
    /// 不执行它们，它自己的异常在那个调用点检查。
    #[test]
    fn initializer_exceptions_need_every_running_constructor_to_declare_them() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    int x = f();
    Main() throws E1 {}
    Main(int n) {}
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["f"], "{diags:?}");
    }

    #[test]
    fn delegating_constructor_reports_at_the_call_not_the_initializer() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    int x = f();
    Main() throws E1 {}
    Main(int n) { this(); }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["this()"], "{diags:?}");
    }

    /// 构造器 / 创建表达式所在的方法声明了异常、或者初始化块自己捕获了，就不报。
    #[test]
    fn handled_initializer_exceptions() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    int declared = f();
    { int alsoDeclared = f(); }
    Object outer = new Object() { int z = f(); };
    Main() throws E1 {}
    Main(int n) throws E1 { this(); }

    int caught;
    { try { caught = f(); } catch (E1 e) { } }

    void anonymousThrows() throws E1 { Object o = new Object() { int z = f(); }; }
    void anonymousCaught() {
        try { Object o = new Object() { int z = f(); }; } catch (E1 e) { }
    }
}
"#,
        );
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::UnhandledException),
            "{diags:?}"
        );
    }

    /// 局部类、成员类的字段初值看它们自己的构造器，不看外层方法的 `throws`。
    #[test]
    fn initializer_exceptions_use_the_enclosing_class_constructors() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static int f() throws E1 { return 1; }

    int x = f();
    class Inner { int y = f(); }
    Main() throws E1 { }

    void local() throws E1 {
        class Declared {
            int z = f();
            Declared() throws E1 { }
        }
        class Default {
            int z = f();
        }
        new Declared();
        new Default();
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["f", "f"], "{diags:?}");
    }

    /// 隐式 `super()` 调用的无参构造器声明的受检异常也要处理：它在构造器体之前执行，
    /// 体里的 try / catch 接不住，只有构造器的 `throws` 有用。
    #[test]
    fn implicit_super_constructor_throws_must_be_declared() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}

    static class B {
        B() throws E1 { if (System.nanoTime() > 0) throw new E1(); }
    }

    static class Repro extends B {
        Repro() { }
    }

    static class Declared extends B {
        Declared() throws E1 { }
    }

    static class Wider extends B {
        Wider() throws Exception { }
    }

    static class ExplicitHandled extends B {
        ExplicitHandled() throws E1 { super(); }
    }

    static class NoChecked extends Object {
        NoChecked() { }
    }

    static class TryInBody extends B {
        TryInBody() { try { } catch (E1 e) { } }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["Repro", "TryInBody"], "{diags:?}");
        // 声明了隐式 super() 抛出的异常时，throws 不算多余
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::RedundantThrows),
            "{diags:?}"
        );
    }

    /// 异常沿着构造器链传递：每一层隐式 `super()` 都看它直接父类选中的构造器。
    /// `this(...)` 委托的构造器没有隐式 `super()`，由被委托的那个负责。
    #[test]
    fn implicit_super_constructor_throws_through_chains() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}

    static class A { A() throws E1 {} }
    static class B extends A { B() throws E1 {} }
    static class C extends B { C() throws E1 {} }
    static class Deep extends C { Deep() { } }

    static class Varargs { Varargs(int... xs) throws E1 {} }
    static class UsesVarargs extends Varargs { UsesVarargs() { } }

    static class Delegates extends A {
        Delegates() { this(1); }
        Delegates(int x) { }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["Deep", "UsesVarargs", "Delegates"], "{diags:?}");
    }

    /// 拿不准的情形不报：父类构造器不可访问（javac 报访问错误）、无参重载有歧义、
    /// 抛出类型是泛型父类的类型变量（要代换类型实参才能算）。
    #[test]
    fn implicit_super_constructor_throws_are_conservative() {
        let diags = check(
            r#"
class E1 extends Exception {}

class PrivateSuper { private PrivateSuper() throws E1 {} }
class UsesPrivate extends PrivateSuper { UsesPrivate() { } }

class Ambiguous {
    Ambiguous() throws E1 {}
    Ambiguous(int... xs) throws E1 {}
}
class UsesAmbiguous extends Ambiguous { UsesAmbiguous() { } }

class Generic<T extends Exception> { Generic() throws T {} }
class UsesGeneric extends Generic<E1> { UsesGeneric() { } }
"#,
        );
        let unhandled: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .collect();
        assert!(unhandled.is_empty(), "{diags:?}");
    }

    #[test]
    fn throw_of_call_and_cast_uses_the_static_type() {
        let diags = check(
            r#"
import java.io.IOException;

class Main {
    static IOException io() { return new IOException(); }
    static RuntimeException rt() { return new IllegalStateException(); }
    static <X extends Throwable> X generic() { return null; }

    void call() { throw io(); }
    void cast(Throwable t) { throw (IOException) t; }
    void declared() throws IOException { throw io(); }
    void unchecked(Throwable t) { throw rt(); }
    void inferred() { throw generic(); }
    void never() {
        try { throw rt(); } catch (IOException e) { e.toString(); }
    }
}
"#,
        );
        let flagged: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnhandledException | DiagnosticCode::ExceptionNeverThrown
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            flagged,
            [
                (DiagnosticCode::UnhandledException, "io()"),
                (DiagnosticCode::UnhandledException, "(IOException) t"),
                (DiagnosticCode::ExceptionNeverThrown, "IOException"),
            ],
            "{diags:?}"
        );
    }

    /// 数组和接口类型需要 `java.lang.Cloneable` / `java.io.Serializable`，minicore 里没有。
    fn check_with_array_supertypes(text: &str) -> Vec<(DiagnosticCode, String)> {
        check_fixture(fixture(&format!(
            r#"
//- /main/Main.java
{text}
//- /src/java/lang/Cloneable.java
package java.lang;
public interface Cloneable {{}}
//- /src/java/io/Serializable.java
package java.io;
public interface Serializable {{}}
"#
        )))
    }

    /// 确定不可能成立的强制转换（JLS §5.5，#273）：基本类型数组转引用数组、不兼容的参数化
    /// 类型、有界类型变量转成和上界无关的类型。javac 全部拒绝。
    #[test]
    fn impossible_casts_are_rejected() {
        let diags = check_with_array_supertypes(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main<T extends Number, U extends Number> {
    void f(T t, U u, T[] ts, int[] ints, List<Object> objects) {
        Object[] a = (Object[]) ints;
        Integer[] b = (Integer[]) new int[0];
        long[] c = (long[]) new int[0];
        List<Integer> d = (List<Integer>) new ArrayList<String>();
        List<Integer> e = (List<Integer>) objects;
        String g = (String) t;
        Runnable h = (Runnable) ints;
        String[] i = (String[]) ts;
        int[] j = (int[]) "s";
        U k = (U) 1;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "ints",
                "new int[0]",
                "new int[0]",
                "new ArrayList<String>()",
                "objects",
                "t",
                "ints",
                "ts",
                "\"s\"",
                "1"
            ],
            "{diags:?}"
        );
    }

    /// #594：sealed 接口允许的子类型是穷举的。工作区里和它无关的类不能作为强制转换 /
    /// `instanceof` 的目标（javac: incompatible types）；允许的子类型仍然可以。允许集里有
    /// non-sealed 子类型时后代不穷举，不下结论。层次结构来自 class 文件时也一样
    /// （`permits` 参与判断）。
    #[test]
    fn sealed_interface_rejects_unrelated_conversions() {
        let diags = check(
            r#"
sealed interface Shape permits Circle {}
final class Circle implements Shape {}

sealed interface Open permits Mid {}
non-sealed interface Mid extends Open {}
final class Impl implements Mid {}

class App {}

class Main {
    void f(Shape shape1, Shape shape2, Shape shape3, Open open) {
        App a = (App) shape1;
        boolean b = shape2 instanceof App;
        Circle c = (Circle) shape3;
        App d = (App) open;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["shape1", "shape2"], "{diags:?}");
    }

    /// 向下转换到带通配符的参数化子类型合法：子类投影到父类后的类型实参是通配符，和源类型的
    /// 类型实参不可证明不同。投影后有一对具体类型实参不同才报。
    #[test]
    fn downcasts_to_wildcard_parameterized_subtypes() {
        let diags = check(
            r#"
interface Base<K, V> { }
interface Sorted<K, V> extends Base<K, V> { }
class Impl<E> implements Base<E, E> { }

class Main {
    void f(Base<Object, Object> m, Base<String, String> s, Iterable<? extends String> it) {
        Object a = (Sorted<?, ?>) m;
        Object b = (Sorted<Object, ?>) m;
        Object c = (Sorted<String, String>) s;
        Object d = (Impl<?>) s;
        Object e = (Impl<String>) s;
        boolean g = m instanceof Sorted<?, ?>;
        Object h = (Sorted<Integer, String>) s;
        Object i = (Impl<Integer>) s;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["s", "s"], "{diags:?}");
    }

    /// 可能成立的强制转换不报（JLS §5.5）：数组转 `Object` / `Cloneable` / `Serializable`、
    /// 兼容的参数化类型、通配符、原始类型、无界类型变量、以及上界相关的有界类型变量。
    #[test]
    fn possible_casts_are_accepted() {
        let diags = check_with_array_supertypes(
            r#"
import java.util.ArrayList;
import java.util.List;

abstract class AbstractList<E> { }
class TreeList extends AbstractList { }

class Main<T, U extends Number> {
    @SuppressWarnings("unchecked")
    void f(T t, U u, ArrayList<String> strings, List raw, List<? extends Number> numbers, int[] ints, TreeList treeList) {
        List<String> rawChain = (List<String>) treeList;
        Object a = (Object) ints;
        Cloneable b = (Cloneable) ints;
        java.io.Serializable c = (java.io.Serializable) ints;
        List<String> d = (List<String>) strings;
        List<?> e = (List<?>) strings;
        List f = (List) strings;
        List<String> g = (List<String>) raw;
        List<Integer> h = (List<Integer>) raw;
        List<Integer> i = (List<Integer>) numbers;
        String j = (String) t;
        Object k = (Object) t;
        Integer l = (Integer) u;
        Comparable<?> m = (Comparable<?>) u;
        Runnable n = (Runnable) u;
        Object[] o = (Object[]) new String[0];
        String[] p = (String[]) new Object[0];
        Comparable[] q = (Comparable[]) new Number[0];
        Object r = (Object) 1;
        Number s = (Number) 1;
        int[] v = (int[]) (Object) ints;
        Integer w = (Integer) 1;
    }
}

class Recursive<T extends Comparable<T>> {
    void f(T t) {
        String a = (String) t;
        Comparable<String> b = (Comparable<String>) t;
        Comparable<T> c = (Comparable<T>) t;
        Number d = (Number) t;
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert!(mismatches.is_empty(), "{diags:?}");
    }

    /// 泛型方法的 `throws X` 要代入本次调用的类型实参（#300）：`Main.<E1>f()` 抛的是 E1。
    /// 不写类型实参时 X 推断为 RuntimeException（JLS §18.4），不算受检异常；显式写
    /// RuntimeException 也一样。
    #[test]
    fn generic_throws_substitutes_type_arguments() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static <X extends Throwable> void f() throws X { throw (X) new E1(); }

    void repro() { Main.<E1>f(); }
    void inferred() { Main.f(); }
    void runtime() { Main.<RuntimeException>f(); }
    void caught() {
        try { Main.<E1>f(); } catch (E1 e) { }
    }
    void declared() throws E1 { Main.<E1>f(); }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["f"], "{diags:?}");
    }

    /// 由实参推出的类型实参也要代换进 `throws`：`g(new E1())` 抛出 E1。
    #[test]
    fn generic_throws_substitutes_inferred_type_arguments() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static <X extends Throwable> void g(X x) throws X { throw x; }

    void fromArg() { g(new E1()); }
    void caught() {
        try { g(new E1()); } catch (E1 e) { }
    }
}
"#,
        );
        let unhandled: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnhandledException)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unhandled, ["g"], "{diags:?}");
    }

    /// 同一个 try 里，后面的 catch 参数是前面某个 catch 参数的子类型时，javac 报
    /// `except.already.caught`；运行时异常也一样。多 catch 按备选分别判断。
    #[test]
    fn catches_after_a_catch_that_already_handles_them() {
        let diags = check(
            r#"
class Main {
    static class E1 extends Exception {}
    static class E2 extends E1 {}
    static class U1 extends RuntimeException {}
    static class U2 extends U1 {}

    void thrower() throws E1 {}
    void uncheckedThrower() throws U1 {}

    void repro() {
        try { thrower(); } catch (Exception e) { } catch (E1 e2) { }
    }
    void uncheckedSuper() {
        try { } catch (Exception e) { } catch (RuntimeException e2) { }
    }
    void uncheckedSub() {
        try { } catch (RuntimeException e) { } catch (IllegalStateException e2) { }
    }
    void multi() {
        try { thrower(); uncheckedThrower(); } catch (E1 | U1 e) { } catch (E2 e2) { }
    }
    void multiAlternative() {
        try { thrower(); uncheckedThrower(); } catch (E1 e) { } catch (E2 | U2 e2) { }
    }
    void clean() {
        try { thrower(); } catch (E2 e) { } catch (E1 e2) { } catch (Exception e3) { }
        try { } catch (RuntimeException e) { } catch (Exception e2) { }
        try { thrower(); uncheckedThrower(); } catch (E1 | U1 e) { } catch (Error e2) { }
    }
}
"#,
        );
        let caught: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnreachableCatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            caught,
            [
                "E1",
                "RuntimeException",
                "IllegalStateException",
                "E2",
                "E2"
            ],
            "{diags:?}"
        );
    }

    /// `catch` 形参不是 `Throwable` 的子类型时 javac 报 `cannot be converted to Throwable`，
    /// 错误定位在类型上；`String`、`Object` 都要报，子类照旧接受。
    #[test]
    fn catch_parameter_that_is_not_throwable_is_reported() {
        let diags = check(
            r#"
class Main {
    void bad() {
        try { } catch (String s) { }
        try { } catch (Object o) { }
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["String", "Object"], "{diags:?}");
    }

    /// 多重 catch 逐个备选判断：不兼容的那个备选单独报出来，错误定位在该备选的类型上，
    /// 其它备选和最小上界照旧参与成员查找。
    #[test]
    fn catch_union_alternative_that_is_not_throwable_is_reported() {
        let diags = check(
            r#"
class Main {
    void one() {
        try { } catch (RuntimeException | String e) { }
    }
    void both() {
        try { } catch (String | Integer e) { }
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["String", "String", "Integer"], "{diags:?}");
    }

    /// `Throwable` 子类、合法的多重 catch、解析不了的类型都不能误报：类型未知 / 含类型参数 /
    /// 层次结构不可靠时一律放过；catch 形参不能是类型变量（javac: unexpected type）。
    #[test]
    fn catch_parameter_throwable_subtypes_are_accepted() {
        let diags = check(
            r#"
class Main {
    void io() throws java.io.IOException { }
    <T extends Throwable> void bounded() {
        try { } catch (T e) { }
    }
    void ok() {
        try { } catch (Exception e) { }
        try { io(); } catch (java.io.IOException e) { }
        try { io(); } catch (RuntimeException | java.io.IOException e) { }
        try { } catch (UnknownCatch e) { }
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["T"], "{diags:?}");
    }

    #[test]
    fn reads_of_blank_finals_before_assignment() {
        let diags = check(
            r#"
class Main {
    static class Init {
        private final int a;
        private final int c = a + 1;
        Init() { a = 1; }
    }

    static class Block {
        private final int a;
        { System.out.println(this.a); }
        Block() { a = 1; }
    }

    static class Ctor {
        private final int a;
        private final int b;

        Ctor(Ctor other) {
            b = a + other.b;
            a = 2;
            System.out.println(a + b);
        }

        Ctor() {
            this(null);
            System.out.println(a);
        }
    }

    static class Static {
        static final int S;
        static {
            System.out.println(S);
            S = 1;
        }
    }
}
"#,
        );
        let reads: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        // 字段初值、实例初始化块（`this.a`）、构造器、静态初始化块；`other.b` 和 `this(...)` 之后的不算
        assert_eq!(reads, ["a", "a", "a", "S"], "{diags:?}");
    }

    #[test]
    fn blank_final_reads_in_initialization_captures() {
        let diags = check(
            r#"
class LambdaBefore {
    final int before;
    LambdaBefore() {
        Runnable r = () -> { int v = before; };
        before = 1;
    }
}
class LambdaThisBefore {
    final int thisBefore;
    LambdaThisBefore() {
        Runnable r = () -> { int v = this.thisBefore; };
        thisBefore = 1;
    }
}
class LambdaAfter {
    final int after;
    LambdaAfter() {
        after = 1;
        Runnable r = () -> { int v = after; };
    }
}
class FieldLambda {
    final int fieldBefore;
    Runnable r = () -> { int v = fieldBefore; };
    FieldLambda() { fieldBefore = 1; }
}
class StaticLambda {
    static final int STATIC_BEFORE;
    static Runnable r = () -> { int v = STATIC_BEFORE; };
    static { STATIC_BEFORE = 1; }
}
class AnonymousBefore {
    final int anonBefore;
    AnonymousBefore() {
        Object o = new Object() { int v = anonBefore; };
        anonBefore = 1;
    }
}
class AnonymousAfter {
    final int anonAfter;
    AnonymousAfter() {
        anonAfter = 1;
        Object o = new Object() { int v = anonAfter; };
    }
}
class LocalClass {
    final int localField;
    LocalClass() {
        class Local { int v = localField; }
        Local l = new Local();
        localField = 1;
    }
}
class AnonymousMethod {
    final int methodField;
    AnonymousMethod() {
        Runnable r = new Runnable() {
            public void run() { int v = methodField; }
        };
        methodField = 1;
    }
}
class QualifiedOther {
    final int otherField;
    QualifiedOther(QualifiedOther other) {
        Runnable r = () -> { int v = other.otherField; };
        otherField = 1;
    }
}
"#,
        );
        let mut reads: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        reads.sort_unstable();
        assert_eq!(
            reads,
            [
                "STATIC_BEFORE",
                "anonBefore",
                "before",
                "fieldBefore",
                "thisBefore"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn repeated_assignment_to_blank_finals() {
        let diags = check(
            r#"
class Main {
    void local() { final int f; f = 1; f = 2; }

    void legalBranches(boolean b) {
        final int f;
        if (b) f = 1; else f = 2;
        System.out.println(f);
    }

    void legalReturn(boolean b) {
        final int f;
        if (b) { f = 1; return; }
        f = 2;
        System.out.println(f);
    }

    static class Ctor {
        final int f;
        Ctor() { f = 1; f = 2; }
    }

    static class InitThenCtor {
        final int f;
        InitThenCtor() { f = 1; }
        { f = 2; }
    }

    static class EveryCtor {
        final int f;
        EveryCtor(boolean b) { if (b) f = 1; else f = 2; }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["f", "f", "f"], "{diags:?}");
    }

    #[test]
    fn blank_finals_in_loops() {
        let diags = check(
            r#"
class Main {
    void repeated(boolean b) { final int f; while (b) { f = 1; } }
    void repeatedDo(boolean b) { final int f; do { f = 1; } while (b); }
    void returnsInLoop(boolean b) { final int f; while (b) { if (b) { f = 1; return; } } f = 2; System.out.println(f); }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["f", "f"], "{diags:?}");
    }

    /// 断言里的赋值不算数（#290）：之后重复赋值照报，只靠断言赋值的构造器仍算没初始化；
    /// 消息只在条件为假时求值并抛出，之后的状态按“断言没执行”算。
    #[test]
    fn assert_assignments_do_not_count_for_blank_finals() {
        let diags = check(
            r#"
class Main {
    static class Ctor {
        final int f;
        Ctor() {
            assert (f = 1) > 0;
            f = 2;
        }
    }

    static class OnlyAssert {
        final int g;
        OnlyAssert() {
            assert (g = 1) > 0;
        }
    }

    static class Message {
        final int h;
        Message() {
            assert false : (h = 1);
            h = 2;
        }
    }

    static class AssignedThenMessage {
        final int i;
        AssignedThenMessage() {
            i = 1;
            assert false : (i = 2);
        }
    }

    static class ConstantTrueMessage {
        final int j;
        ConstantTrueMessage() {
            j = 1;
            assert true : (j = 2);
        }
    }

    static class Clean {
        final int k;
        Clean() {
            k = 1;
            assert k > 0 : "message";
        }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        // 条件里的赋值之后可能已经赋值（f = 2 重复）；消息里的赋值之后状态按没执行算
        // （h = 2 合法），但消息本身在已赋值时也查（i = 2 重复）
        assert_eq!(assigns, ["f", "i"], "{diags:?}");
        let uninitialized: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
            .map(|(_, text)| text.as_str())
            .collect();
        // 只有断言赋值的构造器：范围落在构造器块的 `}`
        assert_eq!(uninitialized, ["}"], "{diags:?}");
    }

    /// blank final 的确定赋值和重复赋值也要按短路语义：右边可能不执行。
    #[test]
    fn short_circuit_assignments_in_blank_finals() {
        let diags = check(
            r#"
class Main {
    static class UnassignedAfterOr {
        final int f;
        UnassignedAfterOr(boolean b) {
            if (b || (f = 1) > 0) { }
        }
    }

    static class AssignedOnLeft {
        final int f;
        AssignedOnLeft(boolean b) {
            if ((f = 1) > 0 || b) { }
        }
    }

    static class AssignedInBothBranches {
        final int f;
        AssignedInBothBranches(boolean b) {
            int y = b ? (f = 1) : (f = 2);
        }
    }

    void twiceAfterOr(boolean b) {
        final int f;
        if (b || (f = 1) > 0) { }
        f = 2;
    }

    void twiceAfterConditional(boolean b) {
        final int f;
        int y = b ? (f = 1) : 2;
        f = 2;
    }

    void readAfterOr(boolean b) {
        final int f;
        if (b || (f = 1) > 0) { }
        System.out.println(f);
    }
}
"#,
        );
        let uninit_fields: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uninit_fields, ["}"], "{diags:?}");
        let uninit: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uninit, ["f"], "{diags:?}");
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["f", "f"], "{diags:?}");
    }

    /// 数组的 `length` 是隐含的 final 成员：赋值、复合赋值、自增、自减都报
    /// `AssignToFinal`，范围落在 `length` 上，文案和 javac 的
    /// `cannot assign a value to final variable length` 对应。
    #[test]
    fn array_length_writes_are_reported() {
        let text = r#"
class Main {
    void assign() { int[] a = new int[1]; a.length = 3; }
    void compound() { int[] a = new int[1]; a.length += 1; }
    void increment() { int[] a = new int[1]; a.length++; }
    void decrement() { int[] a = new int[1]; --a.length; }
}
"#;
        // 四种写各报一条，诊断范围正好是 `length` 这个名字
        let checked = check(text);
        let assigns: Vec<&str> = checked
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["length", "length", "length", "length"]);

        // 文案双语（界面语言默认中文，测试接受两种）
        let zh = "不能给 final 变量 `length` 赋值";
        let en = "Cannot assign a value to final variable `length`";
        let messages: Vec<String> = check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, message)| message)
            .collect();
        assert_eq!(messages.len(), 4, "{messages:?}");
        for message in &messages {
            assert!(
                message == zh || message == en,
                "unexpected message: {message}"
            );
        }
    }

    /// 只读 `a.length` 和写数组元素 `a[0] = 1` 都不是给 final 赋值，不能误报。
    #[test]
    fn array_length_reads_and_element_writes_are_clean() {
        let diags = check(
            r#"
class Main {
    void f() {
        int[] a = new int[2];
        int n = a.length;
        System.out.println(n);
        a[0] = 1;
        a[0] += n;
        a[0]++;
    }
}
"#,
        );
        let assigns: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .collect();
        assert!(assigns.is_empty(), "{diags:?}");
    }

    #[test]
    fn final_pattern_variable_assignments_are_reported() {
        let diags = check(
            r#"
class Main {
    void plain(Object o) {
        if (o instanceof final String s) { s = "a"; }
    }
    void compound(Object o) {
        if (o instanceof final String s) { s += "b"; }
    }
    void increment(Object o) {
        if (o instanceof final Integer n) { n++; }
    }
    void decrement(Object o) {
        if (o instanceof final Integer n) { --n; }
    }
    void switchCase(Object o) {
        switch (o) {
            case final String s -> s = "a";
            default -> {}
        }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        // 赋值、+=、++、--、switch case 都算给 final 模式变量赋值，范围落在变量名上
        assert_eq!(assigns, ["s", "s", "n", "n", "s"], "{diags:?}");
    }

    #[test]
    fn non_final_pattern_variable_and_final_local() {
        let diags = check(
            r#"
class Main {
    void nonFinalInstanceof(Object o) {
        if (o instanceof String s) { s = "a"; }
    }
    void nonFinalSwitch(Object o) {
        switch (o) {
            case String s -> s = "a";
            default -> {}
        }
    }
    void finalLocal() {
        final String t = "a";
        t = "b";
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        // 非 final 模式变量可以赋值；final 局部变量依旧要报
        assert_eq!(assigns, ["t"], "{diags:?}");
    }

    /// `this(...)` 委托之后 blank final 已经（由被委托的构造器）赋过值，再赋值就是重复；
    /// `super(...)` 和普通赋值不受影响。
    #[test]
    fn blank_final_assigned_after_this_delegation() {
        let diags = check(
            r#"
class Main {
    static class Repro {
        final int x;
        Repro() { this(1); x = 2; }
        Repro(int n) { x = n; }
    }

    static class SecondAssignment {
        final int x;
        SecondAssignment(int n, int m) { this(n); x = m; }
        SecondAssignment(int n) { x = n; }
    }

    static class CleanDirect {
        final int x;
        CleanDirect(int n) { x = n; }
    }

    static class CleanDelegated {
        final int x;
        CleanDelegated() { this(1); }
        CleanDelegated(int n) { x = n; }
    }

    static class Base {
        Base() {}
    }

    static class CleanSuper extends Base {
        final int x;
        CleanSuper() { super(); x = 1; }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["x", "x"], "{diags:?}");
    }

    #[test]
    fn unchecked_conversions_calls_and_casts() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main<E> {
    List<String> conversions(List raw) {
        List<String> a = raw;
        List<?> ok = raw;
        raw.add("x");
        raw.size();
        a.add("y");
        return ok.isEmpty() ? new ArrayList() : a;
    }

    <T> T casts(Object o, List<String> strings, E e) {
        List<String> a = (List<String>) o;
        List<?> b = (List<?>) o;
        ArrayList<String> c = (ArrayList<String>) strings;
        E d = (E) e;
        System.out.println(a + "" + b + c + d);
        return (T) o;
    }

    @SuppressWarnings("unchecked")
    void quiet(List raw) {
        raw.add("x");
    }
}
"#,
        );
        let unchecked: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::Unchecked)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unchecked, ["raw", "add", "List<String>", "T"], "{diags:?}");
    }

    #[test]
    fn unchecked_explicit_lambda_parameter_types() {
        let diags = check(
            r#"
import java.util.List;
interface Consume<T> { void accept(T value); }
interface Both<T, U> { void accept(T first, U second); }
class Main {
    static void take(List<String> v) {}
    void explicit() {
        Consume<List> first = (List raw) -> {
            raw.add("x");
            List<String> copy = raw;
            take(raw);
        };
        Both<List, List<String>> second = (List raw, List<String> typed) -> {
            typed = raw;
            raw.add("y");
        };
        Consume<List<String>> typed = (List<String> values) -> values.add("safe");
        Consume<List<?>> wildcard = (List<?> values) -> { List<?> same = values; values.size(); };
        Consume<List> rawSafe = (List values) -> { List<?> same = values; values.size(); };
        Consume<? super List> ground = (List raw) -> raw.add("ground");
        Consume<List> implicit = raw -> raw.add("implicit");
        Consume<List> inferred = (var raw) -> raw.add("var");
        @SuppressWarnings("unchecked") Consume<List> suppressed = (List raw) -> raw.add("suppressed");
    }
    @SuppressWarnings("unchecked")
    void methodSuppressed() {
        Consume<List> suppressed = (List raw) -> { raw.add("x"); List<String> copy=raw; };
    }
    void parameterSuppression() {
        Consume<List> p = (@SuppressWarnings("unchecked") List raw) -> raw.add("param");
    }
    void nested() {
        Consume<List> c = (List raw) -> {
            Runnable nested = () -> raw.add("nested");
        };
    }
}
"#,
        );
        let warnings: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::Unchecked)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            warnings,
            ["add", "raw", "take", "raw", "raw", "add", "add", "add", "add"],
            "{diags:?}"
        );
    }

    #[test]
    fn unchecked_var_with_explicit_initializer_type() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;
class Main {
    static void inspect(Object object, List rawArg) {
        var raw = new ArrayList();
        raw.add("x");
        List<String> typed = raw;
        var castRaw = (List) object;
        castRaw.add("y");
        List<String> castTyped = castRaw;
        var typedLocal = new ArrayList<String>();
        typedLocal = raw;
        var typedCast = (List<String>) object;
        typedCast = castRaw;
        var diamond = new ArrayList<>();
        diamond.add("z");
        var safe = new ArrayList<String>();
        safe.add("z");
        List<?> wildcard = raw;
        raw.size();
        var escape = (List<?>) object;
        escape.size();
        var anonymous = new ArrayList() {};
        var inferred = rawArg;
        var shadow = new ArrayList<String>();
        shadow.clear();
    }
    @SuppressWarnings("unchecked")
    void quiet() {
        var raw = new ArrayList();
        raw.add("x");
    }
}
"#,
        );
        let unchecked: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::Unchecked)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unchecked,
            [
                "add",
                "raw",
                "add",
                "castRaw",
                "raw",
                "List<String>",
                "castRaw"
            ],
            "{diags:?}"
        );
    }

    /// #276：`instanceof` / 强制转换的测试类型是参数化类型时，不变位置上的类型实参确定
    /// 对不上要报（`List<String>` 不能转成 `List<Integer>`）。通配符、原始类型和相容的
    /// 实参照旧接受；普通引用类型的不兼容也照旧报。
    #[test]
    fn instanceof_rejects_incompatible_type_arguments() {
        let diags = check(
            r#"
import java.util.List;

class Main {
    void f(List<String> strings, List<Integer> integers) {
        boolean a = strings instanceof List<Integer>;
        boolean b = strings instanceof List<String>;
        boolean c = strings instanceof List<?>;
        boolean d = strings instanceof List;
        boolean e = integers instanceof List<? extends Number>;
        boolean g = "s" instanceof Integer;
        System.out.println("" + a + b + c + d + e + g);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["strings", "\"s\""], "{diags:?}");
    }

    /// #596：没有类型模式的 `instanceof` 后面也需要可具体化的类型。`Object` 到
    /// `List<String>` 在运行时检查不了类型实参（javac: cannot be safely cast）；原始类型、
    /// 全是无界通配符、选择子本身就是测试类型的子类型时照旧接受。
    #[test]
    fn instanceof_requires_a_reifiable_test_type() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main {
    void f(Object obj, List<String> strings) {
        boolean a = obj instanceof List<String>;
        boolean b = obj instanceof List<?>;
        boolean c = obj instanceof List;
        boolean d = obj instanceof List<String>[];
        boolean e = obj instanceof List<? extends Object>;
        boolean g = obj instanceof List<? extends String>;
        boolean h = strings instanceof List<String>;
        boolean i = strings instanceof ArrayList<String>;
        System.out.println("" + a + b + c + d + e + g + h + i);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["List<String>", "List<String>[]", "List<? extends String>"],
            "{diags:?}"
        );
    }

    /// #276：`x instanceof T`（T 是类型变量）报在类型上，但操作数本身就是 T（或 T 的
    /// 子类型变量）时 javac 是接受的；上界 `Number` 和 `Object` 作为测试类型也合法。
    #[test]
    fn instanceof_rejects_a_type_variable_tested_type() {
        let diags = check(
            r#"
class Main<T extends Number> {
    boolean f(T t, Object o) {
        boolean a = t instanceof T;
        boolean b = t instanceof Object;
        boolean c = t instanceof Number;
        boolean d = o instanceof T;
        return a || b || c || d;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["T"], "{diags:?}");
    }

    /// #319：类型模式（`o instanceof List<String> l`）也要检查选择子的类型。模式里
    /// 不允许未经检查的转换：`Object`（或原始类型、无界通配符）到带具体类型实参的
    /// 模式类型是错误；全是通配符 / 原始类型，或者选择子的类型已经更具体时照旧接受。
    #[test]
    fn instanceof_pattern_rejects_unsafe_casts() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main {
    void f(Object obj, List<String> strings, List<?> wild) {
        boolean a = obj instanceof List<String> l;
        boolean b = strings instanceof List<Integer> l;
        boolean c = obj instanceof ArrayList<String> l;
        boolean d = obj instanceof List<? extends String> l;
        boolean e = wild instanceof ArrayList<String> l;
        System.out.println("" + a + b + c + d + e);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["obj", "strings", "obj", "obj", "wild"],
            "{diags:?}"
        );
    }

    /// #319：安全的模式转换不能误报：全是无界通配符、原始类型、选择子就是模式类型、
    /// 选择子类型比模式类型更具体（`List<String> -> ArrayList<String>`）。
    #[test]
    fn instanceof_pattern_accepts_safe_casts() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

class Main {
    void f(Object o, List<String> strings, Map<String, Integer> map) {
        boolean a = o instanceof List<?> l;
        boolean b = o instanceof List l;
        boolean c = strings instanceof List<String> l;
        boolean d = o instanceof String s;
        boolean e = strings instanceof ArrayList<String> l;
        boolean f = map instanceof HashMap<String, Integer> l;
        boolean g = strings instanceof List<? extends CharSequence> l;
        boolean h = o instanceof ArrayList<?> l;
        boolean i = o instanceof List<? extends Object> l;
        System.out.println("" + a + b + c + d + e + f + g + h + i);
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// #319：模式里未经检查的转换文案是双语的，并且带上两边的类型。
    #[test]
    fn instanceof_pattern_unchecked_messages() {
        let messages: Vec<String> = check_messages(
            r#"
import java.util.List;

class Main {
    boolean f(Object o) {
        return o instanceof List<String> l;
    }
}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let message = &messages[0];
        assert!(
            message == "`Object` 不能安全地转换成 `List<String>`：模式里不允许未经检查的转换"
                || message
                    == "`Object` cannot be safely cast to `List<String>`: unchecked conversion is not allowed in a pattern",
            "unexpected message: {message}"
        );
    }

    #[test]
    fn unresolved_qualified_type_names() {
        let diags = check(
            r#"
import java.util.Map;

class Main {
    static class Inner {}

    java.util.Missing a;
    Main.Nope b;
    Map.Entry<String, String> ok1;
    Main.Inner ok2;
    java.util.List<String> ok3;
    no.such.Thing ok4;
}
"#,
        );
        let unresolved: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unresolved, ["Missing", "Nope", "such"], "{diags:?}");
    }

    /// 构造器访问检查：private 构造器在其他类里、包外 protected 构造器（普通 `new`，
    /// 不是声明匿名类）都要报；同包、匿名子类、public、外层类里的嵌套类不报。
    #[test]
    fn constructor_access_is_checked() {
        let errors = errors_in_all_files(
            r#"
//- /app/a/S.java
package app.a;

public class S {
    protected S() { }
    protected static class N { }
    protected class I { }
}
//- /app/a/Same.java
package app.a;

class Same {
    void ok(S s) {
        new S();
        new S.N();
        s.new I();
    }
}
//- /app/b/C.java
package app.b;

import app.a.S;

public class C extends S {
    void bad() {
        new S();
        new N();
        new I();
    }

    void ok() {
        new S() { };
        new N() { };
        new I() { };
        new C();
    }
}
//- /app/b/D.java
package app.b;

import app.a.S;

public class D {
    void okAnonymous() { new S() { }; }
}
//- /Q.java
class A {
    private A() { }

    static class Nested {
        A a = new A();
    }
}

class B {
    A a = new A();
}
"#,
        );
        let inaccessible: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            inaccessible,
            [
                ("/app/b/C.java", "S"),
                ("/app/b/C.java", "N"),
                ("/app/b/C.java", "I"),
                ("/Q.java", "A"),
            ],
            "{errors:#?}"
        );
        assert!(
            errors
                .iter()
                .all(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember),
            "{errors:#?}"
        );
    }

    /// 构造器访问错误的文案是双语的，范围落在类名上。
    #[test]
    fn constructor_access_messages() {
        let messages: Vec<String> = check_messages(
            r#"
class A {
    private A() { }
}

class B {
    A a = new A();
}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let message = &messages[0];
        assert!(
            message == "`A()` 是 `A` 的私有构造器，这里不能访问"
                || message == "`A()` has private access in `A`",
            "unexpected message: {message}"
        );
    }

    /// #593：选中包私有的构造器时不能只看个数，`new P(1)` 不能落到包私有的 `P(int)` 上；
    /// `super(...)` 选中的构造器也要检查访问。同包、public 重载仍然合法。
    #[test]
    fn package_private_constructors_are_checked_across_packages() {
        let errors = errors_in_all_files(
            r#"
//- /api/P.java
package api;

public class P {
    P(int x) { }
    public P(String s) { }
}
//- /api/Base.java
package api;

public abstract class Base {
    Base(int x) { }
}
//- /app/UseNew.java
package app;

import api.P;

public class UseNew {
    void bad() {
        P p = new P(1);
    }

    void ok() {
        P p = new P("s");
    }
}
//- /app/Sub.java
package app;

import api.Base;

public class Sub extends Base {
    public Sub() { super(1); }
}
//- /api/SamePackage.java
package api;

class SamePackage {
    void ok() {
        P p = new P(1);
        new Base(1) { };
    }
}
"#,
        );
        let inaccessible: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            inaccessible,
            [("/app/UseNew.java", "P"), ("/app/Sub.java", "super"),],
            "{errors:#?}"
        );
        assert!(
            errors
                .iter()
                .all(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember),
            "{errors:#?}"
        );
    }

    /// An unqualified call to a static-imported method participates in overload resolution
    /// like a qualified call (JLS 15.12.2.1): when an accessible overload exists, an
    /// inaccessible one (a package-private method of another package) does not take part.
    /// javac picks the public varargs overload here; the analyzer picked the package-private
    /// fixed-arity one instead and reported `inaccessible-member` on code that compiles.
    /// The same call with a class-name qualifier already resolved fine.
    #[test]
    fn static_imported_inaccessible_overload_is_skipped_when_an_accessible_one_exists() {
        let errors = errors_in_all_files(
            r#"
//- /b/Use.java
package b;

import static a.Handles.drop;

class Use {
    void f(Object t, Class<?> c) {
        Object r1 = drop(t, 0, c);
        Object r2 = a.Handles.drop(t, 0, c);
    }
}
//- /a/Handles.java
package a;

public class Handles {
    public static Object drop(Object target, int pos, Class<?>... types) { return null; }
    static Object drop(Object target, int pos, Class<?> type) { return null; }
}
"#,
        );
        assert_eq!(
            errors,
            [] as [(String, DiagnosticCode, String); 0],
            "{errors:#?}"
        );
    }

    /// A single-static import is outside every class body. It must name at
    /// least one accessible static member; a subclass declared later in the
    /// compilation unit cannot grant protected or private access to the import.
    #[test]
    fn static_imports_require_accessible_members_in_import_context() {
        let mut fixture = String::from(
            r#"
//- /api/Base.java
package api;
public class Base {
    public static int pubF;
    protected static int protF;
    static int pkgF;
    private static int privF;
    public static void pubM() {}
    protected static void protM() {}
    static void pkgM() {}
    private static void privM() {}
    public static class PubT {}
    protected static class ProtT {}
    static class PkgT {}
    private static class PrivT {}
    private static int mixed;
    public static void mixed() {}
    public static int mixed2;
    private static void mixed2() {}
    public static void overload(int x) {}
    private static void overload(String x) {}
}
//- /api/SameSub.java
package api;
public class SameSub extends Base {}
//- /outside/Sub.java
package outside;
public class Sub extends api.Base {}
//- /api/ReturnSub.java
package api;
public class ReturnSub extends outside.Sub {}
//- /api/I.java
package api;
public interface I { int shared=1; class Shared {} static void onlyInterface() {} }
//- /api/J.java
package api;
public interface J { int shared=2; class Shared {} }
//- /api/Mix.java
package api;
public class Mix implements I,J {}
//- /api/Hidden.java
package api;
class Hidden { public static int inherited; public static void inheritedM() {} public static class InheritedT {} }
//- /api/PublicFacade.java
package api;
public class PublicFacade extends Hidden {}
//- /api/Hides.java
package api;
public class Hides extends Base { private static int pubF; }
"#,
        );
        let mut expected = FxHashSet::default();
        let mut n = 0;
        for (package, qualifier, members, valid) in [
            (
                "api",
                "api.Base",
                &[
                    "pubF", "pubM", "PubT", "protF", "protM", "ProtT", "pkgF", "pkgM", "PkgT",
                ][..],
                true,
            ),
            ("api", "api.Base", &["privF", "privM", "PrivT"][..], false),
            (
                "client",
                "api.Base",
                &[
                    "protF", "protM", "ProtT", "pkgF", "pkgM", "PkgT", "privF", "privM", "PrivT",
                ][..],
                false,
            ),
            (
                "client",
                "api.Base",
                &["pubF", "pubM", "PubT", "mixed", "mixed2", "overload", "*"][..],
                true,
            ),
            ("api", "api.SameSub", &["pkgF", "pkgM", "PkgT"][..], true),
            ("api", "outside.Sub", &["protF", "protM", "ProtT"][..], true),
            ("api", "outside.Sub", &["pkgF", "pkgM", "PkgT"][..], false),
            ("api", "api.ReturnSub", &["pkgF", "pkgM", "PkgT"][..], false),
            ("client", "api.Mix", &["shared", "Shared"][..], true),
            ("client", "api.Mix", &["onlyInterface"][..], false),
            ("client", "api.I", &["onlyInterface"][..], true),
            (
                "client",
                "api.PublicFacade",
                &["inherited", "inheritedM", "InheritedT"][..],
                true,
            ),
            ("client", "api.Hides", &["pubF"][..], false),
        ] {
            for member in members {
                let name = format!("Use{n}");
                let path = format!("/{package}/{name}.java");
                fixture.push_str(&format!("//- {path}\npackage {package};\nimport static {qualifier}.{member};\nclass {name} {{}}\n"));
                if !valid {
                    expected.insert(path);
                }
                n += 1;
            }
        }
        fixture.push_str("//- /client/Subclass.java\npackage client;\nimport static api.Base.protF;\nclass Subclass extends api.Base {}\n//- /api/SelfImport.java\npackage api;\nimport static api.SelfImport.hidden;\nclass SelfImport { private static int hidden; }\n");
        expected.insert("/client/Subclass.java".to_owned());
        expected.insert("/api/SelfImport.java".to_owned());
        let errors = errors_in_all_files(&fixture);
        let actual: FxHashSet<_> = errors.iter().map(|(path, _, _)| path.clone()).collect();
        assert_eq!(actual, expected, "{errors:#?}");
        assert!(
            errors.iter().all(|(_, code, _)| matches!(
                code,
                DiagnosticCode::UnresolvedImport | DiagnosticCode::InaccessibleMember
            )),
            "{errors:#?}"
        );
    }

    /// Without an accessible overload the resolution still lands on the inaccessible
    /// static-imported method, and the access check must keep reporting it.
    #[test]
    fn static_imported_inaccessible_method_is_still_reported_without_accessible_overloads() {
        let errors = errors_in_all_files(
            r#"
//- /b/Use.java
package b;

import static a.Handles.drop;

class Use {
    void f(Object t, Class<?> c) {
        Object r1 = drop(t, 0, c);
    }
}
//- /a/Handles.java
package a;

public class Handles {
    static Object drop(Object target, int pos, Class<?>... types) { return null; }
    static Object drop(Object target, int pos, Class<?> type) { return null; }
}
"#,
        );
        let inaccessible: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            inaccessible,
            [("/b/Use.java", "a.Handles.drop"), ("/b/Use.java", "drop")],
            "{errors:#?}"
        );
        assert!(
            errors
                .iter()
                .all(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember),
            "{errors:#?}"
        );
    }

    /// #593：成员选择的接收者类型也必须可访问：`Factory.make()` 返回包私有的 `Hidden` 时，
    /// 选 `.h()` 和继承来的 `.toString()` 都要报；同包调用和显式强转（已另报类型不可访问）不重复。
    #[test]
    fn member_access_on_inaccessible_receiver_type_is_rejected() {
        let errors = errors_in_all_files(
            r#"
//- /api/Hidden.java
package api;

class Hidden {
    public String h() { return "h"; }
}
//- /api/Factory.java
package api;

public class Factory {
    public static Hidden make() { return null; }
}
//- /app/UseDeclared.java
package app;

import api.Factory;

public class UseDeclared {
    String m() { return Factory.make().h(); }
}
//- /app/UseObject.java
package app;

import api.Factory;

public class UseObject {
    String m() { return Factory.make().toString(); }
}
//- /app/Cast.java
package app;

public class Cast {
    String m() { return ((api.Hidden) null).h(); }
}
//- /api/SamePackage.java
package api;

class SamePackage {
    String m() { return Factory.make().h(); }
}
"#,
        );
        let inaccessible: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            inaccessible,
            [
                ("/app/UseDeclared.java", "h"),
                ("/app/UseObject.java", "toString"),
                ("/app/Cast.java", "Hidden"),
            ],
            "{errors:#?}"
        );
        assert!(
            errors
                .iter()
                .all(|(_, code, _)| *code == DiagnosticCode::InaccessibleMember),
            "{errors:#?}"
        );
    }

    #[test]
    fn final_local_case_labels_use_constant_values() {
        let diags = check(
            r#"
class CA { void f(int x) { final int A=97; switch(x) { case A: break; case 97: break; } } }
class CB { void f(String x) { final String A="a"; switch(x) { case A: break; case "a": break; } } }
class CC { void f(int x) { final int A=1; final int B=A+1; switch(x) { case B: break; case 2: break; } } }
class CD { void f(int x) { final var A=97; switch(x) { case A: break; case 97: break; } } }
class CE { void f(int x) { final int A=1; final int B=A; switch(x) { case A: break; case B: break; } } }
class CF { void f(int x) { final int A=97; switch(x) { case A: break; case 98: break; } } }
class CG { void f(String x) { final String A="a"; switch(x) { case A: break; case "b": break; } } }
class CH { void f(int x) { int A=97; switch(x) { case A: break; case 97: break; } } }
class CI { void f(int x) { final Integer A=97; switch(x) { case A: break; case 97: break; } } }
class CJ { int get() { return 1; } void f(int x) { final int A=get(); switch(x) { case A: break; case 1: break; } } }
class CK { void f(int x) { final int A; A=1; switch(x) { case A: break; case 1: break; } } }
class CL { int get() { return 1; } void f(int x) { final int A=get(); final int B=A+1; switch(x) { case B: break; case 2: break; } } }
class CM { static final int V=1; void f(CM self, int x) { final int A=self.V; switch(x) { case A: break; case 1: break; } } }
class CN { final int V=1; void f(int x) { final int A=this.V; switch(x) { case A: break; case 1: break; } } }
class CO { static final int V=1; void f(int x) { final int A=CO.V; switch(x) { case A: break; case 1: break; } } }
class CP { final int V=1; void f(int x) { final int A=V; switch(x) { case A: break; case 1: break; } } }
class CQ { void f(int x) { final int A=java.lang.Integer.MAX_VALUE; switch(x) { case A: break; case 2147483647: break; } } }
"#,
        );
        let duplicates: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            duplicates,
            ["97", r#""a""#, "2", "97", "B", "1", "1", "2147483647"],
            "{diags:?}"
        );
        let nonconstants: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NonConstantCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(nonconstants.len(), 7, "{diags:?}");
    }

    #[test]
    fn local_constant_dependency_graph_respects_evaluator_depth_limit() {
        let mut src =
            String::from("class Main { int get(){return 1;} void f(int x) { final int A0=1;");
        for i in 1..=8 {
            src.push_str(&format!("final int A{i}=A{}+A{};", i - 1, i - 1));
        }
        src.push_str("switch(x){case A8: break; case 256: break;} final int B0=get();");
        for i in 1..=8 {
            src.push_str(&format!("final int B{i}=B{}+B{};", i - 1, i - 1));
        }
        src.push_str(
            "switch(x){case B8: break; case 1: break;} final int C0=1; final int D0=get();",
        );
        for i in 1..=30 {
            src.push_str(&format!(
                "final int C{i}=C{}+C{}; final int D{i}=D{}+D{};",
                i - 1,
                i - 1,
                i - 1,
                i - 1
            ));
        }
        src.push_str("switch(x){case C30: break; case 1073741824: break;} switch(x){case D30: break; case 1: break;}}}");
        let diags = check(&src);
        // The existing evaluator proves the shallow chains; deeper chains
        // return Unknown, which must not be mistaken for Never or guessed.
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
                .count(),
            1,
            "{diags:?}"
        );
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::NonConstantCaseLabel)
                .count(),
            1,
            "{diags:?}"
        );
    }

    /// #595：`static final` 只是必要条件；只有真正的常量变量（class 文件带 `ConstantValue`，
    /// 或源码初始化式能求值）才能当 switch 标签和注解值。枚举常量和能求值的字段仍然合法。
    #[test]
    fn non_constant_fields_are_not_case_labels_or_annotation_values() {
        let errors = errors_in_all_files(
            r#"
//- /api/Consts.java
package api;

public class Consts {
    public static final int NOT_INT = Integer.parseInt("5");
    public static final String NOT_STR = String.valueOf(3);
    public static final Integer BOXED = Integer.valueOf(3);
    public static final int GOOD = 1 + 2;
}
//- /api/Mode.java
package api;

public enum Mode { ON }
//- /api/IntAnno.java
package api;

public @interface IntAnno { int value(); }
//- /app/AnnoValue.java
package app;

import api.Consts;
import api.IntAnno;

@IntAnno(Consts.NOT_INT)
public class AnnoValue { }
//- /app/CaseBoxed.java
package app;

import api.Consts;

public class CaseBoxed {
    static String f(int x) {
        return switch (x) {
            case Consts.BOXED -> "x";
            default -> "o";
        };
    }
}
//- /app/CaseInt.java
package app;

import api.Consts;

public class CaseInt {
    static String f(int x) {
        return switch (x) {
            case Consts.NOT_INT -> "x";
            default -> "o";
        };
    }
}
//- /app/CaseStr.java
package app;

import api.Consts;

public class CaseStr {
    static String f(String x) {
        return switch (x) {
            case Consts.NOT_STR -> "x";
            default -> "o";
        };
    }
}
//- /app/OkUse.java
package app;

import api.Consts;
import api.IntAnno;
import api.Mode;

@IntAnno(Consts.GOOD)
public class OkUse {
    static String f(int x, Mode mode) {
        return switch (x) {
            case Consts.GOOD -> switch (mode) {
                case ON -> "on";
            };
            default -> "other";
        };
    }
}
"#,
        );
        let found: Vec<(&str, DiagnosticCode, &str)> = errors
            .iter()
            .filter(|(_, code, _)| {
                matches!(
                    code,
                    DiagnosticCode::NonConstantCaseLabel | DiagnosticCode::InvalidAnnotation
                )
            })
            .map(|(path, code, text)| (path.as_str(), *code, text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "/app/AnnoValue.java",
                    DiagnosticCode::InvalidAnnotation,
                    "Consts.NOT_INT"
                ),
                (
                    "/app/CaseBoxed.java",
                    DiagnosticCode::NonConstantCaseLabel,
                    "Consts.BOXED"
                ),
                (
                    "/app/CaseInt.java",
                    DiagnosticCode::NonConstantCaseLabel,
                    "Consts.NOT_INT"
                ),
                (
                    "/app/CaseStr.java",
                    DiagnosticCode::NonConstantCaseLabel,
                    "Consts.NOT_STR"
                ),
            ],
            "{errors:#?}"
        );
    }

    /// #468：`val` 局部变量要有能推断类型的初值：无初值、`null`、lambda 都报，
    /// 带强转的 `null` / lambda、条件表达式、for-each 等合法写法不报。
    #[test]
    fn lombok_val_requires_inferable_initializer() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/val.java
package lombok;
public @interface val {}
//- /app/V.java
package app;
import lombok.val;
class V {
    void a() { val /*@noinit*/x; }
    void b() { val /*@null*/z = null; }
    void c() { val /*@paren*/p = (() -> {}); }
    void d() { val /*@lambda*/f = () -> {}; }
    void ok(String s) {
        val a = s;
        val b = (String) null;
        val c = (Runnable) () -> {};
        val d = true ? 1 : 2;
        for (val item : java.util.List.of(s)) {
            item.length();
        }
    }
}
"#,
        );
        let invalid: Vec<&str> = errors
            .iter()
            .filter(|(path, code, _)| {
                path == "/app/V.java" && *code == DiagnosticCode::InvalidLombok
            })
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["x", "z", "p", "f"], "{errors:#?}");
    }

    /// #468：`val` 的报错文案是双语的。
    #[test]
    fn lombok_val_messages_are_bilingual() {
        let messages: Vec<String> = check_messages(
            r#"
//- /app/V.java
package app;
class V {
    void a() { lombok.val x; }
}
//- /lombok/val.java
package lombok;
public @interface val {}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::InvalidLombok)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        let message = &messages[0];
        assert!(
            message == "局部变量上的 `val` 需要初始化表达式"
                || message == "'val' on a local variable requires an initializer expression",
            "unexpected message: {message}"
        );
    }

    /// #469：Lombok 生成的构造器按注解里配置的访问级别参与 `new` 的访问检查。
    #[test]
    fn lombok_generated_constructor_access_is_checked() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/AccessLevel.java
package lombok;
public enum AccessLevel { PUBLIC, MODULE, PROTECTED, PACKAGE, PRIVATE, NONE }
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor { String staticName() default ""; AccessLevel access() default AccessLevel.PUBLIC; }
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor { String staticName() default ""; AccessLevel access() default AccessLevel.PUBLIC; }
//- /lombok/NoArgsConstructor.java
package lombok;
public @interface NoArgsConstructor { AccessLevel access() default AccessLevel.PUBLIC; }
//- /app/Point.java
package app;
import lombok.AccessLevel;
import lombok.AllArgsConstructor;
import lombok.RequiredArgsConstructor;
import lombok.NoArgsConstructor;
@AllArgsConstructor(access = AccessLevel.PRIVATE)
class Point {
    private int x;
    private int y;
}
@RequiredArgsConstructor(staticName = "of")
class Req {
    private final int x;
}
@NoArgsConstructor(access = AccessLevel.PRIVATE)
class No {
    private int x;
}
@AllArgsConstructor
class Pub {
    private int x;
}
//- /app/Use.java
package app;
class Use {
    Point a() { return new /*@private_all*/Point(1, 2); }
    Req b() { return new /*@private_static*/Req(1); }
    No c() { return new /*@private_no*/No(); }
    Pub d() { return new Pub(1); }
}
"#,
        );
        let inaccessible: Vec<&str> = errors
            .iter()
            .filter(|(path, code, _)| {
                path == "/app/Use.java" && *code == DiagnosticCode::InaccessibleMember
            })
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(inaccessible, ["Point", "Req", "No"], "{errors:#?}");
    }

    /// `@UtilityClass` 的外层不全是静态的（或在方法体里）时 Lombok 只报错，类不会变成 final，能转成接口。
    #[test]
    fn lombok_utility_class_that_cannot_be_static() {
        let diags = without_unused(check(
            r#"
//- /app/Main.java
package app;
import lombok.experimental.UtilityClass;
class Main {
    @UtilityClass class Member {}
    interface Api { class Nested { @UtilityClass class Tool {} } }
    class Inner { static class Nested { @UtilityClass class Tool {} } }
    record Point(int x) { @UtilityClass class Tool {} }
    @UtilityClass class Outer {
        @UtilityClass class Tool { int size() { return 1; } }
        class Plain { @UtilityClass class Tool { int size() { return 1; } } }
    }
    int sizes = Outer.Tool.size() + Outer.Plain.Tool.size();
    int choice = switch (0) {
        default:
            @UtilityClass class Local {}
            Local local = null;
            Object task = (Runnable) local;
            yield 0;
    };
    Object made(Member member, Api.Nested.Tool tool) {
        return member == null ? (Runnable) member : (Runnable) tool;
    }
    void run(Inner.Nested.Tool inner, Point.Tool point) {
        @UtilityClass class Local {}
        class Holder { static class Nested { @UtilityClass static class Tool {} } }
        Local local = null;
        Holder.Nested.Tool nested = null;
        Runnable[] tasks = {
            (Runnable) inner, (Runnable) point, (Runnable) local, (Runnable) nested,
        };
    }
}
//- /lombok/experimental/UtilityClass.java
package lombok.experimental;
public @interface UtilityClass {}
"#,
        ));
        assert_eq!(
            diags,
            ["member", "tool"].map(|name| (DiagnosticCode::TypeMismatch, name.to_owned())),
            "{diags:?}"
        );
    }

    /// `try (new Object() { .. }.field)`：Lombok 不处理里面的类，`@Value` 不会让它变成 final。
    #[test]
    fn lombok_ignores_classes_in_a_resource_expression() {
        let diags = without_unused(check(
            r#"
//- /app/Main.java
package app;
import lombok.Value;
class Main {
    interface Res extends AutoCloseable { void close(); }
    void run() {
        try (new Object() {
            final Res res = open();
            Res open() {
                @Value class Seen {}
                Seen ignored = null;
                Object task = (Runnable) ignored;
                return null;
            }
        }.res) {
        }
        try (Res res = new Object() {
            Res open() {
                @Value class Seen {}
                Seen handled = null;
                Object task = (Runnable) handled;
                return null;
            }
        }.open()) {
        }
    }
}
//- /lombok/Value.java
package lombok;
public @interface Value {}
"#,
        ));
        assert_eq!(
            diags,
            [(DiagnosticCode::TypeMismatch, "handled".to_owned())],
            "{diags:?}"
        );
    }

    /// #470：`@UtilityClass` 里声明的构造器、以及 `new` 一个工具类都报错；
    /// 通过类名调用静态成员不报。
    #[test]
    fn lombok_utility_class_rejects_constructor_and_instantiation() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/experimental/UtilityClass.java
package lombok.experimental;
public @interface UtilityClass {}
//- /app/BadUtil.java
package app;
import lombok.experimental.UtilityClass;
@UtilityClass
class BadUtil {
    /*@declared*/BadUtil() {
    }
    String twice(String s) { return s + s; }
}
//- /app/Util.java
package app;
import lombok.experimental.UtilityClass;
@UtilityClass
class Util {
    String pick(String s) { return s; }
}
//- /app/Use.java
package app;
class Use {
    String a() { return BadUtil.twice("x"); }
    String b() { return Util.pick("y"); }
    Util c() { return new /*@new_util*/Util(); }
}
"#,
        );
        let mut invalid: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidLombok | DiagnosticCode::InaccessibleMember
                )
            })
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        invalid.sort();
        assert_eq!(
            invalid,
            [("/app/BadUtil.java", "BadUtil"), ("/app/Use.java", "Util")],
            "{errors:#?}"
        );
    }

    /// #471：`@Data` / `@Getter` / `@ToString` / `@EqualsAndHashCode` 写在 Lombok
    /// 不支持的声明（记录、接口）上要报；记录上的 `@Builder` / `@With` 是合法的。
    #[test]
    fn lombok_annotations_reject_unsupported_targets() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/ToString.java
package lombok;
public @interface ToString {}
//- /lombok/EqualsAndHashCode.java
package lombok;
public @interface EqualsAndHashCode {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /app/RecD.java
package app;
import lombok.Data;
@/*@data*/Data
record RecD(int n) {
}
//- /app/RecG.java
package app;
import lombok.Getter;
@/*@record_getter*/Getter
record RecG(int n) {
}
//- /app/RecB.java
package app;
import lombok.Builder;
@Builder
record RecB(int n) {
}
//- /app/RecW.java
package app;
import lombok.With;
@With
record RecW(int n) {
}
//- /app/RecT.java
package app;
import lombok.EqualsAndHashCode;
import lombok.ToString;
@/*@tostring*/ToString
@/*@eqhash*/EqualsAndHashCode
record RecT(int n) {
}
//- /app/GIface.java
package app;
import lombok.Getter;
@/*@iface_getter*/Getter
interface GIface {
    String getName();
}
"#,
        );
        let invalid: Vec<&str> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InvalidLombok)
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(
            invalid,
            ["Data", "Getter", "ToString", "EqualsAndHashCode", "Getter"],
            "{errors:#?}"
        );
    }

    /// #472：同一个字段上的 `@Singular` + `@Builder.Default`、类上旧式
    /// `@ToString(exclude/of)` + 成员上新式 `@ToString.Include/Exclude` 互相冲突；
    /// 单独使用时都合法。
    #[test]
    fn lombok_conflicting_options_are_rejected() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    @interface Default {}
}
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /lombok/ToString.java
package lombok;
public @interface ToString {
    String[] exclude() default {};
    String[] of() default {};
    boolean onlyExplicitlyIncluded() default false;
    @interface Exclude {}
    @interface Include {}
}
//- /app/User.java
package app;
import java.util.List;
import lombok.Builder;
import lombok.Singular;
@Builder
class User {
    @Singular
    @/*@mixed*/Builder.Default
    private List<String> groups = java.util.List.of("g");
}
//- /app/Kid.java
package app;
import lombok.ToString;
@/*@old_style*/ToString(exclude = "hidden")
class Kid {
    @ToString.Exclude
    private String hidden;
    private String shown;
}
//- /app/Kid2.java
package app;
import lombok.ToString;
@ToString(onlyExplicitlyIncluded = true)
class Kid2 {
    @ToString.Include
    private String shown;
}
//- /app/Kid3.java
package app;
import lombok.Builder;
import lombok.Singular;
@Builder
class Kid3 {
    @Singular
    private java.util.List<String> groups;
    @Builder.Default
    private int count = 1;
}
"#,
        );
        let invalid: Vec<&str> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::InvalidLombok)
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["Builder.Default", "ToString"], "{errors:#?}");
    }

    #[test]
    fn ambiguous_on_demand_type_imports() {
        let errors = errors_in_all_files(
            r#"
//- /one/Item.java
package one;
public class Item {}
//- /two/Item.java
package two;
public class Item {}
//- /one/Marker.java
package one;
public @interface Marker {}
//- /two/Marker.java
package two;
public @interface Marker {}
//- /one/String.java
package one;
public class String {}
//- /one/Hidden.java
package one;
public class Hidden {}
//- /two/Hidden.java
package two;
class Hidden {}
//- /one/Outer.java
package one;
public class Outer {
    public static class Member {}
    public static class HiddenMember {}
}
//- /two/Outer.java
package two;
public class Outer {
    public static class Member {}
    private static class HiddenMember {}
}
//- /app/Ambiguous.java
package app;
import one.*;
import two.*;
class Ambiguous {
    Item item;
    @Marker int marked;
    String text;
    Hidden ok;
}
//- /app/AmbiguousHeader.java
package app;
import one.*;
import two.*;
class AmbiguousHeader extends Item {}
//- /app/AmbiguousMember.java
package app;
import one.Outer.*;
import two.Outer.*;
class AmbiguousMember { Member member; HiddenMember ok; }
//- /app/DuplicateMember.java
package app;
import one.Outer.*;
import static one.Outer.*;
class DuplicateMember { Member member; }
//- /app/Explicit.java
package app;
import one.*;
import two.*;
import one.Item;
import java.lang.String;
class Explicit { Item item; String text; }
//- /same/Item.java
package same;
public class Item {}
//- /same/SamePackage.java
package same;
import one.*;
import two.*;
class SamePackage { Item item; }
//- /app/Nested.java
package app;
import one.*;
import two.*;
class Nested {
    class Item {}
    Item item;
    <Marker> Marker f(Marker m) { return m; }
}
//- /app/Duplicate.java
package app;
import one.*;
import one.*;
import java.lang.*;
class Duplicate { Item item; Object value; java.lang.String text; }
"#,
        );
        assert_eq!(
            errors,
            [
                ("Ambiguous", "Item"),
                ("Ambiguous", "Marker"),
                ("Ambiguous", "String"),
                ("AmbiguousHeader", "Item"),
                ("AmbiguousMember", "Member"),
            ]
            .map(|(class, name)| {
                (
                    format!("/app/{class}.java"),
                    DiagnosticCode::UnresolvedType,
                    name.to_owned(),
                )
            }),
            "{errors:#?}"
        );
    }

    /// 两条按需静态导入带进不同的同名成员时 javac 报
    /// `reference to MIN_VALUE is ambiguous`（JLS §6.5.5.1、§7.5.4）；单个按需导入、
    /// 显式单成员导入、只在一处存在的名字和从共同父类型继承的同一声明都不报。
    #[test]
    fn ambiguous_static_import_on_demand() {
        let errors = errors_in_all_files(
            r#"
//- /lib/Integer.java
package lib;
public class Integer {
    public static final int MIN_VALUE = -2147483648;
    public static final int MAX_VALUE = 2147483647;
    public static class Entry {}
    public static int pick() { return 1; }
}
//- /lib/Byte.java
package lib;
public class Byte {
    public static final int MIN_VALUE = -128;
    public static class Entry {}
    public static int pick() { return 2; }
}
//- /lib/Common.java
package lib;
public interface Common { int SHARED = 1; }
//- /lib/A.java
package lib;
public interface A extends Common {}
//- /lib/B.java
package lib;
public interface B extends Common {}
//- /app/Ambiguous.java
package app;
import static lib.Integer.*;
import static lib.Byte.*;
class Ambiguous { int x = MIN_VALUE; }
//- /app/Single.java
package app;
import static lib.Integer.*;
class Single { int x = MIN_VALUE; }
//- /app/Explicit.java
package app;
import static lib.Integer.*;
import static lib.Byte.*;
import static lib.Byte.MIN_VALUE;
class Explicit { int x = MIN_VALUE; }
//- /app/OneOnly.java
package app;
import static lib.Integer.*;
import static lib.Byte.*;
class OneOnly { int x = MAX_VALUE; }
//- /app/Inherited.java
package app;
import static lib.A.*;
import static lib.B.*;
class Inherited { int x = SHARED; }
//- /app/MethodAmbiguous.java
package app;
import static lib.Integer.*;
import static lib.Byte.*;
class MethodAmbiguous { int x = pick(); }
//- /app/TypeAmbiguous.java
package app;
import static lib.Integer.*;
import static lib.Byte.*;
class TypeAmbiguous { Entry e; }
"#,
        );
        assert_eq!(
            errors,
            [
                ("Ambiguous", DiagnosticCode::AmbiguousImport, "MIN_VALUE"),
                ("MethodAmbiguous", DiagnosticCode::AmbiguousCall, "pick"),
                ("TypeAmbiguous", DiagnosticCode::UnresolvedType, "Entry"),
            ]
            .map(|(class, code, name)| { (format!("/app/{class}.java"), code, name.to_owned()) }),
            "{errors:#?}"
        );
    }

    /// #650：简单名从不同的父类型继承来同名字段时是歧义；两条单成员静态导入带进不同声明
    /// 时也是歧义（JLS §7.5.3）。自己声明的同名字段、同一份声明经两条路径继承都不报。
    #[test]
    fn ambiguous_inherited_and_single_import_fields() {
        let diags = check(
            r#"
class FA { int x = 1; }
interface FI { int x = 2; }
class FB extends FA implements FI { void m() { System.out.println(x); } }
interface FC { int y = 1; }
interface FD { int y = 2; }
interface FE extends FC, FD { void m(); }
class FF implements FE { public void m() { System.out.println(y); } }
interface FG { int z = 1; }
class FH { int z = 2; }
class FI2 extends FH implements FG { void m() { System.out.println(z); } }
class Own extends FA implements FI { int x = 3; void m() { System.out.println(x); } }
"#,
        );
        let ambiguous: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AmbiguousField)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(ambiguous, ["x", "y", "z"], "{diags:?}");

        let errors = errors_in_all_files(
            r#"
//- /lib/A.java
package lib;
public class A { public static int x = 1; }
//- /lib/B.java
package lib;
public class B { public static int x = 2; }
//- /lib/Base.java
package lib;
public class Base { public static int y = 1; }
//- /lib/Sub1.java
package lib;
public class Sub1 extends Base { }
//- /lib/Sub2.java
package lib;
public class Sub2 extends Base { }
//- /app/Duplicate.java
package app;
import static lib.A.x;
import static lib.B.x;
class Duplicate { void m() { System.out.println(x); } }
//- /app/SingleWins.java
package app;
import static lib.A.x;
import static lib.B.*;
class SingleWins { void m() { System.out.println(x); } }
//- /app/SameDeclaration.java
package app;
import static lib.Sub1.y;
import static lib.Sub2.y;
class SameDeclaration { void m() { System.out.println(y); } }
"#,
        );
        assert_eq!(
            errors,
            [(
                "/app/Duplicate.java".to_owned(),
                DiagnosticCode::AmbiguousImport,
                "x".to_owned()
            )],
            "{errors:#?}"
        );
    }

    /// 多 catch 的备选类型有子类关系（JLS §14.20）：javac 报
    /// `Alternatives in a multi-catch statement cannot be related by subclassing`，
    /// 诊断标在后面的备选上，每个备选最多报一对。无关的备选、单个 catch 类型、
    /// 解析不了的备选和分开的 catch 子句（已有的 already caught 行为）都不报。
    #[test]
    fn multicatch_alternatives_related_by_subclassing() {
        let fx = fixture(
            r#"
import java.io.IOException;

class Main {
    static class E1 extends Exception {}
    static class E1Sub extends E1 {}
    static class E1SubSub extends E1Sub {}

    void subclassAlternative() {
        try { throw new E1(); } catch (E1 | E1Sub e) { }
    }
    void superclassAlternative() {
        try { throw new E1(); } catch (E1 | Exception e) { }
    }
    void threeAlternatives() {
        try { throw new E1(); } catch (E1 | E1Sub | E1SubSub e) { }
    }
    void unrelatedAlternatives() {
        try { throw new E1(); } catch (IOException | RuntimeException e) { }
    }
    void singleAlternative() {
        try { throw new E1(); } catch (E1Sub e) { }
    }
    void unknownAlternative() {
        try { throw new E1(); } catch (E1 | Unrelated e) { }
    }
    void separateClauses() {
        try { throw new E1(); } catch (E1 e) { } catch (E1Sub e2) { }
    }
}
"#,
        );
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        let related: Vec<_> = diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::MulticatchSubclass)
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                source[range].to_owned()
            })
            .collect();
        assert_eq!(
            related,
            ["E1Sub", "Exception", "E1Sub", "E1SubSub"],
            "{diags:?}"
        );
        for d in diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::MulticatchSubclass)
        {
            // 两种语言都带两个相关类型的名字
            assert!(d.message.contains("`E1`"), "{}", d.message);
            assert!(
                d.message.contains("`E1Sub`")
                    || d.message.contains("`E1SubSub`")
                    || d.message.contains("`Exception`"),
                "{}",
                d.message
            );
        }
        // 分开的 catch 子句还是报已有的 already caught
        let already: Vec<_> = diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnreachableCatch)
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                source[range].to_owned()
            })
            .collect();
        assert_eq!(already, ["E1Sub"], "{diags:?}");
    }

    /// JLS 14.8：条件表达式、switch 表达式（作为语句或括号括起来）都不是语句（#278、#320）。
    /// switch 语句里 `default -> 1;` 的 `1;` 也是非语句表达式，javac 报在 `1` 上。
    #[test]
    fn non_statement_expression_repros() {
        let diags = check(
            r#"
class C {
    void conditional(boolean flag) {
        flag ? 1 : 2;
    }
    static void switchStatement(Object o) {
        switch (o) { default -> 1; }
    }
    static void parenSwitch(int v) {
        (switch (v) { default -> 1; });
    }
    static void parenConditional(boolean flag) {
        (flag ? 1 : 2);
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAStatement)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            bad,
            [
                "flag ? 1 : 2",
                "1",
                "(switch (v) { default -> 1; })",
                "(flag ? 1 : 2)",
            ],
            "{diags:?}"
        );
    }

    /// 括号括起来的语句表达式也不是语句：JLS 14.8 文法没有 `(StatementExpression) ;` 这条
    /// 产生式，javac 对 `(x = 1);`、`(m());`、`(new C());`、`(this(1));`、`(super());` 都报
    /// not a statement。括号括起来的条件表达式、switch 表达式同理。
    #[test]
    fn parenthesized_statement_expressions() {
        let diags = check(
            r#"
class C {
    int field;
    void g() {}
    C() { (this(1)); }
    C(int x) { (super()); }
    void m(boolean b, boolean flag) {
        (b = true);
        (field += 1);
        (field++);
        (--field);
        (g());
        (new Object());
        (flag ? 1 : 2);
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAStatement)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            bad,
            [
                "(this(1))",
                "(super())",
                "(b = true)",
                "(field += 1)",
                "(field++)",
                "(--field)",
                "(g())",
                "(new Object())",
                "(flag ? 1 : 2)",
            ],
            "{diags:?}"
        );
    }

    /// 有语法错误的文件不报 not-a-statement：`body_checks` 只在没有语法错误时跑，
    /// 残缺的语法树上定位表达式语句只会得到误报。
    #[test]
    fn not_a_statement_skipped_with_parse_errors() {
        let diags = check(
            r#"
class C {
    void m(boolean flag) {
        flag ? 1 : 2;
        int x = ;
    }
}
"#,
        );
        assert!(
            diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::SyntaxError),
            "{diags:?}"
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAStatement)
            .collect();
        assert!(bad.is_empty(), "{diags:?}");
    }

    /// 二元运算、字面量、名字、数组创建、强制转换、instanceof、数组访问、字段访问、
    /// 一元 `+`/`-`/`~`/`!`、lambda、方法引用都不是语句表达式。
    #[test]
    fn non_statement_expression_forms() {
        let diags = check(
            r#"
class C {
    int field;
    void m(boolean b, int[] a, Object o, String s, int i) {
        1 + 2;
        42;
        b;
        new int[3];
        (Object) o;
        o instanceof String;
        a[0];
        this.field;
        -i;
        +i;
        ~i;
        !b;
        () -> 1;
        s::length;
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAStatement)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            bad,
            [
                "1 + 2",
                "42",
                "b",
                "new int[3]",
                "(Object) o",
                "o instanceof String",
                "a[0]",
                "this.field",
                "-i",
                "+i",
                "~i",
                "!b",
                "() -> 1",
                "s::length",
            ],
            "{diags:?}"
        );
    }

    /// 赋值（含复合赋值）、自增/自减、方法调用、类实例创建（含匿名类）、
    /// `this(...)` / `super(...)`，以及 switch 表达式的值分支都不报 `not a statement`。
    #[test]
    fn statement_expression_forms_are_clean() {
        let diags = check(
            r#"
class C {
    int field;
    void g() {}
    C() { this(1); }
    C(int x) { super(); }
    void statements(boolean b) {
        b = true;
        field += 1;
        field++;
        --field;
        g();
        new Object();
        new Object() { void h() {} };
        b = (field = 1) > 0;
    }
    static int value(int v) {
        return switch (v) { default -> 1; };
    }
    static void switchStatement(int v) {
        switch (v) { default -> g2(); }
    }
    static void g2() {}
    static void varInit(int v) {
        int y = switch (v) { default -> 1; };
        y++;
    }
}
"#,
        );
        let bad: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NotAStatement)
            .collect();
        assert!(bad.is_empty(), "{diags:?}");
    }

    /// 显式构造器调用不在构造器体里：方法、构造器里的 lambda、初始化块、匿名类初始化块
    /// 和局部/匿名类的方法里都报。
    #[test]
    fn misplaced_constructor_calls() {
        let diags = check(
            r#"
class Main {
    Main() {}
    Main(int x) {}

    void thisInMethod() { this(); }
    void superInMethod() { super(); }

    Main(String s) {
        Runnable r = () -> this();
    }

    { this(); }

    void anon() {
        Runnable r = new Runnable() {
            { super(); }
            public void run() { this(); }
        };
    }

    void local() {
        class Local {
            void m() { this(); }
        }
        new Local();
    }
}
"#,
        );
        let misplaced: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MisplacedConstructorCall)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            misplaced,
            ["this()", "super()", "this()", "this()", "super()", "this()", "this()"],
            "{diags:?}"
        );
    }

    /// 构造器里的显式调用、灵活构造器体里语句之后的 `super()`、局部/匿名类相关场景都不报。
    #[test]
    fn legal_constructor_calls_are_clean() {
        let diags = check(
            r#"
class Main {
    Main() { this(1); }
    Main(int x) { super(); }

    Main(String s) {
        int n = 1;
        super();
    }

    void localClass() {
        class Local {
            Local() { this(1); }
            Local(int x) {}
        }
        new Local();
    }

    Main(double d) {
        super();
        Object o = new Object() {
            void g() {}
        };
    }

    Main(char c) {
        super();
        class Local {
            Local() { this(1); }
            Local(int x) {}
        }
        new Local();
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::MisplacedConstructorCall),
            "{diags:?}"
        );
    }

    /// `throws` 子句里的类型必须是 `Throwable` 子类型（JLS §8.4.6、§8.8.5）：普通类、无上界的
    /// 类型变量、上界不是 `Throwable` 子类型的类型变量、构造器的 `throws` 都报在类型上，复用
    /// `TypeMismatch`。
    #[test]
    fn throws_clause_rejects_non_throwable_types() {
        let diags = check(
            r#"
class Main {
    void badClass() throws String {}
    static <X> void badTypeVar() throws X {}
    Main() throws String {}
    static <X extends String> void badBound() throws X {}
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["String", "X", "String", "X"], "{diags:?}");
    }

    /// 合法的 `throws` 不报：异常子类、受限类型变量、解析不了的类型（另报 `UnresolvedType`），
    /// 以及根本没有 `throws` 子句的方法。`throws` 为空时 `types()` 不产生类型，也不会误报。
    #[test]
    fn throws_clause_accepts_legal_types() {
        let diags = check(
            r#"
import java.io.IOException;

class Main {
    void a() throws Exception {}
    void b() throws IOException { throw new IOException(); }
    <X extends Throwable> void c() throws X {}
    void d() throws Missing {}
    void e() {}
    Main(int x) throws Exception {}
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );
    }

    #[test]
    fn unresolved_annotation_names() {
        let diags = check(
            r#"
@EnableFeignClients
class Main {
    @interface Marker {}

    @Marker
    int marked;

    @Override
    public String toString() { return ""; }

    @Missing
    @Deprecated
    void run(@Nope int x) {}

    @no.such.Thing
    int ok;
}
"#,
        );
        let unresolved: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unresolved,
            ["EnableFeignClients", "Missing", "Nope", "such"],
            "{diags:?}"
        );
    }

    #[test]
    fn lombok_onx_placeholder_is_not_an_unresolved_type() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /app/Main.java
package app;
import lombok.RequiredArgsConstructor;
import lombok.*;

@RequiredArgsConstructor(onConstructor = @__(@Inject))
class Main {
    @interface Inject {}

    @Getter(onMethod = @__({@Deprecated}))
    @lombok.Setter(onParam = @__(@Inject))
    String name;

    @RequiredArgsConstructor(onConstructor_ = @Inject)
    static class Modern {}

    @Getter(onMethod = @__(@Missing))
    String invalid;

    @Getter(onParam = @__(@Inject))
    String wrongArgument;

    @interface Other {}
    @Other(onMethod = @__(@Inject))
    String wrongAnnotation;

    @__ String ordinary;
    __ type;
}
"#,
        );
        let unresolved: Vec<&str> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(
            unresolved,
            ["Missing", "__", "__", "__", "__"],
            "{errors:?}"
        );
    }
    /// 和 [`check`] 一样，但连诊断的文案一起返回（修饰符的报错要和 javac 一致）。
    fn interface_messages(text: &str) -> Vec<(DiagnosticCode, String, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diags,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        diags
            .into_iter()
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned(), d.message)
            })
            .collect()
    }

    /// `modifier_not_allowed_message` 的本地化文案，供修饰符测试拼期望值。
    fn interface_not_allowed(modifier: &str) -> String {
        base_db::tr!(
            "修饰符 {} 不能用在这里",
            "modifier {} not allowed here",
            modifier
        )
    }

    /// #267：接口成员上的这四种修饰符 javac 都报 `modifier <x> not allowed here`，
    /// 报在成员名上（方法名 / 字段名）。
    #[test]
    fn rejects_issue_267_interface_member_modifiers() {
        let diags = interface_messages(
            r#"
interface I {
    protected void f();
    private int X = 1;
    synchronized void g();
    native void h();
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text, message)| (text.as_str(), message.clone()))
            .collect();
        assert_eq!(
            illegal,
            [
                ("f", interface_not_allowed("protected")),
                ("X", interface_not_allowed("private")),
                ("g", interface_not_allowed("synchronized")),
                ("h", interface_not_allowed("native")),
            ],
            "{diags:?}"
        );
    }

    /// 完整的接口 / 注解类型成员修饰符规则（JLS 9.3、9.4）：方法上的
    /// protected / final / synchronized / native，字段上的 private / protected /
    /// transient / volatile 都不合法；多个非法修饰符拼在一条消息里，多个变量声明符
    /// 各报一次；嵌套接口、注解类型元素同样适用。
    #[test]
    fn rejects_all_illegal_interface_modifiers() {
        let diags = interface_messages(
            r#"
interface I {
    protected void m_prot();
    final void m_final();
    synchronized void m_sync();
    native void m_native();
    protected final synchronized native void m_all();
    private int f_priv = 1;
    protected int f_prot = 2;
    transient int f_trans = 3;
    volatile int f_vol = 4;
    private protected transient volatile int f_all = 5;
    private int d_a = 6, d_b = 7;
    interface Inner { private int f_inner = 8; }
    @interface A {
        protected int a_prot();
        native int a_native();
    }
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text, message)| (text.as_str(), message.clone()))
            .collect();
        assert_eq!(
            illegal,
            [
                ("m_prot", interface_not_allowed("protected")),
                ("m_final", interface_not_allowed("final")),
                ("m_sync", interface_not_allowed("synchronized")),
                ("m_native", interface_not_allowed("native")),
                (
                    "m_all",
                    interface_not_allowed("protected,final,synchronized,native")
                ),
                ("f_priv", interface_not_allowed("private")),
                ("f_prot", interface_not_allowed("protected")),
                ("f_trans", interface_not_allowed("transient")),
                ("f_vol", interface_not_allowed("volatile")),
                (
                    "f_all",
                    interface_not_allowed("private,protected,volatile,transient")
                ),
                ("d_a", interface_not_allowed("private")),
                ("d_b", interface_not_allowed("private")),
                ("f_inner", interface_not_allowed("private")),
                ("a_prot", interface_not_allowed("protected")),
                ("a_native", interface_not_allowed("native")),
            ],
            "{diags:?}"
        );
    }
    /// #510：`requires` 自己或几个模块互相 requires 时 javac 报 cyclic dependence。
    #[test]
    fn module_requires_cycle() {
        let self_cycle = check(
            r#"
//- /app/module-info.java
module app {
    requires app;
}
//- /app/p/Q.java
package p;
public class Q { }
"#,
        );
        let cyclic: Vec<_> = self_cycle
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::CyclicModuleDependence)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(cyclic, ["app"], "{self_cycle:?}");

        let two = check(
            r#"
//- /a/module-info.java
module a {
    requires b;
}
//- /b/module-info.java
module b {
    requires a;
}
//- /a/p/Q.java
package p;
public class Q { }
"#,
        );
        let cyclic: Vec<_> = two
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::CyclicModuleDependence)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(cyclic, ["b"], "{two:?}");

        let clean = check(
            r#"
//- /a/module-info.java
module a {
    requires b;
}
//- /b/module-info.java
module b { }
//- /a/p/Q.java
package p;
public class Q { }
"#,
        );
        assert!(
            clean
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::CyclicModuleDependence),
            "{clean:?}"
        );
    }

    /// #513：源码声明的包已经在另一个可读模块里导出时，javac 报
    /// `package exists in another module`；没有 requires 或对方没有导出时不报。
    #[test]
    fn module_declared_package_in_another_module() {
        let split_diags = |module_info: &str, other_info: &str| {
            let mut fx = fixture(&format!(
                r#"
//- /app/p/A.java
package p;
public class A {{ }}
//- /app/module-info.java
{module_info}
//- /other/module-info.java
{other_info}
//- /other/p/B.java
package p;
public class B {{ }}
"#
            ));
            assign_modules(
                &mut fx,
                &[
                    ("/app/p/A.java", 0, SourceRootKind::Main),
                    ("/app/module-info.java", 0, SourceRootKind::Main),
                    ("/other/module-info.java", 1, SourceRootKind::Main),
                    ("/other/p/B.java", 1, SourceRootKind::Main),
                ],
            );
            let diags = check_fixture(fx);
            diags
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::SplitPackage)
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            split_diags(
                "module app { requires other; }",
                "module other { exports p; }"
            ),
            ["p"]
        );
        // 没有 requires：模块不可读，javac 不报
        assert_eq!(
            split_diags("module app { }", "module other { exports p; }"),
            Vec::<String>::new()
        );
        // 对方没有导出这个包
        assert_eq!(
            split_diags("module app { requires other; }", "module other { }"),
            Vec::<String>::new()
        );
    }

    /// #514 / #516 / #518：`uses` / `provides` 的服务类型和 `with` 的实现类型必须存在。
    #[test]
    fn module_service_types_must_exist() {
        let diags = check(
            r#"
//- /app/module-info.java
module app {
    uses no.such.Service;
    provides no.such.Svc with p.Impl;
    provides p.Svc with p.Missing;
}
//- /app/p/Svc.java
package p;
public interface Svc { }
//- /app/p/Impl.java
package p;
public class Impl { }
"#,
        );
        let unresolved: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unresolved,
            ["no.such.Service", "no.such.Svc", "p.Missing"],
            "{diags:?}"
        );

        let clean = check(
            r#"
//- /app/module-info.java
module app {
    uses p.Svc;
    provides p.Svc with p.Impl;
}
//- /app/p/Svc.java
package p;
public interface Svc { }
//- /app/p/Impl.java
package p;
public class Impl implements Svc { }
"#,
        );
        assert!(
            clean
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::UnresolvedType),
            "{clean:?}"
        );
    }

    /// #515：服务类型所在模块没有 requires 时报不可见；requires 了就不报。
    #[test]
    fn module_service_type_must_be_readable() {
        let text = |requires: &str| {
            format!(
                r#"
//- /app/module-info.java
module app {{
    {requires}
    uses q.Service;
    provides q.Service with p.Impl;
}}
//- /app/p/Impl.java
package p;
public class Impl implements q.Service {{ }}
//- /other/module-info.java
module other {{ exports q; }}
//- /other/q/Service.java
package q;
public interface Service {{ }}
"#
            )
        };
        let mut fx = fixture(&text(""));
        assign_modules_with_deps(
            &mut fx,
            &[
                ("/app/module-info.java", 0, SourceRootKind::Main),
                ("/app/p/Impl.java", 0, SourceRootKind::Main),
                ("/other/module-info.java", 1, SourceRootKind::Main),
                ("/other/q/Service.java", 1, SourceRootKind::Main),
            ],
            &[(0, 1)],
        );
        let diags = check_fixture(fx);
        let inaccessible: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(inaccessible, ["q.Service", "q.Service"], "{diags:?}");

        let mut fx = fixture(&text("requires other;"));
        assign_modules_with_deps(
            &mut fx,
            &[
                ("/app/module-info.java", 0, SourceRootKind::Main),
                ("/app/p/Impl.java", 0, SourceRootKind::Main),
                ("/other/module-info.java", 1, SourceRootKind::Main),
                ("/other/q/Service.java", 1, SourceRootKind::Main),
            ],
            &[(0, 1)],
        );
        let diags = check_fixture(fx);
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::InaccessibleMember),
            "{diags:?}"
        );
    }

    /// #517 / #519 / #520 / #521：`provides` 的实现必须是服务的子类型或带 `provider()`，
    /// 不能是抽象类 / 接口 / 内部类，并且要有 public 无参构造器。
    #[test]
    fn module_service_provider_rules() {
        let diags = check(
            r#"
//- /app/module-info.java
module app {
    provides p.Svc1 with p.NotSubtype;
    provides p.Svc2 with p.Missing;
    provides p.Svc3 with p.AbsImpl;
    provides p.Svc4 with p.PrivImpl;
    provides p.Svc5 with p.Outer.InnerImpl;
    provides p.Svc6 with p.LoaderImpl;
}
//- /app/p/Svc1.java
package p;
public interface Svc1 { }
//- /app/p/NotSubtype.java
package p;
public class NotSubtype { }
//- /app/p/Svc2.java
package p;
public interface Svc2 { }
//- /app/p/Svc3.java
package p;
public interface Svc3 { }
//- /app/p/AbsImpl.java
package p;
public abstract class AbsImpl implements Svc3 { }
//- /app/p/Svc4.java
package p;
public interface Svc4 { }
//- /app/p/PrivImpl.java
package p;
public class PrivImpl implements Svc4 {
    private PrivImpl() { }
}
//- /app/p/Svc5.java
package p;
public interface Svc5 { }
//- /app/p/Outer.java
package p;
public class Outer {
    public class InnerImpl implements Svc5 { }
}
//- /app/p/Svc6.java
package p;
public interface Svc6 { }
//- /app/p/LoaderImpl.java
package p;
public class LoaderImpl implements Svc6 {
    public LoaderImpl(int x) { }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidServiceProvider | DiagnosticCode::UnresolvedType
                )
            })
            .map(|(code, text)| (code.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            reported,
            [
                ("invalid-service-provider", "p.NotSubtype"),
                ("unresolved-type", "p.Missing"),
                ("invalid-service-provider", "p.AbsImpl"),
                ("invalid-service-provider", "p.PrivImpl"),
                ("invalid-service-provider", "p.Outer.InnerImpl"),
                ("invalid-service-provider", "p.LoaderImpl"),
            ],
            "{diags:?}"
        );
    }

    /// 合法的 `provides`：实现服务的类、带 `provider()` 的工厂、静态嵌套类、显式 public
    /// 无参构造器都不报。
    #[test]
    fn module_service_provider_accepted_forms() {
        let diags = check(
            r#"
//- /app/module-info.java
module app {
    provides p.SvcA with p.Concrete;
    provides p.SvcB with p.Factory;
    provides p.SvcC with p.Outer.StaticImpl;
    provides p.SvcD with p.ExplicitCtor;
}
//- /app/p/SvcA.java
package p;
public interface SvcA { }
//- /app/p/Concrete.java
package p;
public class Concrete implements SvcA { }
//- /app/p/SvcB.java
package p;
public interface SvcB { }
//- /app/p/Factory.java
package p;
public class Factory implements SvcB {
    private Factory() { }
    public static SvcB provider() { return new Factory(); }
}
//- /app/p/SvcC.java
package p;
public interface SvcC { }
//- /app/p/Outer.java
package p;
public class Outer {
    public static class StaticImpl implements SvcC { }
}
//- /app/p/SvcD.java
package p;
public interface SvcD { }
//- /app/p/ExplicitCtor.java
package p;
public class ExplicitCtor implements SvcD {
    public ExplicitCtor() { }
}
"#,
        );
        let unexpected: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidServiceProvider
                        | DiagnosticCode::UnresolvedType
                        | DiagnosticCode::InaccessibleMember
                )
            })
            .collect();
        assert!(unexpected.is_empty(), "{diags:?}");
    }

    /// 合法的接口成员不该报 `IllegalModifiers`：隐式 / 显式 `public static final` 字段、
    /// 字段上的注解、带方法体的 private / default / static 方法、无方法体的抽象方法，
    /// 以及接口里嵌套类（不是接口成员）和注解类型元素上的合法修饰符。
    #[test]
    fn accepts_legal_interface_modifiers() {
        let diags = check(
            r#"
interface I {
    public static final int A = 1;
    @Deprecated static final int B = 2;
    int C = 3;
    private void priv() {}
    default void def() {}
    static void stat() {}
    abstract void abs();
    void imp();
    public void pub();
    class Nested {
        private int f = 1;
        protected void prot() {}
        synchronized void sync() {}
        native void nat();
        final void fin() {}
    }
    @interface A {
        int value();
        public abstract int other();
    }
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .collect();
        assert!(illegal.is_empty(), "{diags:?}");
    }

    /// #268：接口方法的方法体规则（JLS 9.4）。没有 default / static / private 的方法
    /// （含显式 abstract）隐式 abstract，不能有方法体；default / static / private 方法
    /// 必须有方法体；注解类型元素也不能有方法体。
    #[test]
    fn rejects_issue_268_interface_method_bodies() {
        let diags = check(
            r#"
interface I {
    void f() { }
    private void g();
    default void h();
    static void s();
    private static void ps();
    abstract void e() { }
}
@interface A {
    int value() { return 1; }
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            illegal,
            ["f", "g", "h", "s", "ps", "e", "value"],
            "{diags:?}"
        );
    }

    /// #268 的文案要和 javac 一致：隐式 abstract 带方法体（含注解类型元素）是
    /// `interface abstract methods cannot have body`，default / static / private 缺方法体是
    /// `missing method body, or declare abstract`。
    #[test]
    fn interface_method_body_messages() {
        let messages: Vec<_> = check_messages(
            r#"
interface I {
    void f() { }
    default void h();
}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
        .map(|(_, message)| message)
        .collect();
        assert_eq!(
            messages,
            [
                base_db::tr!(
                    "接口抽象方法不能有方法体",
                    "interface abstract methods cannot have body"
                ),
                base_db::tr!(
                    "缺少方法体，或者声明为 abstract",
                    "missing method body, or declare abstract"
                ),
            ]
        );
    }

    /// #268 合法的接口 / 注解类型方法体写法：default / static / private（含组合）带方法体，
    /// 显式 / 隐式 abstract 不带方法体，注解类型元素（含默认值）没有方法体；嵌套类里的
    /// abstract / native 方法不是接口成员，照常合法。
    #[test]
    fn accepts_legal_interface_method_bodies() {
        let diags = check(
            r#"
interface I {
    default void d() {}
    static void s() {}
    private void p() {}
    private static void ps() {}
    abstract void a();
    void i();
    public void pub();
    @interface A {
        int value();
        int withDefault() default 0;
        public abstract int other();
    }
    abstract class Nested {
        abstract void a();
        native void n();
    }
}
"#,
        );
        let illegal: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .collect();
        assert!(illegal.is_empty(), "{diags:?}");
    }

    /// 每个文件里错误级的诊断（提示和警告不算）。
    fn errors_in_all_files(text: &str) -> Vec<(String, DiagnosticCode, String)> {
        let fx = fixture(text);
        let mut res = Vec::new();
        for file in &fx.files {
            let source: &str = file.source.text(&fx.db);
            let diags = diagnostics(&fx.db, file.source, &DiagnosticsConfig::default());
            assert_eq!(
                diags,
                whole_file_diagnostics(&fx.db, file.source, &DiagnosticsConfig::default())
            );
            for d in diags {
                if d.severity == Severity::Error {
                    let range = usize::from(d.range.start())..usize::from(d.range.end());
                    res.push((file.path.clone(), d.code, source[range].to_owned()));
                }
            }
        }
        res
    }

    fn invalid_annotation_diags(text: &str) -> Vec<String> {
        check(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text)
            .collect()
    }

    fn invalid_annotation_messages(text: &str) -> Vec<String> {
        check_messages(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, message)| message)
            .collect()
    }

    /// #421：注解元素只能是基本类型（不是 void）、String、Class、枚举、注解或它们的一维数组。
    #[test]
    fn annotation_element_types() {
        let diags = invalid_annotation_diags(
            r#"
class Box<T> { }
@interface Ann { }
enum E { X }
@interface A1 { Object v(); }
@interface A2 { Box<String> v(); }
@interface A3 { Integer v(); }
@interface A4 { void v(); }
@interface A5 { int[][] v(); }
@interface A6 { String[][] v(); }
@interface A7 { Integer[] v(); }
@interface A8 { Object[] v(); }
@interface A9 { Ann[][] v(); }
@interface Ok1 { int v(); }
@interface Ok2 { int[] v(); }
@interface Ok3 { String v(); }
@interface Ok4 { String[] v(); }
@interface Ok5 { Class<?> v(); }
@interface Ok6 { Class v(); }
@interface Ok7 { Class<String> v(); }
@interface Ok8 { Class<?>[] v(); }
@interface Ok9 { E v(); }
@interface Ok10 { E[] v(); }
@interface Ok11 { Ann v(); }
@interface Ok12 { Ann[] v(); }
@interface Ok13 { boolean v(); }
@interface Ok14 { char[] v(); }
"#,
        );
        assert_eq!(
            diags,
            [
                "Object",
                "Box<String>",
                "Integer",
                "void",
                "int[][]",
                "String[][]",
                "Integer[]",
                "Object[]",
                "Ann[][]"
            ]
        );
    }

    /// #422：注解元素不能声明形参。
    #[test]
    fn annotation_element_parameters() {
        let diags = invalid_annotation_diags(
            r#"
@interface Ann { int value(int x); }
@interface Ok { int value(); }
"#,
        );
        assert_eq!(diags, ["(int x)"]);
    }

    /// #423：元素类型不能是注解自己（数组也算），别的注解可以。
    #[test]
    fn cyclic_annotation_element_types() {
        let diags = invalid_annotation_diags(
            r#"
@interface Ann { Ann value(); }
@interface Ann2 { Ann2[] values(); }
@interface Other { Ann a(); }
"#,
        );
        assert_eq!(diags, ["Ann", "Ann2[]"]);
    }

    /// #424：默认值必须是常量表达式；方法调用和 null 不是。
    #[test]
    fn annotation_default_values() {
        let diags = invalid_annotation_diags(
            r#"
class Const { static final int C = 3; }
enum E { X }
@interface A1 { int f(); int value() default f(); }
@interface A2 { String value() default null; }
@interface A3 { int value() default 1; }
@interface A4 { String value() default "x"; }
@interface A5 { int[] value() default {1, 2}; }
@interface A6 { int[] value() default 1; }
@interface A7 { int value() default Const.C; }
@interface A8 { E value() default E.X; }
@interface A9 { Class<?> value() default String.class; }
@interface A10 { int value() default 1 + 2; }
@interface A11 { int value() default -1; }
"#,
        );
        assert_eq!(diags, ["f()", "null"]);
    }

    /// #622：标量默认值也要能赋给元素类型，常量收窄要检查范围。
    #[test]
    fn annotation_default_value_types() {
        let messages = invalid_annotation_messages(
            r#"
@interface D1 { int x() default "s"; }
@interface D2 { String x() default 1; }
@interface D3 { byte x() default 128; }
@interface D4 { boolean x() default 1; }
enum E1 { A }
enum E2 { B }
@interface D5 { E1 x() default E2.B; }
@interface D6 { float x() default 1.0; }
@interface Ok { byte b() default 1; char c() default 65; int[] a() default {1, 2}; }
"#,
        );
        assert_eq!(messages.len(), 6, "{messages:?}");
        assert!(messages
            .iter()
            .any(|m| m.contains("String") && m.contains("int")));
        assert!(messages.iter().any(|m| m.contains("byte")), "{messages:?}");
        assert!(messages.iter().any(|m| m.contains("float")), "{messages:?}");
    }

    /// #622：`Class<? extends X>` 元素不接受无关类的类字面量。
    #[test]
    fn annotation_bounded_class_literal() {
        let messages = invalid_annotation_messages(
            r#"
@interface Cls { Class<? extends Number> value(); }
@Cls(String.class) class X { }
class Ok { @Cls(Integer.class) int f; }
"#,
        );
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("Class<String>"), "{messages:?}");
    }

    /// #622：注解值只能是常量表达式；`throws` 不能出现在注解元素上。
    #[test]
    fn annotation_element_value_restrictions() {
        let diags = check(
            r#"
@interface An { String value(); }
class AV1 { static String s() { return ""; } @An(s()) void m() {} }
class AV2 { @An(new String()) void m() {} }
@interface AM1 { int value() throws Exception; }
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["s()", "new String()", "throws Exception"],
            "{diags:?}"
        );
    }

    #[test]
    fn safe_varargs_compact_record_constructors() {
        let diags = check(
            r#"
record Good<T>(T... values) { @SafeVarargs public Good {} }
record Primitive(int... values) { @SafeVarargs Primitive {} }
record Qualified<T>(T... values) { @java.lang.SafeVarargs Qualified {} }
record Bad<T>(T[] values) { @SafeVarargs public Bad {} }
record Fixed(int value) { @SafeVarargs Fixed {} }
record NonCanonical<T>(T... values) {
    @SafeVarargs NonCanonical() { this((T[]) null); }
}
record Explicit<T>(T... values) {
    @SafeVarargs public Explicit(T... values) { this.values = values; }
}
class Ordinary { @SafeVarargs Ordinary() {} }
//- /SafeVarargs.java
package java.lang;
public @interface SafeVarargs {}
"#,
        );
        let invalid: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidAnnotation)
            .collect();
        assert_eq!(invalid.len(), 4, "{invalid:?}");
    }

    #[test]
    fn unchecked_varargs_declarations() {
        let diagnostics = check(
            r#"
import java.util.List;
class Main<T> {
    void m(List<String>... parameterized) {}
    void n(T[]... array) {}
    <U extends Number> Main(U... ctor) {}
    void primitive(int... clean1) {}
    void wildcard(List<?>... clean2) {}
    @SafeVarargs private void safe(List<String>... clean3) {}
    @SuppressWarnings("unchecked") void suppressed(T... clean4) {}
    void parameter(@SuppressWarnings("unchecked") T... parameterAnnotation) {}
    static <U> @SafeVarargs void safeLate(U... clean5) {}
    static <U> @SuppressWarnings("unchecked") void suppressLate(U... clean6) {}
    static final String KEY = "unchecked";
    @SuppressWarnings(KEY) void uncertain(T... clean7) {}
    @SuppressWarnings("varargs") void other(T... wrongKey) {}
    class Inner {}
    void outer(Main<String>.Inner... outerArgument) {}
    void unboundedOuter(Main<?>.Inner... clean8) {}
    void implicitOuter(Inner... enclosingArgument) {}
    void unresolved(Missing... uncertainType) {}
    record R<U>(U... header) {}
}
interface Generic {
    <U> void m(U... abstractParam);
}
class Shadow {
    @interface SafeVarargs {}
    @SafeVarargs
    static <U> void f(U... shadowed) {}
}
"#,
        );
        let warnings: Vec<_> = diagnostics
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::Unchecked)
            .map(|(_, span)| span)
            .collect();
        assert_eq!(
            warnings,
            [
                "parameterized",
                "array",
                "ctor",
                "parameterAnnotation",
                "wrongKey",
                "outerArgument",
                "enclosingArgument",
                "R",
                "abstractParam",
                "shadowed",
            ]
        );
    }

    fn varargs_declaration_spans(text: &str) -> Vec<String> {
        let fx = fixture(text);
        let file = fx.file().source;
        let diagnostics = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(
            diagnostics,
            whole_file_diagnostics(&fx.db, file, &DiagnosticsConfig::default())
        );
        let source: &str = file.text(&fx.db);
        diagnostics
            .into_iter()
            .filter(|d| {
                d.code == DiagnosticCode::Unchecked
                    && (d.message.contains("Possible heap pollution")
                        || d.message.contains("可能导致堆污染"))
            })
            .map(|d| source[usize::from(d.range.start())..usize::from(d.range.end())].to_owned())
            .collect()
    }

    #[test]
    fn unchecked_varargs_implicit_and_compact_record_constructors() {
        let warnings = varargs_declaration_spans(
            r#"
import java.util.List;
record Implicit<T>(T... implicit) {}
record Compact<T>(T... compact) { Compact {} }
record GenericArray<T>(T[]... matrix) {}
record Parameterized(List<String>... parameterized) {}
record Bounded(List<? extends Number>... bounded) {}
record Reifiable(String... stringArray) {}
record Wildcards(List<?>... wildcards) {}
record NotVarargs<T>(T[] plainArray) {}
record ComponentSuppressed<T>(@SuppressWarnings("unchecked") T... values) {}
record CompactComponentSuppressed<T>(@SuppressWarnings("unchecked") T... values) {
    CompactComponentSuppressed {}
}
@SuppressWarnings("unchecked") record RecordSuppressed<T>(T... values) {}
record CompactSuppressed<T>(T... values) { @SuppressWarnings("unchecked") CompactSuppressed {} }
record CompactSafe<T>(T... values) { @SafeVarargs CompactSafe {} }
record QualifiedSafe<T>(T... values) { @java.lang.SafeVarargs QualifiedSafe {} }
record WrongKey<T>(T... values) { @SuppressWarnings("varargs") WrongKey {} }
record ArrayKey<T>(T... values) { @SuppressWarnings({"rawtypes", "unchecked"}) ArrayKey {} }
record ConstantKey<T>(T... values) { @SuppressWarnings("un" + "checked") ConstantKey {} }
record AnalyzerAll<T>(T... values) { @SuppressWarnings("all") AnalyzerAll {} }
@SuppressWarnings("UnChecked") record AnalyzerCaseInsensitive<T>(T... values) {}
record Explicit<T>(T... explicitValue) { Explicit(T... explicitValue) { this.explicitValue = explicitValue; } }
record ExplicitQualified(List<String>... qualifiedValue) {
    ExplicitQualified(java.util.List<String>... qualifiedValue) { this.qualifiedValue = qualifiedValue; }
}
record ExplicitSafe<T>(T... values) {
    @SafeVarargs ExplicitSafe(T... values) { this.values = values; }
}
record Overload<T>(T... values) {
    @SuppressWarnings("unchecked") Overload(int n) { this((T[]) null); }
}
record VarargsOverload<T>(T... values) {
    VarargsOverload(List<String>... otherVarargs) { this((T[]) null); }
}
record SafeOverload<T>(T... values) {
    @SafeVarargs SafeOverload(List<String>... otherSafeVarargs) { this((T[]) null); }
}
record SameArity<T>(T... values) { SameArity(String value) { this((T[]) null); } }
class Shadow {
    @interface SafeVarargs {}
    record ShadowSafe<U>(U... values) { @SafeVarargs ShadowSafe {} }
}
class FakeSuppress {
    @interface SuppressWarnings { String value(); }
    @SuppressWarnings("unchecked") record FakeRecord<U>(U... values) {}
    record FakeCompact<U>(U... values) { @SuppressWarnings("unchecked") FakeCompact {} }
}
class Enclosing {
    @SuppressWarnings("unchecked") void f() { record Local<U>(U... values) {} }
}
//noinspection unchecked
record NoInspection<T>(T... values) {}
record CompactNoInspection<T>(T... values) {
    //noinspection unchecked
    CompactNoInspection {}
}
//- /SafeVarargs.java
package java.lang;
public @interface SafeVarargs {}
"#,
        );
        assert_eq!(
            warnings,
            [
                "Implicit",
                "Compact",
                "GenericArray",
                "Parameterized",
                "Bounded",
                "ComponentSuppressed",
                "CompactComponentSuppressed",
                "WrongKey",
                "explicitValue",
                "qualifiedValue",
                "Overload",
                "VarargsOverload",
                "otherVarargs",
                "SafeOverload",
                "SameArity",
                "ShadowSafe",
                "FakeRecord",
                "FakeCompact",
            ]
        );
    }

    #[test]
    fn record_varargs_does_not_guess_missing_canonical_constructors() {
        let unchecked = varargs_declaration_spans(
            r#"
record ArityMismatch<T>(T... values) {
    ArityMismatch(T[] values) { this.values = values; }
}
record Uncertain<T>(T... values) {
    Uncertain(Missing values) { this((T[]) null); }
}
record ErasureClash<T>(T... values) {
    ErasureClash(Object[] values) { this((T[]) null); }
}
record DuplicateCompact<T>(T... values) {
    DuplicateCompact {}
    DuplicateCompact {}
}
"#,
        );
        assert!(unchecked.is_empty(), "{unchecked:?}");
    }

    /// #640：`@SafeVarargs` 只能用在变长参数的方法 / 构造器上，实例方法还要 final 或 private。
    #[test]
    fn safe_varargs_declarations() {
        let messages = messages_with_code(
            r#"
import java.util.List;
class SV1 { @SafeVarargs public <T> List<T> f(T... a) { return null; } }
class SV2 { @SafeVarargs public <T> List<T> g() { return null; } }
class SV3 { @SafeVarargs SV3() {} }
class SV4 { @SafeVarargs public final <T> List<T> ok(T... a) { return null; } }
class SV5 { @SafeVarargs public SV5(int... a) {} }
class SV6 { @SafeVarargs static <T> List<T> ok(T... a) { return null; } }
class SV7 { @SafeVarargs private <T> List<T> ok(T... a) { return null; } }
//- /SafeVarargs.java
package java.lang;
public @interface SafeVarargs { }
"#,
            DiagnosticCode::InvalidAnnotation,
        );
        assert_eq!(messages.len(), 3, "{messages:?}");
    }

    #[test]
    fn repeated_non_repeatable_type_annotations_are_grouped_by_location() {
        let diags = invalid_annotation_diags(
            r#"
//- /Main.java
import java.lang.annotation.*;
import java.util.List;
@Target(ElementType.TYPE_USE) @interface A {}
@Target(ElementType.TYPE_USE) @Repeatable(Bs.class) @interface B {}
@Target(ElementType.TYPE_USE) @interface Bs { B[] value(); }
@Target(ElementType.TYPE_USE) @java.lang.annotation . Repeatable(SpacedList.class) @interface Spaced {}
@Target(ElementType.TYPE_USE) @interface SpacedList { Spaced[] value(); }
@interface NotRepeatable {}
@NotRepeatable @Target(ElementType.TYPE_USE) @interface C {}
class Main {
    List<@A @A String> bad1;
    String @A @A [] bad2;
    String @A [] @A [] good1;
    List<@B @B String> good2;
    List<@Spaced @Spaced String> spaced;
    List<@C @C String> customMeta;
    Object bad3() { return new String @A @A [1]; }
    Object good3() { return new String @A [1] @A [2]; }
    String bad4 @A @A [];
    String good4 @A [] @A [];
    void bad5(String @A @A ... s) {}
    void good5(String @A [] @A ... s) {}
    List<@A String> one;
    java.util.Map<@A String, @A Integer> separate;
    <T extends @A @A Number> void bad6() {}
    List<@A @A ?> bad7;
    Object bad8(Object o) { return (@A @A String)o; }
    class Outer { class Inner {} }
    @A Outer.@A Inner nested;
}
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
"#,
        );
        assert_eq!(
            diags,
            ["@A", "@A", "@C", "@A", "@A", "@A", "@A", "@A", "@A"]
        );
    }

    /// #425：同一个声明上重复使用不是 @Repeatable 的注解。
    #[test]
    fn repeated_non_repeatable_annotations() {
        let diags = invalid_annotation_diags(
            r#"
@interface A { }
@A @A class C { }
@A class D { }
@interface B { }
@B @B @B class E { }
"#,
        );
        assert_eq!(diags, ["@A", "@B", "@B"]);
    }

    /// #426：合法的 @Repeatable 容器和重复使用都不报。
    #[test]
    fn valid_repeatable_annotation() {
        let diags = invalid_annotation_diags(
            r#"
//- /Main.java
import java.lang.annotation.Repeatable;
@Repeatable(AList.class) @interface A { }
@interface AList { A[] value(); int other() default 1; }
@A @A @A class C { }
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn repeated_annotation_conflicts_with_explicit_container() {
        let diags = invalid_annotation_diags(
            r#"
//- /Main.java
import java.lang.annotation.Repeatable;
@Repeatable(As.class) @interface A { int value(); }
@interface As { A[] value(); }
@A(1) @A(2) @As({@A(3)}) class Invalid1 {}
@As({@A(3)}) @A(1) @A(2) class Invalid2 {}
@A(1) @As({@A(2)}) class Valid1 {}
@A(1) @A(2) class Valid2 {}
@As({@A(1),@A(2)}) class Valid3 {}
class Members {
    @A(1) @A(2) @As({}) int bad;
    @A(1) @As({}) int good;
}
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
"#,
        );
        assert_eq!(diags, ["@As({@A(3)})", "@As({@A(3)})", "@As({})"]);
    }

    /// 别的检查已经报了的字段，赋值分析不再报一次。
    #[test]
    fn final_field_errors_are_reported_once() {
        let diags = check(
            "class X { static final int S; static { S = 1; } X() { S = 2; } } interface I { final int F; }",
        );
        let count = |code| diags.iter().filter(|(c, _)| *c == code).count();
        assert_eq!(count(DiagnosticCode::AssignToFinal), 1);
        assert_eq!(count(DiagnosticCode::InvalidDeclaration), 1);
        assert_eq!(count(DiagnosticCode::UninitializedFinalField), 0);
    }

    /// 走不到的循环每层都要走两轮，不记住结果就要走 2 的 40 次方遍。
    #[test]
    fn nested_loops_are_not_walked_exponentially() {
        let depth = 40;
        let text = format!(
            "class X {{ void f(boolean b) {{ int x = 0; {} {} Runnable r = () -> System.out.println(x); }} }}",
            "if (false) while (b) { x++; ".repeat(depth),
            "}".repeat(depth),
        );
        let codes: Vec<_> = check(&text).into_iter().map(|d| d.0).collect();
        assert!(codes.contains(&DiagnosticCode::NotEffectivelyFinal));
    }

    /// 注解类型的声明占满整个文件时，它和编译单元的范围相同。
    #[test]
    fn repeatable_annotation_filling_its_file() {
        let diags = invalid_annotation_diags(
            r#"
//- /Main.java
@A @A class C { }
@interface AList { A[] value(); }
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
//- /A.java
@java.lang.annotation.Repeatable(AList.class) @interface A { }"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// #426：容器没有 value()、value() 类型不对、其余元素没有默认值都要报，
    /// 重复使用这个注解时再多一条“不是合法的可重复注解”。
    #[test]
    fn invalid_repeatable_annotation_containers() {
        let messages = invalid_annotation_messages(
            r#"
//- /Main.java
import java.lang.annotation.Repeatable;
@Repeatable(NoValue.class) @interface A { }
@interface NoValue { }
@Repeatable(AList.class) @interface B { }
@interface AList { B[] value(); int other(); }
@B @B class C { }
@Repeatable(NotAnnotation.class) @interface D { }
class NotAnnotation { }
@Repeatable(WrongValue.class) @interface E { }
@interface WrongValue { int value(); }
//- /Repeatable.java
package java.lang.annotation;
public @interface Repeatable { Class<?> value(); }
"#,
        );
        assert_eq!(
            messages,
            [
                "NoValue 不是合法的 @Repeatable：没有声明 value 元素方法",
                "包含注解接口（AList）没有为元素 other() 提供默认值",
                "注解 B 不是合法的可重复注解",
                "NotAnnotation 不是合法的 @Repeatable：没有声明 value 元素方法",
                "包含注解接口（WrongValue）必须声明名为 'value'、类型为 E[] 的元素",
            ]
            .map(|m| m.to_owned())
            .to_vec()
        );
    }
    /// JLS 7.7.1：`requires static java.base` 非法，`requires transitive java.base` 合法。
    #[test]
    fn module_requires_static_java_base() {
        let bad = r#"
//- /app/module-info.java
module app {
    requires static java.base;
}
//- /jdk/java.base/module-info.java
module java.base { }
//- /app/p/Q.java
package p;
public class Q { }
"#;
        assert_eq!(
            check_path(bad, "/app/module-info.java"),
            [(DiagnosticCode::IllegalModifiers, "static".to_owned())]
        );

        let ok = r#"
//- /app/module-info.java
module app {
    requires transitive java.base;
    requires static java.logging;
}
//- /jdk/java.base/module-info.java
module java.base { }
//- /jdk/java.logging/module-info.java
module java.logging { }
"#;
        let diags = check_path(ok, "/app/module-info.java");
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// JLS 7.7.2：`opens` 不要求包存在（`exports` 要求），`to` 的目标模块也不要求存在。
    #[test]
    fn module_opens_does_not_require_the_package() {
        let opens = r#"
//- /app/module-info.java
module app {
    opens no.such.pkg;
    opens p to no.such.module;
    opens other.pkg to no.such.module;
}
//- /app/p/Q.java
package p;
public class Q { }
"#;
        let diags = check_path(opens, "/app/module-info.java");
        assert!(diags.is_empty(), "{diags:?}");

        let exports = r#"
//- /app/module-info.java
module app {
    exports no.such.pkg;
    exports p to no.such.module;
}
//- /app/p/Q.java
package p;
public class Q { }
"#;
        assert_eq!(
            check_path(exports, "/app/module-info.java"),
            [(DiagnosticCode::UnresolvedModule, "no.such.pkg".to_owned())]
        );
    }

    /// `opens` 只能写在强模块里（JLS 7.7.2）；`open module` 里照常可以 `exports`。
    #[test]
    fn module_opens_only_in_strong_modules() {
        let open = r#"
//- /app/module-info.java
open module app {
    exports p;
    opens p;
    opens q to java.base;
}
//- /app/p/Q.java
package p;
public class Q { }
"#;
        assert_eq!(
            check_path(open, "/app/module-info.java"),
            [
                (DiagnosticCode::IllegalModifiers, "opens p;".to_owned()),
                (
                    DiagnosticCode::IllegalModifiers,
                    "opens q to java.base;".to_owned()
                ),
            ]
        );

        let strong = r#"
//- /app/module-info.java
module app {
    opens p;
}
//- /app/p/Q.java
package p;
public class Q { }
"#;
        let diags = check_path(strong, "/app/module-info.java");
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 有模块声明时 `module-info.java` 里不能再有包声明；只有包声明时 javac 接受。
    #[test]
    fn package_declaration_in_module_info() {
        let with_module = r#"
//- /app/module-info.java
package p;
module app {
}
//- /app/p/Q.java
package p;
public class Q { }
"#;
        assert_eq!(
            check_path(with_module, "/app/module-info.java"),
            [(DiagnosticCode::SyntaxError, "package p;".to_owned())]
        );

        let without_module = r#"
//- /app/module-info.java
package p;
"#;
        let diags = check_path(without_module, "/app/module-info.java");
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 重复的 `requires` / `exports` / `opens` / `uses` / `provides` 及其目标；
    /// 同一个包的 `exports p; opens p;` 不算重复。
    #[test]
    fn duplicate_module_directives() {
        let text = r#"
//- /app/module-info.java
module app {
    requires java.base;
    requires java.base;
    exports p;
    exports p;
    exports p to java.base, java.base;
    opens p;
    opens p;
    opens p to java.base, java.base;
    uses p.Svc;
    uses p.Svc;
    provides p.Svc with p.Impl, p.Impl;
    provides p.Svc with p.Impl;
    provides p.Svc with p.Impl2;
}
//- /jdk/java.base/module-info.java
module java.base { }
//- /app/p/Q.java
package p;
public class Q { }
//- /app/p/Svc.java
package p;
public interface Svc { }
//- /app/p/Impl.java
package p;
public class Impl implements Svc { }
//- /app/p/Impl2.java
package p;
public class Impl2 implements Svc { }
"#;
        let duplicate = |text: &str| (DiagnosticCode::DuplicateModuleDirective, text.to_owned());
        assert_eq!(
            check_path(text, "/app/module-info.java"),
            [
                duplicate("java.base"),
                duplicate("p"),
                duplicate("p"),
                duplicate("java.base"),
                duplicate("p"),
                duplicate("p"),
                duplicate("java.base"),
                duplicate("p.Svc"),
                duplicate("p.Impl"),
                duplicate("p.Svc"),
                duplicate("p.Impl"),
                duplicate("p.Svc"),
            ]
        );

        let ok = r#"
//- /app/module-info.java
module app {
    exports p;
    opens p;
    uses p.Svc;
    provides p.Svc with p.Impl;
}
//- /app/p/Q.java
package p;
public class Q { }
//- /app/p/Svc.java
package p;
public interface Svc { }
//- /app/p/Impl.java
package p;
public class Impl implements Svc { }
"#;
        let diags = check_path(ok, "/app/module-info.java");
        assert!(diags.is_empty(), "{diags:?}");
    }

    // 下面几组都是在 JDK 源码上跑全量分析时遇到过的误报，写法取自真实代码。

    #[test]
    fn no_false_errors_in_anonymous_and_local_classes() {
        let errors = errors_in_all_files(
            r#"
//- /app/Parser.java
package app;

abstract class Parser {
    enum Kind { INLINE, BLOCK }
    abstract int parse(int pos, Kind kind);
    int base() { return 1; }
}
//- /app/Main.java
package app;

class Main {
    int anonymous(String name) {
        Parser p = new Parser() {
            boolean done = true;
            int count;

            boolean done() { return done; }
            String name() { return name.trim(); }

            @Override
            int parse(int pos, Kind kind) {
                this.count = pos;
                int extra = switch (kind) {
                    case INLINE -> 1;
                    case BLOCK -> Kind.BLOCK == kind ? 2 : 3;
                };
                return super.base() + this.count + extra + (done() ? 1 : 0);
            }
        };
        return p.parse(0, Parser.Kind.INLINE);
    }

    int varOfAnonymousType() {
        var counter = new Object() {
            int hits = 3;
        };
        return counter.hits;
    }

    Object localClass(boolean b) {
        class Dummy {
            static final int LIMIT = 4;
        }
        if (b) {
            return Dummy.class;
        }
        return Dummy.LIMIT;
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// 默认方法冲突（#262，JLS §8.4.8.4 / §9.4.1.3）：两个不相关的默认方法，
    /// 或者默认方法和抽象方法同时继承。类自己覆写、父类提供具体方法、接口重新声明
    /// 默认方法、同一个默认方法只经由一条路径继承时不报。
    #[test]
    fn reports_default_method_conflicts() {
        let diags = check(
            r#"
interface D1 { default void f() { } }
interface D2 { default void f() { } }
interface A1 { void f(); }

interface DRedecl extends D1, D2 { default void f() { } }
interface DSub extends D1 { }
interface DSubRedecl extends D1 { default void f() { } }

class ProvidesConcrete { public void f() { } }
class ProvidesDefault implements D1 { }
abstract class ProvidesAbstract { public abstract void f(); }
abstract class AbstractIface implements A1 { }

class CUnrelated implements D1, D2 { }
interface IUnrelated extends D1, D2 { }
abstract class CUnrelatedAbstract implements D1, D2 { }
class COneDefault implements D1 { }

class CDefaultAbstract implements D1, A1 { }
abstract class CDefaultAbstractAbstract implements D1, A1 { }
interface IDefaultAbstract extends D1, A1 { }

interface OAbstract extends D1 { void f(); }
class PImplementsOAbstract implements OAbstract { }
abstract class PImplementsOAbstractAbstract implements OAbstract { }

class COverrides implements D1, D2 { public void f() { } }
class COverridesDefault implements D1, A1 { public void f() { } }
class CSubclassConcrete extends ProvidesConcrete implements D1, D2 { }
class CSubclassInheritsDefault extends ProvidesDefault implements D2 { }
class CSubinterface implements D1, DSub { }
class CSubinterfaceRedecl implements D1, DSubRedecl { }

class CSuperAbstract extends ProvidesAbstract implements D1 { }
abstract class ASuperAbstract extends ProvidesAbstract implements D1 { }
class CAbstractViaSuper extends AbstractIface implements D2 { }
"#,
        );
        let mut found: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::MissingImplementation | DiagnosticCode::IncompatibleDefaults
                )
            })
            .collect();
        found.sort_by(|a, b| a.1.cmp(&b.1));
        let expected = vec![
            (
                DiagnosticCode::MissingImplementation,
                "CAbstractViaSuper".to_owned(),
            ),
            (
                DiagnosticCode::MissingImplementation,
                "CDefaultAbstract".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "CDefaultAbstractAbstract".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "CSubclassInheritsDefault".to_owned(),
            ),
            (
                DiagnosticCode::MissingImplementation,
                "CSuperAbstract".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "CUnrelated".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "CUnrelatedAbstract".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "IDefaultAbstract".to_owned(),
            ),
            (
                DiagnosticCode::IncompatibleDefaults,
                "IUnrelated".to_owned(),
            ),
            (
                DiagnosticCode::MissingImplementation,
                "PImplementsOAbstract".to_owned(),
            ),
        ];
        assert_eq!(found, expected, "{found:#?}");
    }

    /// 菱形匿名类的方法按推断出的父类型检查覆写，类也要检查抽象方法是否实现（#187）。
    #[test]
    fn raw_target_diamond_anonymous_classes_use_known_default_bounds() {
        let diags = check(
            r#"
interface C<T> { int compare(T a, T b); }
interface B<T extends Number> { int compare(T a, T b); }
class Main {
    C rawBad = new C<>() { @Override public int compare(String a, String b) { return 0; } };
    B boundBad = new B<>() { @Override public int compare(Integer a, Integer b) { return 0; } };
    C rawGood = new C<>() { public int compare(Object a, Object b) { return 0; } };
    B boundGood = new B<>() { public int compare(Number a, Number b) { return 0; } };
    C<String> typedGood = new C<>() { public int compare(String a, String b) { return 0; } };
    C rawTyped = new C<String>() { public int compare(String a, String b) { return 0; } };
    C<? super String> wildcardGood = new C<>() { public int compare(String a, String b) { return 0; } };
    void accept(C<String> c) {}
    void locals() {
        var varBad = new C<>() { @Override public int compare(String a, String b) { return 0; } };
        var varGood = new C<>() { public int compare(Object a, Object b) { return 0; } };
        accept(new C<>() { public int compare(String a, String b) { return 0; } });
    }
}
"#,
        );
        let missing: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MissingImplementation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(missing, ["C<>", "B<>", "C<>"], "{diags:?}");
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::InvalidOverride)
                .count(),
            3,
            "{diags:?}"
        );
    }

    /// 经由原始类型继承时只擦除泛型类型自己的成员（JLS 4.8）：非泛型的 `Root` 声明的泛型方法签名不变，
    /// 子接口里的 default 覆写它；`Root<T>` 的则整个擦除，泛型 default 不再覆写它（javac 25 同样报错）。
    #[test]
    fn generic_default_overrides_a_member_inherited_through_a_raw_super() {
        let missing = |root: &str, own: &str, node: &str| {
            let diags = check(&format!(
                r#"
interface Visitor<X, Y> {{ void accept(X x, Y y); }}
{root}
{node}
interface Part extends Node {{
    default {own} int each(int offset, X x, Y y, Visitor<X, Y> c) {{ return offset; }}
}}
abstract class Base<T> implements Part {{}}
class Impl extends Base<String> {{
    int run() {{ return each(1, null, null, null); }}
}}
"#
            ));
            diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::MissingImplementation)
        };
        const NODE: &str = "interface Node<T> extends Root {}";
        const EACH: &str = "int each(int offset, X x, Y y, Visitor<X, Y> c);";
        let root = |params: &str| format!("interface Root {{ {params} {EACH} }}");
        assert!(!missing(&root("<X, Y>"), "<X, Y>", NODE));
        assert!(!missing(
            &root("<X extends Comparable<X>, Y>"),
            "<X extends Comparable<X>, Y>",
            NODE
        ));
        assert!(!missing(
            &format!("class Outer {{ {} }}", root("<X, Y>")),
            "<X, Y>",
            "interface Node<T> extends Outer.Root {}"
        ));
        assert!(missing(
            &root("<X extends Number, Y>"),
            "<X extends CharSequence, Y>",
            NODE
        ));
        assert!(missing(
            &format!("interface Root<T> {{ <X, Y> {EACH} }}"),
            "<X, Y>",
            "interface Node<T> extends Root<T> {}"
        ));
    }

    #[test]
    fn diamond_anonymous_class_members_are_checked() {
        let diags = check(
            r#"
interface Cmp<T> {
    int compare(T a, T b);
}

class Main {
    void m() {
        Cmp<String> weaker = new Cmp<>() {
            int compare(String a, String b) { return 0; }
        };
        Cmp<String> staticOverride = new Cmp<>() {
            static int compare(String a, String b) { return 0; }
        };
        Cmp<String> badReturn = new Cmp<>() {
            public Object compare(String a, String b) { return 0; }
        };
        Cmp<String> missing = new Cmp<>() {};
        Cmp<String> ok = new Cmp<>() {
            public int compare(String a, String b) { return 0; }
        };
    }
}
"#,
        );
        let found: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidOverride | DiagnosticCode::MissingImplementation
                )
            })
            .collect();
        let compare = "compare".to_owned();
        let anon = "Cmp<>".to_owned();
        assert_eq!(
            found,
            [
                (DiagnosticCode::InvalidOverride, compare.clone()),
                (DiagnosticCode::InvalidOverride, compare.clone()),
                (DiagnosticCode::MissingImplementation, anon.clone()),
                (DiagnosticCode::InvalidOverride, compare),
                (DiagnosticCode::MissingImplementation, anon),
            ],
            "{found:?}"
        );
    }

    /// 泛型方法的类型参数以接口的类型参数为上界（`<O extends T>`）：实现处把上界写成代换后的
    /// 类型实参，签名相同，算实现了（#740）。
    #[test]
    fn generic_method_bounded_by_class_type_argument_implements() {
        let diags = check(
            r#"
interface PostProcessor<T> {
    <O extends T> O postProcess(O object);
}

class Filter {}

class Impl implements PostProcessor<Filter> {
    public <O extends Filter> O postProcess(O filter) { return filter; }
}

class Main {
    void m() {
        PostProcessor<Filter> p = new PostProcessor<Filter>() {
            @Override
            public <O extends Filter> O postProcess(O filter) { return filter; }
        };
    }
}
"#,
        );
        let found: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidOverride | DiagnosticCode::MissingImplementation
                )
            })
            .collect();
        assert_eq!(found, [], "{found:?}");
    }

    /// 构造器体里嵌套的显式调用、枚举构造器的 `super()`、调用之前的 `return`、给 `this` 赋值
    /// 报；局部类构造器顶层的调用和 lambda 里的 `return` 不报。
    #[test]
    fn constructor_call_placement() {
        let diags = check(
            r#"
class Main {
    Main(boolean b) { if (b) super(); }
    Main(int i) { if (i > 0) return; this(true); }
    Main(Object o) { this(this == o); }
    Main() { Runnable r = () -> { return; }; class L { L() { super(); } } super(); }
    void f() { this = null; }
    enum E { A; E() { super(); } }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::MisplacedConstructorCall
                        | DiagnosticCode::MisplacedJump
                        | DiagnosticCode::StaticContext
                        | DiagnosticCode::AssignToFinal
                )
            })
            .map(|(code, _)| code.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "misplaced-constructor-call",
                "misplaced-jump",
                "static-context",
                "assign-to-final",
                "misplaced-constructor-call"
            ],
            "{diags:?}"
        );
    }

    /// JEP 513（JDK 25）：构造器序言（`super(...)` / `this(...)` 之前的语句和显式调用的实参）
    /// 里不能引用正在构造的实例。给本类没有初值的字段赋值、静态成员、外层实例的成员和
    /// lambda 之外的局部变量都合法。
    #[test]
    fn constructor_prologue_references() {
        let diags = check(
            r#"
class Base { Base(int x) {} }

class Main extends Base {
    int f;
    int initialized = 1;
    static int stat;
    void g() {}
    static void sg() {}

    Main(int x) { int y = f; super(x); }
    Main(int x, int y) { g(); super(x); }
    Main(long x) { Runnable r = () -> f; super((int) x); }
    Main(boolean x) { initialized = 1; super(0); }
    Main(double x) { this.initialized = 1; super(0); }
    Main(short x) {
        f = 1;
        this.f = 2;
        stat = 3;
        this.stat = 4;
        int local = 5;
        local = local + 1;
        super(0);
    }
    Main(byte x) {
        Base other = new Base(0);
        int y = other.hashCode();
        sg();
        super(0);
    }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["f", "g", "f", "initialized", "initialized"],
            "{diags:?}"
        );
    }

    /// #457 的 repro：字段读取、实例方法、`this`、有初值字段赋值、`super`、lambda 捕获。
    #[test]
    fn constructor_prologue_issue_457_repro() {
        let diags = check(
            r#"
class B { B(int x) { } }
class P1 extends B { int f; P1(int x) { int y = f; super(x); } }
class P2 extends B { void g() { } P2(int x) { g(); super(x); } }
class P3 extends B { P3(int x) { Object o = this; super(x); } }
class P4 extends B { int f = 1; P4(int x) { f = x; super(x); } }
class P6 extends B { P6(int x) { super.hashCode(); super(x); } }
class P7 extends B { int f2; interface I { int get(); } P7(int x) { I s = () -> f2; super(x); } }
"#,
        );
        let found: Vec<(&str, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::ConstructorPrologue | DiagnosticCode::StaticContext
                )
            })
            .map(|(code, text)| (code.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("constructor-prologue", "f"),
                ("constructor-prologue", "g"),
                ("static-context", "this"),
                ("constructor-prologue", "f"),
                ("static-context", "super"),
                ("constructor-prologue", "f2"),
            ],
            "{diags:?}"
        );
    }

    /// 序言里的合法写法：blank final 赋值、带初值的静态字段、外层实例的字段。
    #[test]
    fn constructor_prologue_legal_shapes() {
        let diags = check(
            r#"
class Base { Base(int x) {} }

class Main extends Base {
    final int blank;
    static int stat = 1;
    Main(int x) {
        blank = x;
        stat = x;
        this.stat = x;
        int local = stat;
        local++;
        super(x);
    }
}

class Outer {
    int of = 1;
    class Inner extends Base {
        Inner(int x) {
            int y = of;
            of = x;
            Outer.this.of = x;
            super(x);
        }
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::ConstructorPrologue),
            "{diags:?}"
        );
    }

    /// #591：序言里声明的局部类 / 匿名类体读外层实例字段，也是在构造前捕获正在构造的实例。
    #[test]
    fn constructor_prologue_nested_class_captures() {
        let diags = check(
            r#"
class A { A(int x) {} }
class B1 extends A { int f; B1() { Object o = new Object() { int g = f; }; super(1); } }
class B2 extends A { int f; B2() { Object o = new Object() { void m() { f++; } }; super(1); } }
class B3 extends A { int f; B3() { Object o = new Object() { void m() { B3.this.f++; } }; super(1); } }
class B4 extends A { int f; B4() { class L { void g() { f++; } } Object o = new L(); super(1); } }
class B5 extends A { int f; B5() { class L { int g = f; } Object o = new L(); super(1); } }
class B6 extends A { int f; B6() { class L { int g() { Runnable r = () -> f++; } } Object o = new L(); super(1); } }
class B7 extends A { int f; B7() { class L { int g() { return B7.this.f; } } Object o = new L(); super(1); } }
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["f", "f", "this", "f", "f", "f", "this"],
            "{diags:?}"
        );
    }

    /// #591：嵌套类自己的成员、局部变量和静态成员，以及嵌套类的 `this` 都不算引用正在
    /// 构造的实例。
    #[test]
    fn constructor_prologue_nested_class_legal_shapes() {
        let diags = check(
            r#"
class A { A(int x) {} }
class C1 extends A { int f; C1() { class L { int f; int g() { return f; } } Object o = new L(); super(1); } }
class C2 extends A { int f; C2() { class L { void g() { int f = 0; Runnable r = () -> System.out.println(f); } } Object o = new L(); super(1); } }
class C3 extends A { int f; C3() { Object o = new Object() { int g = this.hashCode(); }; super(1); } }
class C4 extends A { static int s; C4() { class L { int g() { return s; } } Object o = new L(); super(1); } }
"#,
        );
        let found: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .collect();
        assert!(found.is_empty(), "{diags:?}");
    }

    /// `Current.this` 引用正在构造的实例；`Outer.this` 指外层实例，合法。
    #[test]
    fn constructor_prologue_qualified_this() {
        let diags = check(
            r#"
class Base { Base(int x) {} }

class Self extends Base {
    int f;
    Self(int x) { Object o = Self.this; super(x); }
}

class Outer {
    int of;
    class Inner extends Base {
        Inner(int x) { Object o = Outer.this; super(x); }
    }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["this"], "{diags:?}");
    }

    #[test]
    fn constructor_prologue_implicit_inner_instantiation() {
        let diags = check(
            r#"
class Base { Base(Object x) {} class ParentInner {} }

class Main extends Base {
    class Inner {}
    static class Nested {}
    Main() { super(new Inner()); }
    Main(int x) { this(new Inner()); }
    Main(Object x) { super(x); }
    Main(long x) { Object o = new Inner(); super(o); }
    Main(Main other) { super(other.new Inner()); }
    Main(boolean x) { super(new Nested()); }
    Main(double x) { super((java.util.function.Supplier<Inner>) () -> new Inner()); }
    Main(char x) { super(new Object() { class Own {} Object o = new Own(); }); }
    Main(byte x) { super(null); Object o = new Inner(); }
    Main(short x) { class Inner {} Object o = new Inner(); super(o); }
    Main(float x) { Object o = new ParentInner(); super(o); }
    Main(String x) { Object o = new ParentInner() {}; super(o); }
}

class Outer {
    class Other {}
    class Child extends Base {
        Child() { super(new Other()); }
    }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "Inner",
                "Inner",
                "Inner",
                "Inner",
                "ParentInner",
                "ParentInner"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn constructor_arguments_implicit_inner_instantiation_java21() {
        let source = r#"
class Base { Base(Object x) {} }
class Main extends Base {
    class Inner {}
    static class Nested {}
    Main() { super(new Inner()); }
    Main(int x) { this(new Inner()); }
    Main(Object x) { super(x); }
    Main(Main other) { super(other.new Inner()); }
    Main(boolean x) { super(new Nested()); }
    Main(double x) { super((java.util.function.Supplier<Inner>) () -> new Inner()); }
    Main(char x) { super(new Object() { class Own {} Object o = new Own(); }); }
}
"#;
        let diags = check_fixture(test_fixture::fixture_with_level(source, 21));
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["Inner", "Inner", "Inner"], "{diags:?}");
    }

    #[test]
    fn constructor_arguments_nested_anonymous_inner_classes() {
        let source = r#"
class Base {
    Base(Object x) {}
    class ParentInner {}
}
class Main extends Base {
    class Inner {}
    static class Nested {}
    Main() { super(new Object() { Object x = new Inner(); }); }
    Main(int x) { super(new Object() { Object f() { return new Inner(); }}); }
    Main(char x) { super(new Object() {{ Object y = new Inner(); }}); }
    Main(long x) { super(new Object() { Object y = new ParentInner(); }); }
    Main(boolean x) { super(new Object() { class Own {} Object y = new Own(); }); }
    Main(float x) { super(new Base(null) { Object y = new ParentInner(); }); }
    Main(Main other) { super(new Object() { Object y = other.new Inner(); }); }
    Main(short x) { super(new Object() { Object y = new Nested(); }); }
}
class Enclosing {
    class Other {}
    class Child extends Base {
        Child() { super(new Object() { Object y = new Other(); }); }
    }
}
"#;
        let diags = check_fixture(test_fixture::fixture_with_level(source, 21));
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["Inner", "Inner", "Inner", "ParentInner"],
            "{diags:?}"
        );
    }

    #[test]
    fn constructor_arguments_inherited_and_anonymous_inner_classes() {
        let source = r#"
class Parent {
    Parent(Object x) {}
    class Inherited {}
    static class Nested {}
}

class Child extends Parent {
    class Own {}
    Child() { super(new Inherited()); }
    Child(int x) { super(new Parent.Inherited()); }
    Child(long x) { super(new Inherited() {}); }
    Child(double x) { super(new Own() {}); }
    Child(Child other) { super(other.new Own() {}); }
    Child(Parent other) { super(other.new Inherited() {}); }
    Child(boolean x) { super(new Nested()); }
}

class Outer extends Parent {
    Outer() { super(null); }
    class Current extends Parent {
        Current() { super(new Inherited()); }
        Current(int x) { super(Outer.this.new Inherited()); }
    }
    class Different {
        Different() { this(new Inherited()); }
        Different(Object o) {}
    }
    class DifferentAnonymous extends Parent {
        DifferentAnonymous() { super(Outer.this.new Inherited() {}); }
    }
}

class SeparateOuter {
    class Other {}
    class Current extends Parent {
        Current() { super(new Other() {}); }
    }
}
class GenericBase<T> {
    GenericBase(Object o) {}
    class Inner<U> {}
}
class GenericChild extends GenericBase<String> {
    GenericChild() { super(new Inner<Integer>() {}); }
    GenericChild(int x) { super(new Inner<Integer>()); }
    GenericChild(GenericBase<String> other) { super(other.new Inner<Integer>() {}); }
}
class Hides extends GenericBase<String> {
    static class Inner<U> {}
    Hides() { super(new Inner<Integer>()); }
}
"#;
        let diags = check_fixture(test_fixture::fixture_with_level(source, 21));
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ConstructorPrologue)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "Inherited",
                "Parent.Inherited",
                "Inherited",
                "Own",
                "Inherited",
                "Inner<Integer>",
                "Inner<Integer>"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn constructor_prologue_incomplete_inner_creation() {
        let diags = check(
            r#"
class Base { Base(Object x) {} }
class Main extends Base {
    class Inner {}
    Main() { super(new Inner( }
    Main(int x) { super(new Unknown()); }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::ConstructorPrologue),
            "{diags:?}"
        );
    }

    /// #458：序言里的赋值参与 blank final 的重复赋值分析（`this(...)` 之后算可能已赋值）。
    #[test]
    fn blank_final_assignments_in_constructor_prologue() {
        let diags = check(
            r#"
class Base { Base(int x) {} }

class BF { BF(int x) { } }
class Q6 extends BF {
    final int fg;
    Q6(int x) { fg = x; super(x); fg = x + 1; }
}
class Q5 extends BF {
    final int ff;
    Q5(int x) { ff = x; ff = x + 1; super(x); }
}

class Clean extends Base {
    final int f;
    Clean(int x) { f = x; super(x); }
}

class Delegated extends Base {
    final int f;
    Delegated() { this(1); f = 2; }
    Delegated(int n) { f = n; super(0); }
}

class LocalAfterThis extends Base {
    LocalAfterThis(int x) {
        final int y;
        this();
        y = 1;
        System.out.println(y);
    }
    LocalAfterThis() { super(0); }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["fg", "ff", "f"], "{diags:?}");
    }

    /// #618：序言里先给 blank final 赋值、再 `this(...)` 委托时，被委托的构造器可能
    /// 再赋一次，javac 报 "might already have been assigned"。
    #[test]
    fn blank_final_assigned_before_this_delegation() {
        let diags = check(
            r#"
class Main {
    static class Repro {
        final int f;
        Repro() { f = 1; this(2); }
        Repro(int x) { f = x; }
    }

    static class CleanInitializerThenDelegate {
        final int f;
        { f = 1; }
        CleanInitializerThenDelegate() { this(2); }
        CleanInitializerThenDelegate(int x) { }
    }

    static class CleanDelegateOnly {
        final int f;
        CleanDelegateOnly() { this(1); }
        CleanDelegateOnly(int x) { f = x; }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["this(2)"], "{diags:?}");
    }

    #[test]
    fn blank_final_nested_constructor_delegation() {
        let diags = check(
            r#"
class MissingNested {
    final int f;
    MissingNested() { class Local { Local() { this(1); } Local(int x) {} } }
}
class MissingLambda {
    final int f;
    MissingLambda() {
        Runnable r = () -> { class Local { Local() { this(1); } Local(int x) {} } };
    }
}
class MissingAnonymous {
    final int f;
    MissingAnonymous() {
        Object a = new Object() { void m() { class Local { Local() { this(1); } Local(int x) {} } } };
    }
}
class MissingSuper {
    final int f;
    MissingSuper() { super(); class Local { Local() { this(1); } Local(int x) {} } }
}
class Outer { class Base {} }
class MissingQualifiedSuper extends Outer.Base {
    final int f;
    MissingQualifiedSuper(Outer o) { o.super(); class Local { Local() { this(1); } Local(int x) {} } }
}
class DuplicateInitializer {
    final int f;
    { f = 1; }
    DuplicateInitializer() { class Local { Local() { this(1); } Local(int x) {} } f = 2; }
}
class DuplicateDirect {
    final int f;
    DuplicateDirect() { this(1); class Local { Local() { this(1); } Local(int x) {} } f = 2; }
    DuplicateDirect(int x) { f = x; }
}
"#,
        );
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
                .count(),
            5,
            "{diags:?}"
        );
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
                .count(),
            2,
            "{diags:?}"
        );

        let clean = check(
            r#"
class AssignedNested {
    final int f;
    AssignedNested() { class Local { Local() { this(1); } Local(int x) {} } f = 1; }
}
class AssignedInitializer {
    final int f;
    { f = 1; }
    AssignedInitializer() { class Local { Local() { this(1); } Local(int x) {} } }
}
class DirectDelegate {
    final int f;
    DirectDelegate() { this(1); class Local { Local() { this(1); } Local(int x) {} } }
    DirectDelegate(int x) { f = x; }
}
class FlexibleDelegate {
    final int f;
    FlexibleDelegate() { int n = 1; this(n); }
    FlexibleDelegate(int x) { f = x; }
}
class Outer { class Base {} }
class QualifiedSuper extends Outer.Base {
    final int f;
    QualifiedSuper(Outer o) { o.super(); class Local { Local() { this(1); } Local(int x) {} } f = 1; }
}
class NestedSuper {
    final int f;
    NestedSuper() { class Local { Local() { super(); } } f = 1; }
}
"#,
        );
        assert!(
            !clean.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::UninitializedFinalField | DiagnosticCode::AssignToFinal
            )),
            "{clean:?}"
        );
    }

    #[test]
    fn blank_final_reads_in_anonymous_initializers() {
        let diags = check(
            r#"
class FieldRead {
    final int fieldRead;
    FieldRead() { Object a = new Object() { int x = fieldRead; }; fieldRead = 1; }
}
class BlockRead {
    final int blockRead;
    BlockRead() { Object a = new Object() { { System.out.println(blockRead); } }; blockRead = 1; }
}
class StaticRead {
    static final int staticRead;
    static { Object a = new Object() { static int x = staticRead; }; staticRead = 1; }
}
class NestedRead {
    final int nestedRead;
    NestedRead() {
        Object a = new Object() { Object x = new Object() { int y = nestedRead; }; };
        nestedRead = 1;
    }
}
class LambdaRead {
    final int lambdaRead;
    LambdaRead() {
        Object a = new Object() { Runnable r = () -> System.out.println(lambdaRead); };
        lambdaRead = 1;
    }
}
class Recovery {
    final int recovery;
    Recovery() {
        Object a = new Object() { int x = recovery; int y = recovery; };
        Object b = new Object() { int x = recovery; };
    }
}
class QualifiedRead {
    final int qualifiedRead;
    QualifiedRead() {
        Object a = new Object() { int x = QualifiedRead.this.qualifiedRead; int y = qualifiedRead; };
        qualifiedRead = 1;
    }
}
class InheritedRead {
    final int inheritedRead;
    InheritedRead() {
        Object a = new InheritedRead(1) { int x = this.inheritedRead; };
        inheritedRead = 1;
    }
    InheritedRead(int i) { inheritedRead = i; }
}
class StaticThisRead {
    static final int staticThisRead;
    static { Object a = new StaticThisRead() { int x = this.staticThisRead; }; staticThisRead = 1; }
}
class StaticOrder {
    static final int staticOrder;
    static { Object a = new Object() { int x = staticOrder; static int y = staticOrder; }; staticOrder = 1; }
}
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            [
                "fieldRead",
                "blockRead",
                "staticRead",
                "nestedRead",
                "lambdaRead",
                "recovery",
                "qualifiedRead",
                "inheritedRead",
                "staticThisRead",
                "staticOrder"
            ],
            "{diags:?}"
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::UninitializedFinalField),
            "{diags:?}"
        );

        let clean = check(
            r#"
class Valid {
    final int f;
    Valid() {
        class Local {
            int x = f;
            Local() { System.out.println(f); }
            Runnable r = () -> System.out.println(f);
            { System.out.println(f); }
        }
        new Local();
        Object first = new Object() { int method() { return f; } };
        Object second = new Object() { int x = Valid.this.f; };
        Object third = new Object() { int f = 1; int x = f; };
        Object fourth = new Object() { Object m() { return new Object() { int x = f; }; } };
        Object fifth = new Valid(1) { int m() { return f; } };
        Object sixth = new Object() { Runnable m() { return () -> System.out.println(f); } };
        f = 1;
        Object seventh = new Object() { int x = f; };
    }
    Valid(int i) { f = i; }
}
class ArgumentAssignment {
    final int f;
    ArgumentAssignment() { Object a = new Parent(f = 1) { int x = f; }; }
}
class Parent { Parent(int x) {} }
class StaticValid {
    static final int f;
    static { Object a = new Object() { static int x = StaticValid.f; }; f = 1; }
}
class StaticArgumentAssignment {
    static final int f;
    static { Object a = new Parent(f = 1) { static int x = f; }; }
}
"#,
        );
        assert!(
            !clean.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::UninitializedVariable | DiagnosticCode::UninitializedFinalField
            )),
            "{clean:?}"
        );

        let recovery = check(
            r#"
class LambdaMissing {
    final int f;
    LambdaMissing() {
        Object a = new Object() { Runnable r = () -> System.out.println(f); };
    }
}
class ConditionalMissing {
    final int f;
    ConditionalMissing(boolean b) {
        Object a = new Object() { { if (b) System.out.println(f); } };
    }
}
class StaticContextOnly {
    final int f;
    StaticContextOnly() { Object a = new Object() { static Object x = new Object() { int y = f; }; }; f = 1; }
}
class UnrelatedAssignment {
    final int f;
    UnrelatedAssignment() { Object a = new Object() { final int f; { f = 1; } }; }
}
class LambdaUnrelatedAssignment {
    final int f;
    LambdaUnrelatedAssignment() {
        Object a = new Object() { Runnable r = () -> System.out.println(f); int x; { x = 1; } };
    }
}
"#,
        );
        assert_eq!(
            recovery
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
                .count(),
            3,
            "{recovery:?}"
        );
        assert_eq!(
            recovery
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
                .count(),
            4,
            "{recovery:?}"
        );
    }

    /// #628：构造器里的 lambda 给 blank final 字段赋值：lambda 可能不执行（字段仍未
    /// 初始化），也可能执行多次（重复赋值），javac 两条都报。
    #[test]
    fn blank_final_assignment_in_constructor_lambda() {
        let diags = check(
            r#"
class Main {
    static class L1 {
        final int x;
        L1() { Runnable r = () -> { x = 1; }; }
    }

    static class ReadInside {
        final int x;
        ReadInside() { Runnable r = () -> { int y = x; }; x = 1; }
    }

    static class AssignedBeforeLambda {
        final int x;
        AssignedBeforeLambda() { x = 1; Runnable r = () -> { int y = x; }; }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["x"], "{diags:?}");
        let uninit_fields: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedFinalField)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uninit_fields, ["}"], "{diags:?}");
        let uninit_reads: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UninitializedVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uninit_reads, ["x"], "{diags:?}");
    }

    /// #636：构造器里通过别的实例给 final 字段赋值也是非法的，只有简单名 / `this.x` 例外。
    #[test]
    fn final_field_assignment_through_another_instance() {
        let diags = check(
            r#"
class Main {
    static class FF1 {
        final int c;
        FF1() { c = 1; }
        FF1(FF1 o) { o.c = 2; }
    }

    static class FF2 {
        final int c;
        FF2() { c = 1; }
        FF2(FF2 o) { FF2 x = o; x.c = 2; }
    }

    static class Clean {
        final int c;
        Clean() { this.c = 1; }
        Clean(Clean o) { this(); }
    }
}
"#,
        );
        let assigns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::AssignToFinal)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(assigns, ["c", "c"], "{diags:?}");
    }

    /// lambda 写在没有目标类型的位置（运算符的操作数、调用的接收者）报；赋值、实参、返回值、
    /// 类型转换里的 lambda 不报。
    #[test]
    fn misplaced_lambdas() {
        let diags = check(
            r#"
class Main {
    void f(Runnable r) {
        int n = 1 + (() -> 1);
        String s = (() -> "") .toString();
        Runnable ok = () -> {};
        f(() -> {});
        Object o = (Runnable) () -> {};
        yield(() -> {}).run();
        -(() -> 1);
    }
    Runnable yield(Runnable r) { return r; }
}
"#,
        );
        let found = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MisplacedLambda)
            .count();
        assert_eq!(found, 2, "{diags:?}");
    }

    #[test]
    fn no_false_errors_from_type_name_lookup() {
        let errors = errors_in_all_files(
            r#"
//- /lib/Table.java
package lib;

public class Table {
    // 私有的成员类型不被继承，也挡住了更上层的同名类型
    private static class Entry { }
    Object first() { return new Entry(); }
}
//- /lib/Hidden.java
package lib;

// 包私有：`import lib.*` 带不进它
class Shape { }
//- /lib/Tree.java
package lib;

public interface Tree {
    enum Kind { LEAF }
}
//- /lib/Node.java
package lib;

public class Node implements Tree {
    public static class Leaf extends Node { }
}
//- /app/Kinds.java
package app;

public class Kinds {
    public enum Kind { VAL, ERR }
}
//- /app/Shape.java
package app;

public class Shape {
    public int sides() { return 3; }
}
//- /app/Main.java
package app;

import lib.*;
import lib.Node.*;
import static app.Kinds.*;

class Main {
    static final class Entry {
        int version() { return 1; }
    }

    static final class Cache extends Table {
        int read(Object item) {
            var entry = (Entry) item;
            return entry.version();
        }
    }

    class Inner {
        int size() { return 2; }
    }

    int imports(Shape shape, Leaf leaf) {
        // `Kind` 来自静态 import：`lib.Node.*` 不带进 Node 继承来的 `Tree.Kind`
        Kind kind = Kind.ERR;
        return shape.sides() + (kind == Kind.VAL ? 1 : 0) + leaf.hashCode();
    }

    int qualifiedNew(Main outer) {
        Main.Inner inner = outer.new Inner();
        return inner.size();
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn no_false_errors_from_flow_analysis() {
        let errors = errors_in_all_files(
            r#"
import java.io.IOException;

class Main {
    static final boolean DEBUG = false;

    int labeled(int[] xs) {
        outer:
        for (;;) {
            for (int x : xs) {
                if (x > 0) {
                    break outer;
                }
                if (x < 0) {
                    return x;
                }
            }
        }
        return 0;
    }

    int endless(int[] xs) {
        scan:
        for (;;) {
            inner:
            for (int x : xs) {
                if (x == 0) continue scan;
                if (x == 1) break inner;
                return x;
            }
        }
    }

    int sharedSwitchScope(int tag) {
        switch (tag) {
            case 1:
                int width = 2;
                return width;
            case 2:
                width = 3;
                return width;
            default:
                return 0;
        }
    }

    int constantCondition(int n) {
        int pos;
        if (DEBUG) {
            pos = n;
        }
        try {
            n++;
        } finally {
            if (DEBUG) {
                n += pos;
            }
        }
        return n;
    }

    int assignedOrThrown(int code) throws IOException {
        int[] values;
        try {
            values = load(code);
        } catch (IOException e) {
            switch (code) {
                case 1:
                case 2:
                    throw new IllegalStateException();
                default:
                    throw e;
            }
        }
        return values.length;
    }

    int[] load(int code) throws IOException {
        if (code < 0) throw new IOException();
        return new int[code];
    }

    int arrays(byte[] key) {
        byte[] copy = key.clone();
        Object[] boxes = new Object[] { copy }.clone();
        return copy.length + boxes.length;
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn no_false_errors_from_generic_inference() {
        let errors = errors_in_all_files(
            r#"
import java.util.List;
import java.util.Map;
import java.util.Optional;

class Box<T> {
    T value;
}

class Main {
    static <V> V pick(Box<?> hint, Box<? extends V> typed, V fallback) { return fallback; }

    int size() { return 1; }

    // 第一个实参是 `Box<?>`，不提供信息；V 要由后面的实参定出来
    int wildcardFirst(Box<?> any, Box<Main> typed) {
        return pick(any, typed, this).size();
    }

    // 接收者是不带实参的泛型类：返回类型靠目标类型推断，这里不能当成 Object
    String rawReceiverMethodRef(List<Map.Entry<String, Integer>> entries) {
        return entries.stream().map(Map.Entry::getKey).findFirst().orElse("none");
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// 泛型推断测试用的最小声明：收集器、流、带通配符界的接收者。
    const INFERENCE_STUBS: &str = r#"
import java.util.*;
import java.util.function.*;

interface Collector<T, A, R> {}

class Collectors {
    static <T> Collector<T, ?, List<T>> toList() { return null; }
    static <T, K, A, D> Collector<T, ?, Map<K, D>> groupingBy(
            Function<? super T, ? extends K> classifier,
            Collector<? super T, A, D> downstream) { return null; }
    static Collector<CharSequence, ?, String> joining(CharSequence delimiter) { return null; }
    static Collector<CharSequence, ?, String> joining(
            CharSequence delimiter, CharSequence prefix, CharSequence suffix) { return null; }
}

class Flow<T> {
    <R> R collect(Collector<? super T, ?, R> collector) { return null; }
    <R> Flow<R> map(Function<? super T, ? extends R> mapper) { return null; }
    List<T> toList() { return null; }
}

interface Fn<T, R> {
    R apply(T t);
    default <V> Fn<T, V> andThen(Fn<? super R, ? extends V> after) { return null; }
    default <V> Fn<V, R> compose(Fn<? super V, ? extends T> before) { return null; }
}

class Fut<T> {
    static <U> Fut<U> supplyAsync(Supplier<U> supplier) { return null; }
    <U> Fut<U> thenApply(Function<? super T, ? extends U> fn) { return null; }
}

interface Sink<E> {
    boolean addAll(Collection<? extends E> c);
}

class MapSink<K, V> {
    void putAll(Map<? extends K, ? extends V> m) {}
}

class Joiner {
    static String join(CharSequence delimiter, CharSequence... elements) { return ""; }
    static String join(CharSequence delimiter, Iterable<? extends CharSequence> elements) { return ""; }
}

class Maps {
    static <K, V> Map<K, V> of(K k, V v) { return null; }
    static <K, V> Map<K, V> of() { return null; }
}

class Sets {
    static <T> Set<T> of(T... elements) { return null; }
}
"#;

    /// #464：调用链的结果类型是对的，但没和赋值目标比较。目标类型只差一个可以放宽的
    /// 类型实参时不报（`List<Object>` 收 `List<String>`，javac 接受）。
    #[test]
    fn checks_generic_call_chain_results_against_the_assignment_target() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
class Main {{
    void m(Flow<String> flow, Fn<String, Integer> f, Fn<Integer, String> g) {{
        List<Integer> a = flow.collect(Collectors.toList());
        Fut<String> b = Fut.supplyAsync(() -> "a").thenApply(x -> x.length() + 1);
        Fn<Integer, Integer> c = f.andThen(g).andThen(f);
        Fn<Integer, String> d = f.andThen(g).compose(f);
        List<Integer> e = flow.map(x -> List.of(x)).toList();
        List<String> ok1 = flow.collect(Collectors.toList());
        List<Object> ok2 = flow.collect(Collectors.toList());
        Fut<Integer> ok3 = Fut.supplyAsync(() -> "a").thenApply(x -> x.length());
        Fn<String, Integer> ok4 = f.andThen(g).andThen(f);
        System.out.println("" + a + b + c + d + e + ok1 + ok2 + ok3 + ok4);
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 5, "{diags:?}");
    }

    /// #465：`groupingBy` 的分类器 lambda 形参来自流的元素类型，不是下游收集器的
    /// 输入类型（`joining()` 的 `CharSequence`）。
    #[test]
    fn grouping_by_classifier_uses_the_stream_element_type() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
class Main {{
    void m(Flow<String> flow) {{
        Map<String, String> a = flow.collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining(",")));
        Map<String, String> b = flow.collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining("", "[", "]")));
        Map<Integer, String> bad = flow.collect(Collectors.groupingBy(s -> s.substring(0, 1), Collectors.joining(",")));
        System.out.println("" + a + b + bad);
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 1, "{diags:?}");
    }

    /// #757：`toMap(k, identity(), (a, b) -> a, LinkedHashMap::new)` 里合并函数的 lambda 形参
    /// 是还没推出来的 `U`，它的结果也只是 `U`，不能拿来把 `U` 定成它自己；`U` 要由
    /// `identity()` 推出来，构造器引用才能参数化成 `HashMap<String, User>`。
    /// `toCollection(ArrayList::new)` 的 `T` 只能由外层 `collect` 的目标类型给出，构造器引用
    /// 要等它定下来，不能先定成原始类型。
    #[test]
    fn constructor_ref_collectors_wait_for_pending_type_arguments() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
interface BinaryOperator<T> {{ T apply(T a, T b); }}
class Colls {{
    static <T, C extends Collection<T>> Collector<T, ?, C> toCollection(Supplier<C> factory) {{ return null; }}
    static <T, K, U, M extends Map<K, U>> Collector<T, ?, M> toMap(
            Function<? super T, ? extends K> keyMapper,
            Function<? super T, ? extends U> valueMapper,
            BinaryOperator<U> merge,
            Supplier<M> mapFactory) {{ return null; }}
}}
class Fns {{ static <T> Function<T, T> identity() {{ return null; }} }}
class User {{ String getName() {{ return ""; }} }}
class Main {{
    void m(Flow<User> flow) {{
        User a = flow.collect(Colls.toCollection(ArrayList::new)).get(0);
        User b = flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new)).get("");
        User c = flow.collect(Colls.toMap(User::getName, u -> u, (x, y) -> y, HashMap::new)).get("");
        HashMap<String, User> d = flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new));
        String bad1 = flow.collect(Colls.toCollection(ArrayList::new)).get(0);
        String bad2 = flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new)).get("");
        HashMap<String, String> bad3 = flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new));
        System.out.println("" + a + b + c + d + bad1 + bad2 + bad3);
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "flow.collect(Colls.toCollection(ArrayList::new)).get(0)",
                "flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new)).get(\"\")",
                "flow.collect(Colls.toMap(User::getName, Fns.identity(), (x, y) -> x, HashMap::new))",
            ],
            "{diags:?}"
        );
    }

    /// A parameter type `Cmp<? super T>` accepts `Cmp<? super Integer>`: the argument only
    /// bounds `T` from above, and that bound is resolved at the end of the call. While
    /// applicability was decided the parameter was still `Cmp<? super T>`, so the fixed-arity
    /// overload counted as inapplicable and the varargs overload was chosen. javac picks the
    /// fixed-arity overload: `T` is the argument's bound, or the target type where it is narrower.
    #[test]
    fn contra_variant_parameter_is_applicable_before_its_upper_bound_resolves() {
        let diags = without_unused(check(
            r#"
interface Cmp<T> { int compare(T a, T b); }
interface Sorted<T> { }

class Sets {
    static <T> Sorted<T> of() { return null; }
    static <T> Sorted<T> of(Cmp<? super T> comparator) { return null; }
    static <T> Sorted<T> of(T... items) { return null; }
}

class Main {
    Sorted<Integer> f(Cmp<? super Integer> comparator) {
        return Sets.of(comparator);
    }
    void g(Cmp<? super Integer> comparator) {
        Sorted<Integer> a = Sets.of(comparator);
        Cmp<Object> byObject = null;
        Sorted<String> b = Sets.of(byObject);
        Cmp<? super Number> byNumber = null;
        Sorted<Integer> c = Sets.of(byNumber);
        Sorted<String> d = Sets.of("a", "b");
    }
}
"#,
        ));
        assert_eq!(diags, [(DiagnosticCode::Unchecked, "items".into())]);
    }

    /// The upper bound the argument gives still has to be met: a target type outside it is
    /// reported, and so is another argument that does not fit under it. javac rejects all three.
    #[test]
    fn contra_variant_upper_bound_is_still_checked() {
        let diags = without_unused(check(
            r#"
interface Cmp2<T> { int compare(T a, T b); }
interface Ordered2<T> { }

class Sets2 {
    static <T> Ordered2<T> of(Cmp2<? super T> comparator) { return null; }
    static <T> Ordered2<T> of(T... items) { return null; }
    static <T> Ordered2<T> withItems(Cmp2<? super T> comparator, java.util.List<T> items) { return null; }
}

class Main2 {
    void f(Cmp2<? super Integer> comparator) {
        Ordered2<String> asString = Sets2.of(comparator);
        Ordered2<CharSequence> asChars = Sets2.of(comparator);
        Ordered2<Integer> same = Sets2.withItems(comparator, java.util.List.of(1));
        Ordered2<Integer> mixed = Sets2.withItems(comparator, java.util.List.of("x"));
    }
}
"#,
        ));
        let reported: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            reported,
            [
                (DiagnosticCode::Unchecked, "items"),
                (DiagnosticCode::TypeMismatch, "Sets2.of(comparator)"),
                (DiagnosticCode::TypeMismatch, "Sets2.of(comparator)"),
                (DiagnosticCode::ArgumentMismatch, "withItems"),
            ],
            "{diags:?}"
        );
    }

    /// #466：泛型方法引用（`List::of`）的元素类型由流的元素类型推断，`toList()` 得到
    /// `List<List<String>>` 而不是 `List<?>`。
    #[test]
    fn generic_method_reference_element_type_comes_from_the_stream() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
class Main {{
    void m(Flow<String> flow) {{
        List<List<String>> a = flow.map(List::of).toList();
        List<Set<String>> b = flow.map(Sets::of).toList();
        List<Integer> bad = flow.map(List::of).toList();
        System.out.println("" + a + b  + bad);
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 1, "{diags:?}");
    }

    /// #467：实参本身是调用时，形参（代换后）的通配符界也要检查。
    #[test]
    fn wildcard_bounds_are_checked_for_call_arguments() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
class Main {{
    void m(Sink<String> sink, MapSink<String, Integer> sinkMap) {{
        sink.addAll(List.of(1));
        sinkMap.putAll(Maps.of(1, 2));
        Joiner.join(",", List.of(1, 2));
        Joiner.join(",", new ArrayList<Object>());
        sink.addAll(List.of("a"));
        sink.addAll(List.of());
        sinkMap.putAll(Maps.of("a", 1));
        Joiner.join(",", List.of("a"));
        Joiner.join(",", List.of());
        Joiner.join(",", new ArrayList<String>());
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["addAll", "putAll", "join", "join"],
            "{diags:?}"
        );
    }

    /// 菱形构造作实参，形参是有上界的方法类型变量（`<T extends Collection<String>> T f(T)`）：
    /// 菱形的类型实参由形参推断，`new TreeSet<>(Comparator<CharSequence>)` 推成
    /// `TreeSet<String>`，不能按构造器实参得到的 `TreeSet<CharSequence>` 判断违反上界。javac 编译通过。
    #[test]
    fn diamond_argument_is_inferred_against_the_bounded_parameter() {
        let diags = check(
            r#"
public class Main {
    static class Base {}
    static class Sub extends Base {}
    interface Cmp<T> {}
    interface Coll<E> { void add(E e); }
    static class Tree<E> implements Coll<E> {
        Tree(Cmp<? super E> cmp) {}
        public void add(E e) {}
    }

    static <T extends Coll<Sub>> T findAll(Sub s, T collection) {
        collection.add(s);
        return collection;
    }

    Coll<Sub> f(Cmp<Base> cmp) {
        return findAll(new Sub(), new Tree<>(cmp));
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 菱形构造选中 `Req(MV<String, String>, ...)` 而不是 `Req(T, ...)`：`T` 由目标类型定成
    /// `Void`，不能按 `T = H` 报类型不匹配。javac 编译无警告。
    #[test]
    fn diamond_overload_choice_does_not_fix_the_type_argument() {
        let diags = check(
            r#"
import java.util.HashMap;

public class Main {
    interface MV<K, V> extends java.util.Map<K, V> {}

    static class H extends HashMap<String, String> implements MV<String, String> {}

    static class Req<T> {
        Req(T body, String method, String url) {}
        Req(MV<String, String> headers, String method, String url) {}
    }

    void f() {
        H h = new H();
        Req<Void> r = new Req<>(h, "GET", "u");
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert!(mismatches.is_empty(), "{diags:?}");
    }

    /// #110：构造器重载决议只在调用点可访问的构造器里选（JLS 15.9.3 / 15.12.2.1）。
    /// 别的顶层类的私有构造器即使形参更具体也不能被选中；`super(...)` 同样如此。
    #[test]
    fn constructor_resolution_skips_inaccessible_overloads() {
        let text = r#"
class C {
    private C(String s) {}
    public C(Object o) {}
}
class Sub extends C {
    Sub() { super("x"); }
}
class D {
    private D(int i) {}
    public D(long l) {}
}
class V {
    private V() {}
    public V(int... xs) {}
}
class Use {
    Object a = new C("x");
    Object b = new D(1);
    Object c = new V();
}
"#;
        let diags = check(text);
        assert!(diags.is_empty(), "{diags:?}");

        let fx = fixture(text);
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        // 声明里的构造器：按类和形参声明文本找
        let declared = |class: &str, param: &str| -> hir::Definition {
            let decl = root
                .descendants()
                .filter_map(ast::ConstructorDecl::cast)
                .find(|ctor| {
                    ctor.name().is_some_and(|name| name.text() == class)
                        && ctor
                            .param_list()
                            .is_some_and(|list| list.params().any(|p| p.syntax().text() == param))
                })
                .unwrap_or_else(|| panic!("没有 {class}({param})"));
            hir::Definition::Method(
                sema.method_of_decl(file, decl.syntax())
                    .unwrap_or_else(|| panic!("{class}({param}) 不是方法声明")),
            )
        };
        // `new C("x")` 里类名引用的解析结果
        let selected = |class: &str| -> hir::Definition {
            let new = root
                .descendants()
                .filter_map(ast::NewExpr::cast)
                .find(|new| {
                    matches!(new.ty(), Some(ast::Type::ClassType(ty)) if ty
                        .name_ref()
                        .is_some_and(|name| name.text() == class))
                })
                .unwrap_or_else(|| panic!("没有 new {class}"));
            let Some(ast::Type::ClassType(ty)) = new.ty() else {
                panic!("不是类类型");
            };
            let name = ty.name_ref().expect("类名");
            sema.classify_name_ref(file, &name)
                .unwrap_or_else(|| panic!("new {class} 没有解析结果"))
        };

        assert_eq!(selected("C"), declared("C", "Object o"));
        assert_eq!(selected("D"), declared("D", "long l"));
        assert_eq!(selected("V"), declared("V", "int... xs"));

        let super_call = root
            .descendants()
            .filter_map(ast::ExplicitConstructorCall::cast)
            .find(ast::ExplicitConstructorCall::is_super)
            .expect("没有 super(...)");
        let target = super_call.target().expect("super 目标");
        assert_eq!(
            sema.explicit_constructor_target(file, target.syntax()),
            Some(declared("C", "Object o"))
        );
    }

    /// #150：`var e = new BEnt<>(...)` 里只被自引用上界（`P extends Prop<P>`）约束的类型参数
    /// 不能留成未知：后面的泛型调用要按 `BEnt<Person, ?>` 推出 `Person` 而不是 `Object`。
    #[test]
    fn self_referential_diamond_parameter_is_bounded() {
        let text = r#"
interface Prop<P extends Prop<P>> {}
interface Ent<T, P extends Prop<P>> {}
class TI<S> { static <S> TI<S> of(Class<S> c) { return null; } }
class BEnt<T, P extends Prop<P>> implements Ent<T, P> { BEnt(TI<T> t) {} }
class Person { String name; }
interface Inst { <T, E extends Ent<? extends T, P>, P extends Prop<P>> T create(E e); }

class Use {
    String f(Inst i) {
        var e = new BEnt<>(TI.of(Person.class));
        return i.create(e).name;
    }
}
"#;
        let diags = check(text);
        assert!(diags.is_empty(), "{diags:?}");

        let fx = fixture(text);
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        let create = root
            .descendants()
            .filter_map(ast::MethodCall::cast)
            .find(|call| call.name_ref().is_some_and(|name| name.text() == "create"))
            .expect("没有 i.create(e)");
        let ty = sema
            .type_of_expr(file, &ast::Expr::MethodCall(create))
            .expect("i.create(e) 没有类型");
        assert_eq!(ty.display(&fx.db).to_string(), "Person");
    }

    /// `Consumer<?>` 交给 `Consumer<? super K1>`（`K1` 是被调用方法还没推断的类型变量）：
    /// JLS 18.2.3 由 `CAP#1 <: ? super K1` 得到 `K1 <: CAP#1`，取 `K1 = CAP#1` 就适用。javac 编译通过。
    /// 只看和类型、重载决议有关的诊断，忽略未使用变量之类的风格提示。
    fn type_diags(diags: Vec<(DiagnosticCode, String)>) -> Vec<(DiagnosticCode, String)> {
        diags
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::AmbiguousCall
                        | DiagnosticCode::TypeArgOutOfBounds
                        | DiagnosticCode::UnresolvedMethod
                        | DiagnosticCode::UnresolvedName
                        | DiagnosticCode::UnresolvedType
                        | DiagnosticCode::BadOperand
                )
            })
            .collect()
    }

    #[test]
    fn wildcard_class_bounds_check_intersections_and_lower_bounds() {
        let diags = type_diags(check(
            r#"
class Root {}
class Other {}
final class Closed extends Root {}
interface Marker {}
interface G<T> {}
interface A extends G<Root> {}
interface B extends G<Other> {}

class Box<T extends Root> {}
class ClosedBox<T extends Closed> {}
class IBox<T extends A> {}
class GBox<T extends G<? extends Root>> {}
class Pair<T, U extends T> {}
class Use {
    Box<? extends Other> wrongUpper;
    Box<? super Other> wrongLower;
    Box<? extends Marker> legalIntersection;
    ClosedBox<? extends Marker> wrongFinal;
    IBox<? extends B> wrongSharedGeneric;
    GBox<? extends G<? extends Other>> wrongNested;
    GBox<? extends G<? super Closed>> legalOverlap;
    GBox<? super G<?>> wrongAnyLower;
    Pair<Root, ? super Other> wrongDependent;
    Pair<? super Root, ? super Closed> legalCapture;
}
"#,
        ));
        let mut actual = diags;
        actual.sort_by(|a, b| a.1.cmp(&b.1));
        let mut expected = [
            "? extends Other",
            "? super Other",
            "? extends Marker",
            "? extends B",
            "? extends G<? extends Other>",
            "? super G<?>",
            "? super Other",
        ]
        .into_iter()
        .map(|text| (DiagnosticCode::TypeArgOutOfBounds, text.to_owned()))
        .collect::<Vec<_>>();
        expected.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(actual, expected);
    }

    /// `fx` 里文本恰好是 `needle` 的第一个表达式的类型（显示成 `List<Proc>` 这样）。
    fn expr_types_at(fx: &test_fixture::Fixture, needles: &[&str]) -> Vec<String> {
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        let exprs: Vec<ast::Expr> = root.descendants().filter_map(ast::Expr::cast).collect();
        needles
            .iter()
            .map(|needle| {
                exprs
                    .iter()
                    .find(|expr| expr.syntax().text().to_string().as_str() == *needle)
                    .and_then(|expr| sema.type_of_expr(file, expr))
                    .map(|ty| ty.display(&fx.db).to_string())
                    .unwrap_or_else(|| "?".to_owned())
            })
            .collect()
    }

    /// #164：同一个类型参数被多个实参约束时取它们的最小上界，而不是保留第一个实参的绑定。
    /// javac 里 `asList(PA, PB)` 是 `List<Proc>`、`choose(PA, PB)` 是 `Proc`（两个类的公共接口），
    /// 所以 `xs.set(0, PB)` 合法、`pick(choose(PA, PB))` 选 `pick(Proc)`。
    #[test]
    fn generic_method_inference_combines_all_argument_bounds() {
        let fx = fixture(
            r#"
class Main {
    interface Proc {}
    static class A implements Proc {}
    static class B implements Proc {}
    static final A PA = new A();
    static final B PB = new B();
    static final Object OBJ = new Object();
    static <T> T choose(T a, T b) { return a; }
    static String pick(A a) { return ""; }
    static int pick(Proc p) { return 0; }
    static <T> java.util.List<T> asList(T... a) { return null; }
    static <K, V> V get(K key, java.util.Map<K, V> map) { return map.get(key); }
    static void consume(java.util.Collection<Proc> procs) {}
    void m() {
        var xs = asList(PA, PB);
        xs.set(0, PB);
        int chosen = pick(choose(PA, PB));
        java.util.List<Proc> lp = asList(PA, PB);
        consume(asList(PA, PB));
        Object o = choose(OBJ, PB);
    }
    void reverse(java.util.Map<Object, String> map) {
        String s = get("key", map);
    }
}
"#,
        );
        let types = expr_types_at(
            &fx,
            &[
                "asList(PA, PB)",
                "choose(PA, PB)",
                "xs",
                "choose(OBJ, PB)",
                "get(\"key\", map)",
            ],
        );
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(
            types,
            [
                "List<Main.Proc>",
                "Main.Proc",
                "List<Main.Proc>",
                "Object",
                "String"
            ],
        );
    }

    /// #596：多个实参给同一个类型参数不同的下界时，目标类型必须和每个下界都能同时满足。
    /// `String s = first("s", 1)` 推断出的交集不满足 `String` 上界（javac: inferred type
    /// does not conform to upper bound(s)）；目标是 `Object` 时照旧接受。
    #[test]
    fn generic_inference_checks_every_argument_bound_against_the_target() {
        let diags = check(
            r#"
class Gen {
    static <T> T first(T a, T b) { return a; }
    static <T> T second(T a, T b) { return b; }
}
class Main {
    void m() {
        String a = Gen.first("s", Integer.valueOf(1));
        String b = Gen.second("s", 1);
        Object c = Gen.first("s", 1);
        CharSequence d = Gen.first("s", 1);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "Gen.first(\"s\", Integer.valueOf(1))",
                "Gen.second(\"s\", 1)",
                "Gen.first(\"s\", 1)"
            ],
            "{diags:?}"
        );
    }

    /// #596：原始类型接收者上的成员整体擦除（JLS §4.8）：`raw.map(x -> 1)` 的方法类型参数
    /// 和类的类型参数都擦掉，结果是 `Object`；字段 `next` 声明成 `Box<T>`，在原始 `Box`
    /// 上是原始 `Box`，不是 `Box<Object>`。javac 的签名是
    /// `Object map(Function)` 和 `Box next`。
    #[test]
    fn raw_receiver_members_are_erased() {
        let fx = fixture(
            r#"
class Box<T> {
    public T value;
    public Box<T> next;
    public Box(T v) { this.value = v; this.next = this; }
    public <R> R map(java.util.function.Function<? super T, ? extends R> f) { return null; }
}
class Main {
    void m() {
        Box raw = new Box("x");
        var a = raw.map(x -> 1);
        var b = raw.next;
        var c = raw.value;
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["raw.map(x -> 1)", "raw.next", "raw.value"]);
        assert_eq!(types, ["Object", "Box", "Object"], "{types:?}");
    }

    #[test]
    fn raw_member_erasure_survives_nongeneric_bridges() {
        let fx = fixture(
            r#"
import java.util.List;
import java.util.function.Supplier;
class G<T> {
    public T value;
    public T[] array;
    public T get() { return value; }
    public void take(T t) {}
    public <U> U id(U x) { return x; }
    public static List<String> names;
}
class Fixed extends G<String> {
    public List<String> fixed() { return null; }
    public <U> U bridgeId(U x) { return x; }
    public String own;
}
class Raw<T> extends Fixed {}
class RawChild extends Raw {
    String badSimple() { return value; }
    void goodSimple() { value = 1; take(1); }
}
class Main {
    void f(Raw r, Raw<Integer> typed, Fixed fixed, RawChild child) {
        String bad = r.get();
        String badField = r.value;
        String[] badArray = r.array;
        String badId = r.id("x");
        r.take(123);
        r.value = 123;
        Object v = r.get();
        Object[] a = r.array;
        String goodFixed = r.fixed().get(0);
        String goodBridge = r.bridgeId("x");
        String goodOwn = r.own;
        String goodStatic = r.names.get(0);
        String goodTyped = typed.get();
        String goodPlain = fixed.get();
        String badChild = child.get();
        Object childGood = child.get();
        G<Integer> unchecked = r;
        Supplier<Object> goodRef = r::get;
        Supplier<String> badRef = r::get;
    }
}
interface I<T> { T apply(T t); }
interface IFixed extends I<String> {}
interface IRaw<T> extends IFixed {}
class LambdaControl {
    IRaw raw = x -> 123;
    IRaw<Integer> typed = x -> x;
}
"#,
        );
        let types = expr_types_at(
            &fx,
            &[
                "r.get()",
                "r.value",
                "r.array",
                "r.id(\"x\")",
                "r.fixed().get(0)",
                "r.bridgeId(\"x\")",
                "r.own",
                "r.names.get(0)",
                "typed.get()",
                "fixed.get()",
                "child.get()",
            ],
        );
        assert_eq!(
            types,
            [
                "Object", "Object", "Object[]", "Object", "String", "String", "String", "String",
                "String", "String", "Object"
            ],
            "{types:?}"
        );
        let diags = type_diags(check_fixture(fx));
        assert_eq!(
            diags,
            [
                (DiagnosticCode::TypeMismatch, "value".into()),
                (DiagnosticCode::TypeMismatch, "r.get()".into()),
                (DiagnosticCode::TypeMismatch, "r.value".into()),
                (DiagnosticCode::TypeMismatch, "r.array".into()),
                (DiagnosticCode::TypeMismatch, "r.id(\"x\")".into()),
                (DiagnosticCode::TypeMismatch, "child.get()".into()),
                (DiagnosticCode::TypeMismatch, "r::get".into()),
            ],
            "{diags:?}"
        );
    }

    /// #598：`void.class` 的类型是 `Class<Void>`（`void` 在类字面量里装箱），其它基本类型
    /// 的类字面量照旧是包装类。
    #[test]
    fn void_class_literal_is_boxed() {
        let fx = fixture(
            r#"
class Main {
    void m() {
        var a = void.class;
        var b = int.class;
        var c = int[].class;
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["void.class", "int.class", "int[].class"]);
        assert_eq!(
            types,
            ["Class<Void>", "Class<Integer>", "Class<int[]>"],
            "{types:?}"
        );
    }

    /// #696：泛型调用的实参本身是泛型调用（`List.of(List.of("a"))`）：内层调用是多态表达式，它的
    /// 类型参数和外层的一起推断，也受外层目标类型约束（JLS 18.5.2）。javac 把内层的 `T` 定成
    /// `Object`，四处都编译通过。
    #[test]
    fn nested_generic_call_argument_is_inferred_against_the_outer_target() {
        let fx = fixture(
            r#"
import java.util.List;
class Main {
    static void take(List<List<Object>> l) {}
    void m() {
        List<List<Object>> a = List.of(List.of("a"));
        List<List<Object>> b = List.of(List.of("a", 1));
        take(List.of(List.of("a", 1)));
        take(List.of(List.of("b")));
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["List.of(List.of(\"a\"))", "List.of(\"a\")"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["List<List<Object>>", "List<Object>"]);
    }

    /// #696：内层调用按外层目标类型也推不出来时照样报错：`List.of("a")` 的 `T` 不能是 `Integer`。
    /// javac 两处都报 incompatible types。
    #[test]
    fn nested_generic_call_argument_that_cannot_meet_the_target_is_reported() {
        let diags = type_diags(check(
            r#"
import java.util.List;
class Main {
    static void take(List<List<Integer>> l) {}
    void m() {
        List<List<Integer>> a = List.of(List.of("a"));
        take(List.of(List.of("b")));
    }
}
"#,
        ));
        assert_eq!(diags.len(), 2, "{diags:?}");
    }

    /// 返回基本类型的调用作实参（`o.longValue()`）时，lambda 的形参要等 `U` 定下来，`U` 就是下界
    /// `Long`，不能按期望类型 `Number` 改成 `Number`，否则 `p * n` 误报。javac 都编译通过
    /// （vavr `Traversable.product`）。
    #[test]
    fn boxed_primitive_call_argument_keeps_its_lower_bound() {
        let fx = fixture(
            r#"
interface BiFunction<T, U, R> { R apply(T t, U u); }
interface It<T> {
    default <U> U foldLeft(U zero, BiFunction<? super U, ? super T, ? extends U> f) { return zero; }
}
class Main {
    static int len() { return 1; }
    static <U extends T, T> U bounded(T t, U zero, BiFunction<U, T, U> f) { return zero; }
    Number a(It<Number> it, Number o) {
        return it.foldLeft(o.longValue(), (p, n) -> p * n.longValue());
    }
    Object b(It<String> it) {
        Object r = it.foldLeft(len(), ((p, s) -> p + s.length()));
        return r;
    }
    Number c(Number n, Number o) {
        return bounded(n, o.longValue(), (p, x) -> p * x.longValue());
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["o.longValue()", "len()"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["long", "int"]);
    }

    /// 别的约束也作用在 `U` 上时 `U` 是 `Number`，仍按目标类型调整基本类型实参，javac 都编译通过：
    /// 目标类型给出等式（`Box<Number>`）、方法引用和构造器引用的返回类型、显式类型的 lambda、
    /// 不以 `U` 为形参的 lambda 的结果、别的实参、别的类型参数的上界。
    #[test]
    fn primitive_call_argument_follows_the_target_when_otherwise_constrained() {
        let fx = fixture(
            r#"
interface BiFunction<T, U, R> { R apply(T t, U u); }
interface Function<T, R> { R apply(T t); }
interface Supplier<T> { T get(); }
interface Box<T> {}
class Wrap extends Number {
    Wrap(Number a, Number b) {}
    public int intValue() { return 0; }
    public long longValue() { return 0; }
    public float floatValue() { return 0; }
    public double doubleValue() { return 0; }
}
class Base { Number sup(Number a, Number b) { return a; } }
class Main extends Base {
    static <U, T> U fold(T t, U zero, BiFunction<U, T, U> f) { return zero; }
    static <U, T> Box<U> foldBox(T t, U zero, BiFunction<U, T, U> f) { return null; }
    static <U> U orGet(U zero, Supplier<U> s) { return zero; }
    static <U, T> U both(T t, U zero, BiFunction<U, T, U> f, BiFunction<? super U, T, ? extends U> g) { return zero; }
    static <U, T> U mapped(T t, U zero, BiFunction<U, T, U> f, Function<T, U> m) { return zero; }
    static <U> U pair(U a, U b, BiFunction<U, U, U> f) { return a; }
    static <U, V extends U> U bounded(U a, BiFunction<U, U, U> f, Supplier<V> s) { return a; }
    static Number mul(Number a, Number b) { return a; }
    static Number over(Number a, Number b) { return a; }
    static Number over(String a, String b) { return 1; }
    void f(Number n, Number o) {
        Box<Number> r1 = foldBox(n, o.longValue(), (p, x) -> { p = x; return p; });
        Number r2 = fold(n, o.longValue(), Main::mul);
        Number r3 = fold(n, o.longValue(), super::sup);
        Number r4 = fold(n, o.longValue(), Wrap::new);
        Number r5 = both(n, o.longValue(), (q, x) -> { q = x; return q; }, (Number p, Number x) -> x);
        Number r6 = orGet(o.longValue(), () -> o);
        Number r7 = mapped(n, o.longValue(), (p, x) -> { p = x; return p; }, x -> x);
        Number r8 = pair(o.longValue(), n, (p, x) -> { p = n; return p; });
        Number r9 = bounded(o.longValue(), (w, x) -> { w = n; return w; }, () -> n);
        Number r10 = Main.<Number, Number>fold(n, o.longValue(), (p, x) -> { p = x; return p; });
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["q", "w"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["Number", "Number"]);
    }

    /// 初值本身就是 `Number` 时 `U` 是 `Number`，`p * n` 照样报错（javac 也报 bad operand）。
    #[test]
    fn reference_call_argument_bound_still_reports_bad_operand() {
        let diags = type_diags(check(
            r#"
interface BiFunction<T, U, R> { R apply(T t, U u); }
interface It<T> {
    default <U> U foldLeft(U zero, BiFunction<? super U, ? super T, ? extends U> f) { return zero; }
}
class Main {
    static Number zero() { return 0; }
    Number a(It<Number> it) {
        return it.foldLeft(zero(), (p, n) -> p * n.longValue());
    }
}
"#,
        ));
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].0, DiagnosticCode::BadOperand, "{diags:?}");
    }

    /// #168：绑定的类型里带着类型变量时也要检查方法类型参数的上界。`Iterable<X>` 不可能是
    /// `Throwable`，`f(T extends Throwable)` 不适用；javac 三次都选 `f(Iterable<? extends E>)`。
    #[test]
    fn bounded_generic_overload_rejects_a_type_variable_binding_it_cannot_satisfy() {
        let fx = fixture(
            r#"
class Main {
    static <T> String f(T a) { return ""; }
    static <E> Integer f(Iterable<? extends E> a) { return 1; }
    static <T extends Throwable> Long f(T a) { return 1L; }
    static <X> void g(Iterable<? extends Number> w, Iterable<X> v, Iterable<? extends X> it) {
        var r1 = f(w);
        var r2 = f(v);
        var r3 = f(it);
        r2.intValue();
    }
    static <X extends Throwable> Long accepted(X x) { return f(x); }
}
"#,
        );
        let types = expr_types_at(&fx, &["f(w)", "f(v)", "f(it)", "f(x)"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["Integer", "Integer", "Integer", "Long"]);
    }

    /// #169：函数式接口的方法查找按签名而不是名字加参数个数去重：
    /// `default boolean m(Integer)` 不实现 `boolean m(String)`，不论谁先声明，
    /// lambda 的参数都应是 `String`。
    #[test]
    fn default_overload_does_not_hide_the_functional_method() {
        let fx = fixture(
            r#"
interface F2 { default boolean m(Integer i) { return true; } boolean m(String s); }
interface F3 { boolean m(String s); default boolean m(Integer i) { return true; } }
interface A { boolean m(String s); }
interface B extends A { default boolean m(Integer i) { return true; } }

class Main {
    void f() {
        F2 f2 = p2 -> p2.isEmpty();
        F3 f3 = p3 -> p3.isEmpty();
        B b = p -> p.isEmpty();
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["p2", "p3", "p"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["String", "String", "String"]);
    }

    /// #169 的另一面：两个接口各自声明同一个泛型抽象方法（类型参数分别声明）时算同一个，
    /// 不能因此把接口判成非函数式。
    #[test]
    fn generic_abstract_methods_from_two_interfaces_are_one() {
        let fx = fixture(
            r#"
interface A { <T> void m(T t, String s); }
interface B { <T> void m(T t, String s); }
interface C extends A, B {}

class Main {
    void f() {
        C c = (x, s) -> s.isEmpty();
    }
}
"#,
        );
        assert_eq!(expr_types_at(&fx, &["s"]), ["String"]);
    }

    /// #169 的泛型形式：`H` 里 `default boolean m(String)` 实现的是 `G<String>.m(T)`，
    /// 剩下的抽象方法 `other(String)` 才是函数式方法。按擦除比较会误以为没有实现。
    #[test]
    fn default_implements_an_inherited_generic_method() {
        let fx = fixture(
            r#"
interface G<T> { boolean m(T t); void other(String s); }
interface H extends G<String> { default boolean m(String s) { return true; } }

class Main {
    void f() {
        H h = q -> q.isEmpty();
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["q"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["String"]);
    }

    #[test]
    fn capture_satisfies_a_super_bound_on_an_inferred_type_variable() {
        let diags = check(
            r#"
interface Consumer<T> { void accept(T t); }

class G<K> {
    <K1 extends K> G<K1> f(Consumer<? super K1> c) { return null; }
    static void t(Consumer<?> c, G<Object> g) { g.f(c); }
    static void u(Consumer<? extends Number> c, G<Object> g) { g.f(c); }
}

interface Box<T extends Number> { void put(T t); }
interface Listener<K, V> { void on(K k, V v); }

class H<K, V> {
    <K1 extends K, V1 extends V> H<K1, V1> listen(Listener<? super K1, ? super V1> l) { return null; }
    static void t(H<Object, Object> h, Listener<?, ?> l) { h.listen(l); }
    static <K1 extends Number> void box(Box<? super K1> b) {}
    static void u(Box<?> b) { box(b); }
    static <K1 extends Comparable<K1>> void cmp(Consumer<? super K1> c) {}
    static void v(Consumer<?> c) { cmp(c); }
    static <K1 extends String> void str(Consumer<? super K1> c) {}
    static void w(Consumer<? extends String> c) { str(c); }
}

class Constrained {
    static <K1> void second(Consumer<? super K1> c, K1 k) {}
    static void sc(Consumer<?> c) { second(c, null); }
    static <K1> void spread(Consumer<? super K1> c, K1... ks) {}
    static void sp(Consumer<?> c) { spread(c); }
    static <K1 extends V1, V1> void dep(Consumer<? super K1> c) {}
    static void dp(Consumer<?> c) { dep(c); }
    static <T> void copy(java.util.List<? super T> dest, java.util.List<? extends T> src) {}
    static <T> java.util.List<T> empty() { return null; }
    static void cp(java.util.List<?> d) { copy(d, empty()); }
}
"#,
        );
        assert_eq!(diags, [(DiagnosticCode::Unchecked, "ks".into())]);
    }

    /// 上一条的反面，javac 都拒绝：显式写出了类型实参；捕获变量确定不满足 `K1` 代换后的声明上界。
    /// `K1` 还出现在别处或上界提到别的类型变量时（`copy(d, s)`、`second(c, "s")`、`twice`、`sib`）
    /// javac 也拒绝，但同样的形状换个实参就通过（见上一条的 `Constrained`），不报。
    #[test]
    fn capture_does_not_satisfy_a_super_bound_on_a_constrained_type_variable() {
        let diags = check(
            r#"
import java.util.List;

interface Consumer<T> { void accept(T t); }
interface BiConsumer<T, U> { void accept(T t, U u); }
interface Box<T extends Number> { void put(T t); }

class G<K> {
    <K1 extends K> G<K1> f(Consumer<? super K1> c) { return null; }
    <K1> void any(Consumer<? super K1> c) {}
    static void explicit(Consumer<?> c, G<Object> g) { g.<Object>f(c); }
    <K2> void explicitParam(Consumer<?> c) { this.<K2>any(c); }
    static void number(Consumer<?> c, G<Number> g) { g.f(c); }
    static void integer(Consumer<? extends Number> c, G<Integer> g) { g.f(c); }
    static <K2> void param(Consumer<?> c, G<K2> g) { g.f(c); }
    static <K1 extends String> void str(Consumer<? super K1> c) {}
    static void s(Consumer<?> c) { str(c); }
    static <K1 extends Integer> void box(Box<? super K1> b) {}
    static void b(Box<?> b) { box(b); }
    static <T> void copy(List<? super T> dest, List<? extends T> src) {}
    static void cp(List<?> d, List<String> s) { copy(d, s); }
    static <K1> void second(Consumer<? super K1> c, K1 k) {}
    static void sc(Consumer<?> c) { second(c, "s"); }
    static <K1> void twice(BiConsumer<? super K1, ? super K1> c) {}
    static void tw(BiConsumer<?, ?> c) { twice(c); }
    static <K1 extends V1, V1 extends String> void sib(Consumer<? super K1> c) {}
    static void sb(Consumer<?> c) { sib(c); }
}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::ArgumentMismatch, "f".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "any".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "f".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "f".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "f".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "str".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "box".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "copy".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "second".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "twice".to_owned()),
            ],
        );
    }

    /// 界是作用域内的类型变量、具体类型或含类型变量的类型时，捕获变量仍确定不满足 `? super`。
    /// javac 都拒绝。
    #[test]
    fn capture_does_not_satisfy_other_super_bounds() {
        let diags = check(
            r#"
import java.util.List;

interface Consumer<T> { void accept(T t); }

class Main {
    <T> void m(Consumer<?> c) { Consumer<? super T> d = c; }
    static void s(Consumer<? super String> c) {}
    static void t(Consumer<?> c) { s(c); }
    static <K1> void h(Consumer<? super List<K1>> c) {}
    static void u(Consumer<?> c) { h(c); }
}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::UnusedLocal, "d".to_owned()),
                (DiagnosticCode::TypeMismatch, "c".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "s".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "h".to_owned()),
            ],
        );
    }

    /// 父类所在的文件用了 Lombok，但父类型上没有会生成构造器的 Lombok 注解（\`@Delegate\`、
    /// \`@Getter\` 都不生成构造器）：隐式 \`super()\` 照常检查。
    #[test]
    fn implicit_super_checked_when_lombok_cannot_add_constructors() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /app/base/DoorBase.java
package app.base;
import lombok.Getter;
import lombok.experimental.Delegate;
public class DoorBase {
    @Delegate
    protected Runnable task = () -> {};
    @Getter
    private int size;
    public DoorBase(String material) {}
}
//- /app/Door.java
package app;
import app.base.DoorBase;
public class Door extends DoorBase {}
//- /app/DoorWithConstructor.java
package app;
import app.base.DoorBase;
public class DoorWithConstructor extends DoorBase {
    public DoorWithConstructor() {}
}
//- /app/LombokDoor.java
package app;
import app.base.DoorBase;
import lombok.Getter;
public class LombokDoor extends DoorBase {
    @Getter
    private int depth;
}
"#,
        );
        assert_eq!(
            errors,
            [
                (
                    "/app/Door.java".to_owned(),
                    DiagnosticCode::ArgumentMismatch,
                    "Door".to_owned()
                ),
                (
                    "/app/DoorWithConstructor.java".to_owned(),
                    DiagnosticCode::ArgumentMismatch,
                    "DoorWithConstructor".to_owned()
                ),
                (
                    "/app/LombokDoor.java".to_owned(),
                    DiagnosticCode::ArgumentMismatch,
                    "LombokDoor".to_owned()
                ),
            ],
            "{errors:?}"
        );
    }

    /// 父类或子类型上有可能生成构造器的 Lombok 注解时，隐式 \`super()\` 仍然不报。
    #[test]
    fn implicit_super_stays_silent_when_lombok_may_add_constructors() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/NoArgsConstructor.java
package lombok;
public @interface NoArgsConstructor {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /lombok/experimental/Tolerate.java
package lombok.experimental;
public @interface Tolerate {}
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants {}
//- /app/Outer.java
package app;
import lombok.Builder;
import lombok.experimental.Tolerate;
@Builder
public class Outer {
    static class OuterBuilder {
        @Tolerate
        OuterBuilder(int size) {}
    }
}
//- /app/OuterBuilderSub.java
package app;
class OuterBuilderSub extends Outer.OuterBuilder {}
//- /app/Named.java
package app;
import lombok.experimental.FieldNameConstants;
import lombok.experimental.Tolerate;
@FieldNameConstants
public class Named {
    int x;
    static class Fields {
        @Tolerate
        Fields(int size) {}
    }
    static class FieldsSub extends Fields {}
}
//- /app/Impl.java
package app;
import lombok.experimental.SuperBuilder;
@SuperBuilder
public class Impl {
    static class ImplBuilderImpl {
        ImplBuilderImpl(int size) {}
    }
    static class ImplSub extends ImplBuilderImpl {}
}
//- /app/shadow/Holder.java
package app.shadow;
public class Holder {
    public static class IntBuilder {
        public IntBuilder(int size) {}
    }
}
//- /app/shadow/Maker.java
package app.shadow;
import lombok.Builder;
public class Maker extends Holder {
    @Builder
    static int make() {
        return 1;
    }
}
class MadeByBuilder extends Maker.IntBuilder {}
//- /app/statics/Source.java
package app.statics;
import lombok.Builder;
class Source {
    static int IntBuilder;
    @Builder
    static int make() {
        return 1;
    }
}
class IntBuilder {
    IntBuilder(int size) {}
}
//- /app/statics/FromStaticImport.java
package app.statics;
import static app.statics.Source.IntBuilder;
class FromStaticImport extends IntBuilder {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /app/member/Holder.java
package app.member;
import lombok.Builder;
class Holder {
    @Builder
    static int make() {
        return 1;
    }
}
//- /app/member/IntBuilder.java
package app.member;
import lombok.Getter;
class IntBuilder {
    @Getter
    int x;
    IntBuilder(int size) {}
}
//- /app/member/Outer.java
package app.member;
class Outer extends Holder {
    static class Inner extends IntBuilder {}
}
//- /app/NoArgsBase.java
package app;
import lombok.NoArgsConstructor;
@NoArgsConstructor
public class NoArgsBase {
    public NoArgsBase(String name) {}
}
//- /app/NoArgsSub.java
package app;
public class NoArgsSub extends NoArgsBase {}
//- /app/QualifiedBase.java
package app;
@lombok.NoArgsConstructor
public class QualifiedBase {
    public QualifiedBase(String name) {}
}
//- /app/QualifiedSub.java
package app;
public class QualifiedSub extends QualifiedBase {}
//- /app/BuilderBase.java
package app;
import lombok.Builder;
@Builder
public class BuilderBase {
    private final String name;
}
//- /app/BuilderSub.java
package app;
public class BuilderSub extends BuilderBase {}
//- /app/SuperBuilderBase.java
package app;
import lombok.experimental.SuperBuilder;
@SuperBuilder
public class SuperBuilderBase {
    private final String name;
}
//- /app/SuperBuilderSub.java
package app;
import lombok.experimental.SuperBuilder;
@SuperBuilder
public class SuperBuilderSub extends SuperBuilderBase {
    private final int size;
}
//- /app/ValueBase.java
package app;
import lombok.Value;
@Value
public class ValueBase {
    String name;
}
//- /app/ValueSub.java
package app;
public class ValueSub extends ValueBase {}
//- /app/DataBase.java
package app;
import lombok.Data;
@Data
public class DataBase {
    private final String name;
}
//- /app/DataSub.java
package app;
public class DataSub extends DataBase {}
//- /app/PlainBase.java
package app;
public class PlainBase {
    public PlainBase(String name) {}
}
//- /app/AnnotatedSub.java
package app;
import lombok.AllArgsConstructor;
@AllArgsConstructor
public class AnnotatedSub extends PlainBase {
    private int size;
}
"#,
        );
        let mismatches: Vec<_> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .collect();
        assert!(mismatches.is_empty(), "{errors:?}");
    }

    #[test]
    fn subclass_of_lombok_superclass_reports_unresolved_name() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /app/BaseWithNested.java
package app;
import lombok.Data;
public class BaseWithNested {
    @Data
    public static class Nested {
        private String x;
    }
}
//- /app/SubOfNested.java
package app;
public class SubOfNested extends BaseWithNested {
    void method() {
        Object value = undefinedNested;
    }
}
//- /app/BaseQualifiedNested.java
package app;
public class BaseQualifiedNested {
    @lombok.Data
    public static class Nested {
        private String x;
    }
}
//- /app/SubOfQualifiedNested.java
package app;
public class SubOfQualifiedNested extends BaseQualifiedNested {
    void method() {
        Object value = undefinedQualifiedNested;
    }
}
//- /app/BaseAnnotated.java
package app;
import lombok.Builder;
import lombok.Data;
@Builder
@Data
public class BaseAnnotated {
    private String x;
}
//- /app/SubOfAnnotated.java
package app;
public class SubOfAnnotated extends BaseAnnotated {
    void method() {
        Object value = undefinedAnnotated;
        Object ok = BaseAnnotatedBuilder.class;
        missingLombokMethod();
    }
}
//- /app/BaseQualified.java
package app;
@lombok.Builder
@lombok.Data
public class BaseQualified {
    private String x;
}
//- /app/SubOfQualified.java
package app;
public class SubOfQualified extends BaseQualified {
    void method() {
        Object value = undefinedQualified;
    }
}
//- /app/SubOfUnresolved.java
package app;
public class SubOfUnresolved extends MissingSuper {
    void method() {
        Object value = suppressedByMissingSuper;
    }
}
//- /app/SubWithUnresolvedStaticImport.java
package app;
import static missing.Util.*;
public class SubWithUnresolvedStaticImport extends BaseAnnotated {
    void method() {
        Object value = suppressedByStaticImport;
    }
}
//- /app/SubImportingLombok.java
package app;
import lombok.Data;
public class SubImportingLombok extends BaseAnnotated {
    void method() {
        Object value = undefinedWithOwnLombokImport;
    }
}
"#,
        );
        let unresolved_names: Vec<(&str, &str)> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::UnresolvedName)
            .map(|(path, _, text)| (path.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            unresolved_names,
            [
                ("/app/SubOfNested.java", "undefinedNested"),
                ("/app/SubOfQualifiedNested.java", "undefinedQualifiedNested"),
                ("/app/SubOfAnnotated.java", "undefinedAnnotated"),
                ("/app/SubOfQualified.java", "undefinedQualified"),
                (
                    "/app/SubImportingLombok.java",
                    "undefinedWithOwnLombokImport"
                ),
            ],
            "{errors:?}"
        );
        assert!(errors.contains(&(
            "/app/SubOfAnnotated.java".to_owned(),
            DiagnosticCode::UnresolvedMethod,
            "missingLombokMethod".to_owned()
        )));
    }

    #[test]
    fn lombok_file_reports_unresolved_names_but_not_its_logger() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /lombok/CustomLog.java
package lombok;
public @interface CustomLog {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String msg); }
//- /app/DatasetService.java
package app;
import lombok.extern.slf4j.Slf4j;
@Slf4j
public class DatasetService {
    void run() {
        log.info("start");
        Object mapper = datasetMapper;
        data.toString();
    }
}
//- /app/Custom.java
package app;
import lombok.CustomLog;
@CustomLog
public class Custom {
    void run() {
        log.info("start");
        Object value = undefinedInCustom;
    }
}
"#,
        );
        let names: Vec<(&str, &str)> = errors
            .iter()
            .map(|(path, code, text)| {
                assert_eq!(*code, DiagnosticCode::UnresolvedName, "{errors:?}");
                (path.as_str(), text.as_str())
            })
            .collect();
        assert_eq!(
            names,
            [
                ("/app/DatasetService.java", "datasetMapper"),
                ("/app/DatasetService.java", "data"),
                ("/app/Custom.java", "undefinedInCustom"),
            ],
            "{errors:?}"
        );
    }

    #[test]
    fn lombok_class_reports_missing_unqualified_methods() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String msg); }
//- /app/Logged.java
package app;
import lombok.extern.slf4j.Slf4j;
@Slf4j
class Logged {
    void existing() {}
    void test() {
        log.info("ok");
        existing();
        missingImplicit();
        this.missingExplicit();
    }
    class Inner {
        void test() { existing(); missingOuter(); }
    }
}
//- /app/Child.java
package app;
class Child extends Logged {
    void testChild() { missingInherited(); }
}
//- /app/DataLogged.java
package app;
import lombok.Data;
import lombok.extern.slf4j.Slf4j;
@Data @Slf4j
class DataLogged {
    int value;
    void test() { getValue(); unmodelledLombokMember(); }
}
//- /app/Delegating.java
package app;
import lombok.extern.slf4j.Slf4j;
import lombok.experimental.Delegate;
@Slf4j
class Delegating {
    @Delegate Runnable target;
    void test() { run(); }
}
//- /app/Uncertain.java
package app;
import lombok.extern.slf4j.Slf4j;
import static missing.Utilities.*;
@Slf4j
class Uncertain {
    void test() { missingStaticImport(); }
}
"#,
        );
        let methods: Vec<_> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::UnresolvedMethod)
            .map(|(_, _, text)| text.as_str())
            .collect();
        assert_eq!(
            methods,
            [
                "missingImplicit",
                "missingExplicit",
                "missingOuter",
                "missingInherited",
                "unmodelledLombokMember"
            ],
            "{errors:?}"
        );
    }

    #[test]
    fn lombok_reports_definitely_missing_unqualified_accessor_names() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /app/Calls.java
package app;
@lombok.Data class Calls {
    private int present;
    void call() { getPresent(); getRemoved(); missingOrdinary(); }
    class Inner { void call() { getPresent(); getGone(); } }
}
class Child extends Calls { void call() { getPresent(); getAbsent(); } }
@lombok.Getter class Prefix {
    private int arbitraryPrefixPresent;
    void call() { getPresent(); getMissing(); }
}
class Delegating {
    interface Target { int getDelegated(); }
    @lombok.experimental.Delegate Target target;
    void call() { getDelegated(); }
}
@lombok.Data(staticConstructor = "getFactory") class Factory {
    private final int present;
    void call() { getFactory(1); getPresent(); }
}
//- /app/Unknown.java
package app;
import static missing.Utilities.*;
@lombok.Getter class Unknown {
    int present;
    void call() { getUnknown(); }
}
"#,
        );
        let mut names: Vec<_> = errors
            .iter()
            .filter(|(_, code, _)| *code == DiagnosticCode::UnresolvedMethod)
            .map(|(_, _, text)| text.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "getAbsent",
                "getGone",
                "getMissing",
                "getPresent",
                "getRemoved",
                "missingOrdinary"
            ],
            "{errors:?}"
        );
    }

    /// 只 import 了 Lombok、没有 Lombok 注解的文件照常报无法解析的成员和实参不匹配（#106）。
    #[test]
    fn lombok_import_only_does_not_suppress_unrelated_checks() {
        let diags = check(
            r#"
//- /app/Main.java
package app;
import lombok.Getter;
class Main {
    String helper(int x) { return "" + x; }
    void run() {
        Class<?> marker = Getter.class;
        System.out.println(marker);
        "abc".noSuchMethod();
        helper(1, 2);
        new Other().noSuch2();
    }
}
//- /app/Other.java
package app;
class Other {}
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::UnresolvedMethod, "noSuchMethod".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "helper".to_owned()),
                (DiagnosticCode::UnresolvedMethod, "noSuch2".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// Lombok 注解的类（简单名通过 import 解析）里，生成的成员不报；Lombok 不会生成的照常检查。
    #[test]
    fn lombok_annotated_class_reports_only_what_lombok_does_not_add() {
        let diags = check(
            r#"
//- /app/User.java
package app;
import lombok.*;
import lombok.extern.slf4j.Slf4j;
@Data
@Slf4j
class User {
    private int age;
    String helper(int x) { return "" + x; }
    int run() {
        log.info("x");
        setAge(1);
        int a = getAge();
        unmodelledLombokMember();
        "abc".noSuchMethod();
        helper(1, 2);
        setAge("not an int");
        return a + hashCode() + toString().length() + (equals(this) ? 1 : 0);
    }
}
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String message); }
"#,
        );
        assert_eq!(
            diags,
            [
                (
                    DiagnosticCode::UnresolvedMethod,
                    "unmodelledLombokMember".to_owned()
                ),
                (DiagnosticCode::UnresolvedMethod, "noSuchMethod".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "helper".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "setAge".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// 字段访问器和确定的构建器的形参是确定的，实参个数或类型不对要报；带 `@Delegate` 的类仍然不报。
    #[test]
    fn lombok_accessor_with_wrong_arguments() {
        let diags = check(
            r#"
//- /app/Main.java
package app;
class Main {
    void run(User user, Forwarding forwarding) {
        user.setId();
        user.getId("x");
        user.withId();
        user.setId("ok");
        user.setId(1);
        user.setTags();
        user.setTags("a", "b");
        new User(1, 2, 3, 4);
        User.builder().id();
        forwarding.setName();
        forwarding.addAll("a", "b");
    }
}
//- /app/User.java
package app;
import lombok.*;
@Data
@With
@Builder
@AllArgsConstructor
class User {
    private String id;
    private String tags;
    void setTags(String... tags) {}
}
//- /app/Forwarding.java
package app;
import lombok.*;
class Forwarding {
    @Setter private String name;
    @Delegate private Names names;
}
//- /app/Names.java
package app;
public class Names { public void addAll(String... names) {} }
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/AllArgsConstructor.java
package lombok;
public @interface AllArgsConstructor {}
//- /lombok/Setter.java
package lombok;
public @interface Setter {}
//- /lombok/Delegate.java
package lombok;
public @interface Delegate {}
"#,
        );
        assert_eq!(
            diags,
            ["setId", "getId", "withId", "setId", "User", "id"]
                .map(|name| (DiagnosticCode::ArgumentMismatch, name.to_owned())),
            "{diags:?}"
        );
    }

    /// Lombok 不给类加父类型，也不碰写了 `static` 的字段：用了 Lombok 的类照样检查 `@Override` 有没有
    /// 覆写到方法、`static final` 字段有没有初始化。父类型用了 Lombok 时，被覆写的可能是生成的方法，不报。
    #[test]
    fn lombok_class_override_annotation_and_static_final() {
        let diags = check(
            r#"
//- /app/Service.java
package app;
import lombok.Data;
@Data
class Service implements Runnable {
    static final int UNSET;
    static final int SET;
    static int first = (SET = 1);
    final int id;
    @Override public void run() {}
    @Override public void run(int times) {}
    @Override public String toString() { return ""; }
    @Override public void renamed() {}
    Object task = new Runnable() {
        @Override public void run() {}
        @Override public void gone() {}
    };
}
@Data
class Disabled {
    static final int NEVER;
    static { if (true) throw null; }
}
//- /app/Admin.java
package app;
import lombok.Data;
@Data
class Admin extends User {
    @Override public String generated() { return ""; }
    Object box = new Box<>("") {
        @Override public String generated() { return ""; }
    };
}
//- /app/User.java
package app;
import lombok.Data;
@Data
class User {}
//- /app/Box.java
package app;
import lombok.Data;
@Data
class Box<T> {
    Box(T value) {}
}
//- /app/Worker.java
package app;
@lombok.Data
class Worker extends Parent {
    @Override public void run() {}
}
//- /app/Parent.java
package app;
class Parent {
    @lombok.experimental.Delegate Runnable task;
}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/Data.java
package lombok;
public @interface Data {}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::UninitializedFinalField, "UNSET".to_owned()),
                (DiagnosticCode::InvalidOverride, "Override".to_owned()),
                (DiagnosticCode::InvalidOverride, "Override".to_owned()),
                (DiagnosticCode::InvalidOverride, "Override".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// 只有 Lombok 可能加的东西才不报：用了 Lombok 的类里，别的检查照常。
    #[test]
    fn lombok_class_is_checked_except_for_what_it_generates() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Getter.java
package lombok;
public @interface Getter {
    boolean lazy() default false;
    AnyAnnotation[] onMethod() default {};
    @interface AnyAnnotation {}
}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { String[] prefix() default {}; }
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants { String innerTypeName() default ""; }
//- /lombok/experimental/WithBy.java
package lombok.experimental;
public @interface WithBy {}
//- /p/Escaped.java
package p;
import lo\u006dbok.experimental.WithBy;
class Escaped {
    @WithBy int size;
    static class Child extends Escaped {
        @Override public Escaped withSizeBy(Object f) { return this; }
    }
}
//- /p/Theme.java
package p;
import lombok.Data;
@Data
public class Theme {
    String name;
    public static class Status {}
    @Override public void missing() {}
}
//- /p/Built.java
package p;
import lombok.experimental.SuperBuilder;
@SuperBuilder
public class Built {
    int a;
    static Built.BuiltBuilderImpl impl() { return null; }
}
//- /p/Names.java
package p;
import lombok.experimental.FieldNameConstants;
@FieldNameConstants(innerTypeName = Names.NAME)
public class Names {
    static final String NAME = "Keys";
    int a;
    static class Child extends Keys { @Override public void hidden() {} }
    static class Other extends Plain { @Override public void nothing() {} }
}
class Keys {}
//- /p/Plain.java
package p;
class Plain {}
//- /lombok/experimental/FieldDefaults.java
package lombok.experimental;
public @interface FieldDefaults {}
//- /p/Message.java
package p;
import lombok.Data;
@Data
@lombok.experimental.FieldDefaults
class Message {
    String text;
    static Object send(Message message) { return message.sendNow(); }
}
//- /p/Lazy.java
package p;
import lombok.Getter;
class Lazy {
    private final String host;
    @Getter(lazy = true)
    private final int length = host.length();
    Lazy(String host) { this.host = host; }
}
//- /p/Accessor.java
package p;
import lombok.Getter;
class Accessor {
    @Getter @lombok.experimental.Accessors(prefix = "\155") int mName;
    static class Child extends Accessor { @Override public int getName() { return 0; } }
}
//- /p/OnMethod.java
package p;
import lombok.Getter;
class OnMethod {
    @Getter(onMethod_ = @lombok.experimental.Delegate) Runnable task;
    static class Child extends OnMethod { @Override public void run() {} }
}
//- /p/AfterTypeParams.java
package p;
import lombok.experimental.Delegate;
class AfterTypeParams {
    <T> @Delegate Comparable<String> compare() { return null; }
    static class Child extends AfterTypeParams {
        @Override public int compareTo(String other) { return 0; }
    }
}
//- /p/ArrayBuilder.java
package p;
import lombok.Builder;
class ArrayBuilder {
    @Builder static String name(int a)[] { return null; }
    ArrayBuilder.StringBuilder builder;
}
//- /p/LowerCase.java
package p;
import lombok.Builder;
class LowerCase {
    static class item {}
    @Builder static item make(int a) { return null; }
    LowerCase.itemBuilder item;
}
//- /p/Final.java
package p;
import lombok.Getter;
class Final {
    @Getter final int id;
}
@lombok.RequiredArgsConstructor
class Required {
    final int id;
}
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {}
//- /p/Use.java
package p;
class Use extends Theme {
    Theme.Status ok;
    Theme.StatusZz bad;
    Built.BuiltBuilderZz none;
    Names.Keys keys;
    @Override public void gone() {}
}
"#,
        );
        assert_eq!(
            errors
                .iter()
                .map(|(path, code, text)| (path.as_str(), *code, text.as_str()))
                .collect::<Vec<_>>(),
            [
                ("/p/Theme.java", DiagnosticCode::InvalidOverride, "Override"),
                ("/p/Names.java", DiagnosticCode::InvalidOverride, "Override"),
                (
                    "/p/Message.java",
                    DiagnosticCode::UnresolvedMethod,
                    "sendNow"
                ),
                (
                    "/p/Final.java",
                    DiagnosticCode::UninitializedFinalField,
                    "id"
                ),
                ("/p/Use.java", DiagnosticCode::UnresolvedType, "StatusZz"),
                (
                    "/p/Use.java",
                    DiagnosticCode::UnresolvedType,
                    "BuiltBuilderZz"
                ),
                ("/p/Use.java", DiagnosticCode::InvalidOverride, "Override"),
            ]
        );
    }

    /// Lombok 生成的构造器：普通的 `new` 参数个数怎么都对不上才报，类型不对不报。
    #[test]
    fn lombok_constructor_with_wrong_argument_count() {
        let diags = check(
            r#"
//- /app/Main.java
package app;
class Main {
    void run(Outer outer) {
        new Mutable();
        new Mutable("a");
        new Required("a", 1);
        new Required("a");
        new Required(1, "a");
        new Everything();
        new Everything("a");
        new Everything("a", 1);
        new Qualified("a", 1);
        new Validated();
        new Validated("a");
        new Built("a", 1);
        new Built("a");
        // 不报带类体的、静态工厂方法和带限定词的
        new Mutable("a") {};
        Factory.of();
        outer.new Inner();
    }
    static class Child extends Required {
        Child() { super("a"); }
    }
}
//- /app/Mutable.java
package app;
import lombok.*;
@Data class Mutable { private String a; private int b; }
//- /app/Required.java
package app;
import lombok.*;
@RequiredArgsConstructor class Required {
    private final String a;
    @NonNull private Integer b;
    private int c;
    private final int done = 1;
}
//- /app/Everything.java
package app;
import lombok.*;
@NoArgsConstructor(force = true) @AllArgsConstructor(access = AccessLevel.PACKAGE) class Everything {
    @Getter(AccessLevel.NONE) private String a;
    private int b;
}
//- /app/Qualified.java
package app;
@lombok.Value class Qualified { String a; int b, c; }
//- /app/Factory.java
package app;
import lombok.*;
@Data(staticConstructor = "of") class Factory { private final String a; }
//- /app/Built.java
package app;
import lombok.*;
@Value @Builder(toBuilder = true, builderMethodName = "make", access = AccessLevel.PACKAGE) class Built {
    String a;
    int b;
    int done = 1;
}
//- /app/Outer.java
package app;
import lombok.*;
class Outer { @RequiredArgsConstructor class Inner { final String a; } }
//- /app/Validated.java
package app;
import jakarta.validation.constraints.NotNull;
import lombok.Data;
@Data class Validated { @NotNull private String a; }
"#,
        );
        let calls: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            calls,
            [
                "Mutable",
                "Required",
                "Required",
                "Everything",
                "Qualified",
                "Validated",
                "Built",
                "super"
            ],
            "{diags:?}"
        );
    }

    /// javac 和 Lombok 将带可忽略字符的注解识别为 NonNull，构造器只接受一个参数。
    #[test]
    fn lombok_constructor_count_ignores_format_characters_in_annotation_names() {
        for (args, expected) in [("", 1), (r#""a""#, 0), (r#""a", 1"#, 1)] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
class Main {{ void run() {{ new A({args}); }} }}
//- /app/A.java
package app;
import lombok.*;
@Data class A {{ @Non\u200cNull String s; }}
"#
            );
            let mismatches = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
                .count();
            assert_eq!(mismatches, expected, "{args}");
        }
    }

    /// 有一处不认得就不报。
    #[test]
    fn lombok_constructor_count_is_silent_when_uncertain() {
        for class in [
            // 非空注解的清单随版本变化，名字也可能来自别处
            r#"import lombok.*; @Data class A { @org.jetbrains.annotations.NotNull String s; }"#,
            r#"import lombok.*; import jakarta.annotation.Nonnull; @Data class A { @Nonnull String s; }"#,
            r#"import lombok.*; import jakarta.annotation.*; @Data class A { @Nonnull String s; }"#,
            r#"import lombok.*; import static app.Tags.NonNull; @Data class A { @NonNull String s; }"#,
            r#"import lombok.Data; import other.NonNull; @Data class A { @NonNull String s; }"#,
            r#"import lombok.*; @Data class A { @NonNull String s; @interface NonNull {} }"#,
            r#"import lombok.*; @Data class A { java.lang.@NonNull String s; }"#,
            // 构建器
            r#"import lombok.*; @Builder @RequiredArgsConstructor class A { @Builder.Default final String s = ""; }"#,
            r#"import lombok.*; import lombok.experimental.*; @Data @SuperBuilder class A { String s; }"#,
            r#"import lombok.*; @Data class A { String s; @Builder static A of(String s) { return null; } }"#,
            r#"import lombok.*; import lombok.experimental.*; @Builder(builderClassName = "B", builderMethodName = "b") @SuperBuilder class A { String s; }"#,
            r#"import lombok.*; @Builder(builderMethodName = "a" + "b") class A { String s; }"#,
            r#"import lombok.*; @Builder(builderClassName = "*B") class A { String s; }"#,
            // 合成时把 `$` 当作分隔符
            r#"import lombok.*; @interface My$AllArgsConstructor {} @Data @My$AllArgsConstructor class A { String s; }"#,
            r#"import lombok.*; @interface My$NonFinal {} @Value class A { @My$NonFinal String s = ""; }"#,
            r#"import lombok.*; import other.X; @X.Builder @Data class A { String s; }"#,
            // 别的影响字段或构造器的注解
            r#"import lombok.*; import lombok.experimental.*; @FieldDefaults(makeFinal = true) @RequiredArgsConstructor class A { String s; }"#,
            r#"import lombok.*; import lombok.experimental.*; @Value class A { @NonFinal String s = ""; }"#,
            r#"import lombok.*; import lombok.experimental.*; @UtilityClass @AllArgsConstructor class A { String s; }"#,
            r#"import lombok.*; @Data(staticConstructor = "of") @Value class A { String s; }"#,
            // 别的库里同名的注解
            r#"import lombok.*; import other.AllArgsConstructor; @Getter @AllArgsConstructor class A { String s; }"#,
            r#"import lombok.Getter; @Getter @AllArgsConstructor class A { String s; }"#,
            r#"import lombok.*; import org.jetbrains.annotations.*; @Data class A { @NotNull String s; }"#,
            r#"import lombok.*; import jakarta.validation.constraints.*; import org.jetbrains.annotations.*; @Data class A { @NotNull String s; }"#,
            r#"import lombok.*; import static jakarta.validation.constraints.*; @Data class A { @NotNull String s; }"#,
            r#"import lombok.*; import jakarta.validation.constraints.*; @Data class A { @NotNull String s; @interface NotNull {} }"#,
            r#"import lombok.Getter; import org.springframework.beans.factory.annotation.*; @Getter @Value class A { String s; }"#,
            // 正在输入的字段
            "import lombok.*; @AllArgsConstructor class A { String s; String t; int }",
            "import lombok.*; @AllArgsConstructor class A { String s; String t; int; }",
            "import lombok.*; @AllArgsConstructor class A { String s; String t, ; }",
            "import lombok.*; @Data class A { final String s; final String t; private final }",
            // 参数不是直接写的简单值
            r#"import lombok.*; import static lombok.AccessLevel.NONE; @AllArgsConstructor(access = NONE) class A { String s; }"#,
            "import lombok.*; @AllArgsConstructor(access = AccessLevel.N\\u004fNE) class A { String s; }",
            r#"import lombok.*; @AllArgsConstructor(staticName = "o" + "f") class A { String s; }"#,
        ] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
class Main {{ void run() {{ new A(); new A("a"); new A(1); new A("a", 1); }} }}
class Sub extends A {{ Sub() {{ super(1); }} }}
//- /app/A.java
package app; {class}
"#
            );
            let mismatches = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
                .count();
            assert_eq!(mismatches, 0, "{class}");
        }
    }

    /// Lombok 当作没有带 `@Tolerate` 的构造器，照样生成自己的。
    #[test]
    fn lombok_constructors_next_to_a_tolerated_one() {
        for class in [
            "import lombok.*; import lombok.experimental.*; @Data class A { String s; @Tolerate A(int i) {} }",
            "import lombok.*; import lombok.experimental.*; @Data @Accessors(chain = true) class A { String s; @Tolerate A(int i) {} }",
            "import lombok.Data; import lombok.experimental.Tolerate; import jakarta.validation.constraints.*; @Data class A { @NotNull String s; @Tolerate A(int i) {} }",
            r#"import org.springframework.beans.factory.annotation.Value; @lombok.Data class A { @Value("x") String s; @lombok.experimental.Tolerate A(int i) {} }"#,
        ] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
class Main {{
    Object none = new A();
    Object one = new A(1);
    Object two = new A(1, 2);
}}
//- /app/A.java
package app; {class}
"#
            );
            let mismatches = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
                .count();
            assert_eq!(mismatches, 1, "{class}");
        }
    }

    /// 不影响构造器的注解；没有生成构造器的注解时是默认的无参构造器。
    #[test]
    fn lombok_constructor_count_with_other_annotations() {
        for (class, accepted) in [
            ("import lombok.*; @Getter @Setter class A { String s; }", 0),
            ("import lombok.*; class A { @Getter @Setter String s; }", 0),
            ("import lombok.*; @lombok.extern.slf4j.Slf4j class A { String s; }", 0),
            ("import lombok.*; @Getter class A { final String s; A(String s) { this.s = s; } }", 1),
            ("import lombok.*; import lombok.experimental.*; @Data @Accessors(chain = true) class A { String s; }", 0),
            ("import lombok.Data; import lombok.experimental.Accessors; @Data class A { @Accessors(fluent = true, chain = false) final String s; }", 1),
            (r#"import lombok.*; import lombok.experimental.*; @Data @Accessors(prefix = "f") class A { String s; }"#, 0),
            ("import lombok.*; import java.util.*; import jakarta.validation.constraints.*; @Data class A { @NotNull String s; }", 0),
            ("import lombok.*; import javax.validation.constraints.*; @AllArgsConstructor class A { @NotNull String s; }", 1),
            (r#"import lombok.Data; import org.springframework.beans.factory.annotation.Value; @Data class A { @Value("x") String s; }"#, 0),
            (r#"import lombok.Value; @Value class A { @org.springframework.beans.factory.annotation.Value("x") String s; }"#, 1),
            ("import lombok.*; @Data class A { String s; @SneakyThrows void run() {} @Synchronized void stop() {} }", 0),
            ("import lombok.*; import org.jetbrains.annotations.NotNull; @Data class A { String s; @NotNull String name() { return s; } }", 0),
        ] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
class Main {{ void run() {{ new A(); new A("a"); new A("a", 1); }} }}
//- /app/A.java
package app; {class}
"#
            );
            let mismatches = |text: &str| {
                check(text)
                    .into_iter()
                    .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
                    .count()
            };
            assert_eq!(mismatches(&text), 2, "{class}");
            // 参数个数对的那一个不报
            let accepted = ["new A();", r#"new A("a");"#][accepted];
            let only = text.replace(r#"new A(); new A("a"); new A("a", 1);"#, accepted);
            assert_eq!(mismatches(&only), 0, "{class}");
        }
    }

    /// 构造器的个数确定时，方法叫什么不一定确定：不能因此报方法不存在。
    #[test]
    fn lombok_constructor_count_does_not_imply_method_names() {
        for (class, call) in [
            (
                r#"@lombok.experimental.Accessors(prefix = "long") class Outer { @lombok.Getter @lombok.extern.java.Log static class A { int longName; } }"#,
                "getName",
            ),
            (
                r#"class Outer { @lombok.Data(staticConstructor = "of") @lombok.experimental.Accessors(chain = true) static class A { int n; A(int n) {} } }"#,
                "of",
            ),
        ] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
class Main {{ void run(Outer.A a) {{ a.{call}(); new Outer.A("", ""); }} }}
//- /app/Outer.java
package app; {class}
"#
            );
            let codes: Vec<_> = check(&text).into_iter().map(|(code, _)| code).collect();
            assert_eq!(codes, [DiagnosticCode::ArgumentMismatch], "{class}");
        }
    }

    /// 只多报这一条：外层泛型调用的推断不受影响。
    #[test]
    fn lombok_constructor_count_does_not_affect_inference() {
        let diags = check(
            r#"
//- /app/Main.java
package app;
import java.util.*;
import java.util.function.Function;
class Main {
    interface Batch<T, A, R> {}
    interface SetOf<T> { <R, A> R apply(Batch<? super T, A, R> b); }
    static <T, K> Batch<T, ?, Map<K, List<T>>> batch(Function<? super T, ? extends K> f, D d) { return null; }
    Map<String, List<Integer>> run(SetOf<Integer> s) {
        return s.apply(batch(Object::toString, new D()));
    }
}
//- /app/D.java
package app;
@lombok.Value class D { int n; }
"#,
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].0, DiagnosticCode::ArgumentMismatch);
    }

    /// 类型名可能指的是另一个同名的类时不报；确定是哪个类时照常报。
    #[test]
    fn lombok_constructor_count_needs_a_certain_class() {
        for (main, expected) in [
            ("class Main { Object o = new A(); }", 1),
            ("class Main { Object o = new app.A(); }", 1),
            ("import lib.Item; class Main { Object o = new Item(); }", 1),
            ("class Main { Object o = new lib.Base.Shared(); }", 1),
            ("class Main { @lombok.Value static class A { int n; } Object o = new A(); }", 1),
            ("class Main extends lib.Base { Object o = new Shared(); }", 1),
            ("class Main { void f() { class B {} new A(); new Object() { Object o = new A(); }; } }", 2),
            // 局部类
            ("class Main { void f() { class A {} new A(); } }", 0),
            ("class Main extends Outer { void f() { class X {} new Object() { Object o = new X(); }; } }", 0),
            ("class Main { void f() { class X {} class C extends Outer { Object o = new X(); } } }", 0),
            // 没有登记成类的匿名类
            ("class Main { Object o = new Box<>() { class A {} Object p = new A(); }; }", 0),
            // 继承来的包私有成员类型，中间隔着别的包
            ("class Main extends lib.Mid { Object o = new Item(); }", 0),
            // 构建器的类名没建模
            ("import lombok.*; @Builder(builderClassName = \"A\" + \"\") class Main { int n; static Object o = new A(); }", 0),
            ("class Main extends Job { Object o = new IntBuilder(); }", 0),
            // 解析不了的导入
            ("import app.Job.A; class Main { Object o = new A(); }", 0),
        ] {
            let text = format!(
                r#"
//- /app/Main.java
package app;
{main}
//- /app/A.java
package app;
@lombok.Value class A {{ int n; }}
//- /app/IntBuilder.java
package app;
@lombok.Value class IntBuilder {{ int n; }}
//- /app/Item.java
package app;
class Item {{}}
//- /app/Box.java
package app;
class Box<T> {{}}
//- /app/Job.java
package app;
class Job {{ @lombok.Builder static int make(int a) {{ return a; }} }}
//- /app/Outer.java
package app;
class Outer {{ @lombok.Value static class X {{ int n; }} @lombok.Value static class Item {{ int n; }} }}
//- /lib/Mid.java
package lib;
public class Mid extends app.Outer {{}}
//- /lib/Base.java
package lib;
public class Base {{ @lombok.Value public static class Shared {{ int n; }} }}
//- /lib/Item.java
package lib;
@lombok.Value public class Item {{ int n; }}
"#
            );
            let mismatches = check(&text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
                .count();
            assert_eq!(mismatches, expected, "{main}");
        }
    }

    /// `@ExtensionMethod` 给任意接收者类型加方法：带它的类（以及嵌套在里面的类）里不报找不到成员。
    #[test]
    fn lombok_extension_method_keeps_member_suppression() {
        let diags = check(
            r#"
//- /app/Main.java
package app;
import lombok.experimental.ExtensionMethod;
@ExtensionMethod(Utils.class)
class Main {
    void run() {
        "a".twice();
        new Main().generatedExtension();
    }
    static class Nested {
        void run() {
            "a".twice();
        }
    }
}
//- /app/Utils.java
package app;
class Utils {
    public static String twice(String s) { return s + s; }
}
//- /lombok/experimental/ExtensionMethod.java
package lombok.experimental;
public @interface ExtensionMethod { Class<?>[] value() default {}; }
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 括号里的 lambda 实参和不带括号的一样：同参数个数的重载不止一个时目标类型不确定，
    /// 不按选中的那个函数式接口报未处理的异常。javac 编译通过（选 `Throwing`）。
    #[test]
    fn parenthesized_lambda_with_competing_overloads_reports_no_unhandled_exception() {
        let diags = check(
            r#"
import java.io.IOException;

class Main {
    interface Plain { Object f(String s); }
    interface Throwing { String f(String s) throws IOException; }
    static void use(Plain other) {}
    static void use(Throwing fn) {}
    static String read(String s) throws IOException { return s; }
    void test() { use(((String s) -> { return read(s); })); }
}
"#,
        );
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::UnhandledException),
            "{diags:?}"
        );
    }

    /// switch 选择器：`long` / `float` / `double` / `boolean` 需要基本类型模式的预览，
    /// 可转换为 int 的类型、包装类、`String` 不报。
    #[test]
    fn switch_selector_types() {
        let diags = check(
            r#"
class Main {
    void m(long l, float f, double d, boolean z, int i, char c, Integer boxed, String s) {
        switch (l) {}
        switch (f) {}
        switch (d) {}
        switch (z) {}
        switch (i) {}
        switch (c) {}
        switch (boxed) {}
        switch (s) {}
    }
}
"#,
        );
        let selectors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::FeatureNotAvailable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(selectors, ["l", "f", "d", "z"], "{diags:?}");
    }

    /// 静态上下文里 `new` 非静态的成员类需要一个外层实例；静态成员类、局部类、
    /// `outer.new Inner()` 和实例上下文都不报。
    #[test]
    fn inner_class_instantiation_needs_an_enclosing_instance() {
        let diags = check(
            r#"
class Main {
    class Inner {}
    static class Nested {}

    static Inner inStaticMethod() { return new Inner(); }
    static Nested staticNested() { return new Nested(); }
    Inner inInstanceMethod() { return new Inner(); }
    void qualified(Main main) { main.new Inner(); }
    static void locals() {
        class Local {}
        new Local();
        class InStatic {
            Inner nested() { return new Inner(); }
        }
        new InStatic().nested();
    }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["Inner", "Inner"], "{diags:?}");
    }

    #[test]
    fn local_class_creation_needs_instance_of_its_declaration_context() {
        let diags = without_unused(check(
            r#"
class Creation {
    void instance() {
        class Plain {}
        class Nested { static Object bad() { return new Plain(); } }
        class Good { Object ok() { return new Plain(); } }
        new Plain();
    }
    static void staticNoCapture() {
        class Plain {}
        class Nested { static Object ok() { return new Plain(); } }
        new Plain();
    }
    void instanceRecord() {
        record R(int v) {}
        class Nested { static Object ok() { return new R(1); } }
    }
    void instanceEnum() {
        enum E { A }
        class Nested { static Object ok() { return E.A; } }
    }
}
"#,
        ));
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(errors, ["Plain"], "{diags:?}");
    }

    /// `outer.new Inner()`：限定符的类型是已知的类、继承链可靠却没有这个成员类时报告
    /// （javac: cannot find symbol），外层类的同名成员类不算数。限定符上有这个成员类
    /// （含继承来的）、没有限定符的 `new Inner()` 都不报。
    #[test]
    fn qualified_new_requires_the_inner_class_on_the_qualifier() {
        let diags = check(
            r#"
class A {}
class B {
    class I {}
    void bad(A a) { a.new I(); }
}
class Outer { class I {} }
class Use {
    void ok(Outer o) { o.new I(); }
    void okChained() { new Outer().new I(); }
    class Own {}
    void okThis() { this.new Own(); }
}
class Sub extends Outer {
    void okInherited(Sub s) { s.new I(); }
}
class Holder {
    class Inner {}
    Inner okInstance() { return new Inner(); }
}
class LocalHolder {
    void okLocal() {
        class Local { class Inner {} }
        Local l = new Local();
        l.new Inner();
    }
}
class G<T extends Outer> {
    void okTypeParam(T t) { t.new I(); }
}
"#,
        );
        let unresolved: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unresolved, ["I"], "{diags:?}");
    }

    /// 类型参数上界里的交叉类型：至多一个类，且必须是第一个组件（JLS 4.4）。
    /// `T extends String & Number` 的 `Number` 是第二个类，javac 报 interface expected here。
    #[test]
    fn intersection_bounds_need_interfaces_after_the_first_component() {
        let diags = check(
            r#"
class BadBound<T extends String & Number> {}
class BadBound2<T extends Number & String> {}
class BadBound3<T extends Runnable & String & Number> {}
class GoodBound<T extends Runnable & AutoCloseable> {}
class GoodBound2<T extends String & Runnable> {}
class GoodBound3<T extends Number & Comparable<Number>> {}
class MethodBound {
    <T extends Runnable & Number> void bad() {}
    <T extends Runnable & AutoCloseable> void good() {}
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            reported,
            ["Number", "String", "String", "Number", "Number"],
            "{diags:?}"
        );
    }

    /// 强制转换里的交叉类型：同样至多一个类且必须在第一位（JLS 15.16）。
    #[test]
    fn intersection_casts_need_interfaces_after_the_first_component() {
        let diags = check(
            r#"
class Casts {
    void bad() {
        Object a = (Runnable & String) null;
        Object b = (String & Number) null;
    }
    void good() {
        Object a = (Runnable & AutoCloseable) null;
        Object b = (String & Runnable) null;
    }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(reported, ["String", "Number"], "{diags:?}");
    }

    /// 名字、形参个数相同，形参擦除之后也相同、又互不覆写的方法是 javac 的 name clash：
    /// 原始类型对参数化类型、静态方法、返回类型不同都算，真正的覆写（返回类型协变）不算。
    #[test]
    fn methods_clashing_after_erasure() {
        let diags = check(
            r#"
import java.util.Collection;
import java.util.List;

class Main {
    void f(List<String> l) {}
    void f(List<Integer> l) {}

    void g(List l) {}
    void g(List<String> l) {}

    static void h(List<String> l) {}
    static void h(List<Integer> l) {}

    List<String> k(List<String> l) { return null; }
    List<Integer> k(List<Integer> l) { return null; }

    void legal(List<String> l) {}
    void legal(List<Integer> l, int times) {}
    void legal(Collection<String> c) {}

    List<String> covariant() { return null; }
}

class Sub extends Main {
    @Override java.util.ArrayList<String> covariant() { return null; }
}
"#,
        );
        let clashes: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NameClash)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(clashes, ["f", "g", "h", "k"], "{diags:?}");
    }

    /// 循环继承报在环上的每个类上；合法的菱形和多层继承不报。
    #[test]
    fn cyclic_inheritance_is_reported() {
        let diags = check(
            r#"
class A extends B {}
class B extends A {}
class Self extends Self {}
interface I extends J {}
interface J extends I {}
class C extends D {}
class D extends C {}
class Sub extends A {}
interface Root {}
interface Left extends Root {}
interface Right extends Root {}
class Diamond implements Left, Right {}
class Middle extends Diamond {}
class Leaf extends Middle {}
class Outer {
    void f() {
        class Local extends Local {}
    }
}
"#,
        );
        let cycles: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::CyclicInheritance)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            cycles,
            ["A", "B", "Self", "I", "J", "C", "D", "Local"],
            "{diags:?}"
        );
    }

    /// #398：类型参数的上界成环（`T extends T`、`T extends U, U extends T`）报循环继承，
    /// 和类一样只报在环上声明最靠前的那个上；F-bounded 的 `T extends Comparable<T>`、
    /// 上界里的类类型实参不构成环。
    #[test]
    fn cyclic_type_parameter_bounds_are_reported() {
        let diags = check(
            r#"
class Self<T extends T> {}
class Mutual<T extends U, U extends T> {}
class Chain<T extends U, U extends V, V extends T> {}
class TwoCycles<T extends T, U extends U> {}
class Fine<T extends Comparable<T>> {}
class Fine2<T extends U, U extends java.util.List<T>> {}
class Fine3<T extends Object & Comparable<T>, U extends T> {}
"#,
        );
        let cycles: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::CyclicInheritance)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(cycles, ["T", "T", "T", "T", "U"], "{diags:?}");
        assert_eq!(diags.len(), 5, "{diags:?}");
    }

    /// #399 / #400：`new T()` 和 `T.class`（含 `T[].class`）都不合法；
    /// `new Object()`、`Integer.class` 在泛型类里合法。
    #[test]
    fn rejects_type_variable_instantiation_and_class_literal() {
        let diags = check(
            r#"
class New<T> {
    Object a = new T();
    Object b = T.class;
    Object c = T[].class;
    Object ok = new Object();
    Class<?> ok2 = Integer.class;
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["T", "T.class", "T[].class"], "{diags:?}");
        assert_eq!(diags.len(), 3, "{diags:?}");
    }

    /// #402：类型实参个数和类型参数对不上（`java.util.List<String, Integer>`），带限定名的
    /// 类型也算；正确的个数、限定类型里每一段的正确个数都不报。
    #[test]
    fn wrong_number_of_type_arguments() {
        let diags = check(
            r#"
class Main {
    java.util.List<String, Integer> bad;
    java.util.Map<String> bad2;
    java.util.List<String> ok;
    java.util.Map<String, Integer> ok2;
    Outer<String>.Inner<Integer> ok3;
}
class Outer<T> { class Inner<U> {} }
"#,
        );
        let messages: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        // 报在类型实参列表上
        assert_eq!(messages, ["<String, Integer>", "<String>"], "{diags:?}");
        assert_eq!(diags.len(), 2, "{diags:?}");
    }

    /// #401：通配符参数化类型上的成员访问先做捕获转换。
    /// `List<? extends Number>.add(1)`、把 `List<? super Integer>.get(0)` 赋给 `Integer`
    /// 都报错；读到上界、写到下界、同一个捕获变量之间传值不报。
    #[test]
    fn wildcard_capture_on_member_access() {
        let diags = check(
            r#"
import java.util.List;
class Cap {
    void write(List<? extends Number> up) { up.add(1); }
    void read(List<? super Integer> down) { Integer i = down.get(0); }
    void okRead(List<? extends Number> up) { Number n = up.get(0); }
    void okWrite(List<? super Integer> down) { down.add(1); }
}
class Box<T extends Number> {
    T get() { return null; }
    void set(T value) {}
    void read(Box<? super Integer> box) { Integer i = box.get(); }
    void okRead(Box<? super Integer> box) { Number n = box.get(); }
    void okWrite(Box<? super Integer> box) { box.set(1); }
    void badWrite(Box<? super Integer> box) { box.set(1.0); }
    void badExtends(Box<? extends Integer> box) { box.set(1); }
}
"#,
        );
        // 未使用的局部变量另有 UnusedLocal，这里只看类型错误
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                (DiagnosticCode::ArgumentMismatch, "add"),
                (DiagnosticCode::TypeMismatch, "down.get(0)"),
                (DiagnosticCode::TypeMismatch, "box.get()"),
                (DiagnosticCode::ArgumentMismatch, "set"),
                (DiagnosticCode::ArgumentMismatch, "set"),
            ],
            "{diags:?}"
        );
    }

    /// 指定代码的所有诊断文案（用来核对双语文案）。
    fn messages_with_code(text: &str, code: DiagnosticCode) -> Vec<String> {
        let fx = fixture(text);
        let file = fx.file().source;
        diagnostics(&fx.db, file, &DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.code == code)
            .map(|d| d.message)
            .collect()
    }

    /// `return` 只能出现在方法、构造器或 lambda 体里。实例/静态初始化块和字段初值里的
    /// 匿名类初始化块直接落在类体里，javac 报 `return outside method`（见 #293）。
    #[test]
    fn reports_return_outside_method() {
        let diags = check(
            r#"
class T {
    { return; }
    static { return; }
    static { return 1; }
    Object anon = new Object() { { return; } };
}
"#,
        );
        let returns: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::MisplacedReturn)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            returns,
            ["return;", "return;", "return 1;", "return;"],
            "{diags:?}"
        );
        // 带值的 `return` 现在只报 MisplacedReturn，不再叠加 return_values 的 TypeMismatch
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );
    }

    /// 方法、构造器、lambda 以及局部类方法里的 `return` 都是合法的，不能被误报。
    #[test]
    fn accepts_return_inside_callables() {
        let diags = check(
            r#"
class T {
    int method(int x) { return x; }
    void bare() { return; }
    T() { return; }
    Runnable lambda = () -> { return; };
    void local() {
        class Local { int value() { return 1; } }
        System.out.println(new Local().value() + lambda.hashCode());
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::MisplacedReturn),
            "{diags:?}"
        );
    }

    /// 记录模式从 Java 21、模式变量从 Java 16 开始才有：之前的语言级别不按它们的规则报错。
    #[test]
    fn pattern_rules_follow_language_level() {
        let source = r#"
class Main {
    record Point(int x, int y) {}
    void f(Object a, Object b) {
        if (a instanceof var(var x, var y)) {}
        if (a instanceof String k && b instanceof Integer k) {}
    }
}
"#;
        let codes_at = |level| {
            let fx = test_fixture::fixture_with_level(source, level);
            let file = fx.file().source;
            let mut codes: Vec<DiagnosticCode> =
                diagnostics(&fx.db, file, &DiagnosticsConfig::default())
                    .into_iter()
                    .map(|d| d.code)
                    .filter(|c| {
                        matches!(
                            c,
                            DiagnosticCode::InvalidPattern | DiagnosticCode::DuplicateVariable
                        )
                    })
                    .collect();
            codes.sort_by_key(|c| c.as_str());
            codes
        };
        assert_eq!(codes_at(15), vec![]);
        assert_eq!(codes_at(20), vec![DiagnosticCode::DuplicateVariable]);
        assert_eq!(
            codes_at(21),
            vec![
                DiagnosticCode::DuplicateVariable,
                DiagnosticCode::InvalidPattern
            ]
        );
    }

    /// 方法和构造器的形参不能重名，没有方法体的抽象方法和接口方法也一样（javac: variable a is
    /// already defined in method m）；接收者参数、记录头、不同方法之间的同名不算。
    #[test]
    fn duplicate_method_parameters() {
        let duplicates = |text: &str| -> Vec<String> {
            check(text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
                .map(|(_, text)| text)
                .collect()
        };
        assert_eq!(
            duplicates("class Main { void f(int a, String a) {} }"),
            ["a"]
        );
        assert_eq!(
            duplicates("class Main { Main(int a, int b, long a) {} }"),
            ["a"]
        );
        assert_eq!(
            duplicates("interface Main { void f(int a, int a); }"),
            ["a"]
        );
        assert_eq!(
            duplicates("abstract class Main { abstract void f(int a, int... a); }"),
            ["a"]
        );
        assert_eq!(
            duplicates("class Main { void f(int a, int a, int a) {} }"),
            ["a", "a"]
        );
        assert!(duplicates(
            "class Outer { class Inner { Inner(Outer Outer.this, int Outer) {} } }"
        )
        .is_empty());
        assert!(duplicates(
            "class Main { void f(int a) {} void g(int a, int b) { class L { void h(int a, int b) {} } } }"
        )
        .is_empty());
        assert!(duplicates(
            "record Main(int a, int b) { Main(int a, int b) { this.a = a; this.b = b; } }"
        )
        .is_empty());
    }

    /// 模式变量就是局部变量（JLS §6.3、§14.30）：不能遮蔽已有的局部变量，它的作用域里
    /// 也不能再声明同名局部变量；字段、不同 case 分支、不同方法里的同名不算。
    #[test]
    fn pattern_variables_collide_with_locals() {
        let duplicates = |text: &str| -> Vec<String> {
            check(text)
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
                .map(|(_, text)| text)
                .collect()
        };
        // javac: variable s is already defined in method ...
        assert_eq!(
            duplicates(
                r#"class Main { void f(Object o) { String s = "a"; if (o instanceof String s) { } } }"#
            ),
            ["s"]
        );
        assert_eq!(
            duplicates(
                r#"class Main { void f(Object o) { if (o instanceof String s) { String s = "a"; } } }"#
            ),
            ["s"]
        );
        assert_eq!(
            duplicates(
                r#"class Main { static int f(Object o) { String s = "a"; return switch (o) { case String s -> 1; default -> 2; }; } }"#
            ),
            ["s"]
        );
        assert_eq!(
            duplicates(
                r#"class Main { void f(Object o) { switch (o) { case String s -> { String s = "a"; } default -> {} } } }"#
            ),
            ["s"]
        );
        assert_eq!(
            duplicates(
                r#"class Main { void f(Object o) { while (o instanceof String s) { String s = "x"; } } }"#
            ),
            ["s"]
        );
        assert_eq!(
            duplicates(
                r#"class Main { void f(Object o) { if (!(o instanceof String s)) return; String s = "a"; } }"#
            ),
            ["s"]
        );
        // javac 接受：else 分支不在模式变量的作用域里，之后重新声明也可以；不同 case、
        // 不同方法、块外、字段互不相干。
        let clean = r#"
class Main {
    String s;
    void elseBranch(Object o) {
        if (o instanceof String s) { } else { String s = "a"; }
    }
    void afterIf(Object o) {
        if (o instanceof String s) { }
        String s = "a";
    }
    int cases(Object o) {
        return switch (o) { case String s -> 1; case Integer s -> 2; default -> 3; };
    }
    int colonCases(Object o) {
        switch (o) { case String s: return 1; case Integer s: return 2; default: return 3; }
    }
    void first(Object o) { if (o instanceof String s) { } }
    void second(Object o) { if (o instanceof Integer s) { } }
    void laterBlock(Object o) {
        { if (o instanceof String s) { } }
        String s = "a";
    }
    void afterWhile(Object o) {
        while (o instanceof String s) { }
        String s = "a";
    }
    void afterReturn(Object o) {
        if (o instanceof String s) return;
        String s = "a";
    }
}
"#;
        assert_eq!(duplicates(clean), Vec::<String>::new());
    }

    /// issue #603：解构模式只能用在记录类上，普通类和枚举都不行（嵌套的记录模式里也一样）。
    #[test]
    fn record_pattern_type_must_be_record() {
        let diags = check(
            r#"
class NRPoint { }
class NR1 { boolean m(Object o) { return o instanceof NRPoint(int i); } }
class NR2 { int m(Object o) { return switch (o) { case NRPoint(int i) -> i; default -> 0; }; } }
record NRBox(NRPoint p) { }
class NR3 { boolean m(Object o) { return o instanceof NRBox(NRPoint(int i)); } }
enum NREnum { A }
class NR4 { boolean m(Object o) { return o instanceof NREnum(var x); } }
"#,
        );
        let invalid: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidPattern)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            invalid,
            ["NRPoint", "NRPoint", "NRPoint", "NREnum"],
            "{diags:?}"
        );
    }

    /// issue #604：参数化的记录模式也要做“安全转换”检查，原始类型、类型变量和通配符
    /// 捕获都不能直接匹配具体类型实参；安全的参数化模式不能误报。
    #[test]
    fn record_pattern_requires_safe_cast() {
        let diags = check(
            r#"
record PRBox<T>(T t) { }
class PR1 { boolean m(Object o) { return o instanceof PRBox<String>(String s); } }
class PR2 { boolean m(Object o) { return o instanceof PRBox<String>(var s); } }
class PR3 { <T> boolean m(T t) { return t instanceof PRBox<T>(var x); } }
class PR4 { boolean m(PRBox<? extends String> b) { return b instanceof PRBox<String>(String s); } }
class PR5<T> {
    boolean m(PRBox<String> b, PRBox<?> w, PRBox<? extends CharSequence> c) {
        return b instanceof PRBox<String>(String s)
            || b instanceof PRBox<? extends CharSequence>(CharSequence s)
            || w instanceof PRBox(var x)
            || c instanceof PRBox(CharSequence s);
    }
}
record Bounded<T extends Number>(T value) { }
class PR6 { boolean m(Object o) { return o instanceof Bounded<? extends Number>(var v); } }
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "PRBox<String>",
                "PRBox<String>",
                "PRBox<T>",
                "PRBox<String>"
            ],
            "{diags:?}"
        );
    }

    /// issue #606：记录组件是 sealed 类型时，嵌套类型模式（`Root(A _)`）按组件组合
    /// 覆盖也要算穷尽；只覆盖一个子类型时仍然报未穷尽。
    #[test]
    fn nested_type_patterns_in_record_switch_are_exhaustive() {
        let diags = check(
            r#"
sealed interface NE1 permits NE1A, NE1B { }
record NE1A() implements NE1 { }
record NE1B() implements NE1 { }
record NE1Root(NE1 b) { }
class NE1X { int m(NE1Root r) { return switch (r) { case NE1Root(NE1A _) -> 1; case NE1Root(NE1B _) -> 2; }; } }
sealed interface NE2 permits NE2A, NE2B { }
final class NE2A implements NE2 { }
final class NE2B implements NE2 { }
record NE2Root(NE2 b) { }
class NE2X { int m(NE2Root r) { return switch (r) { case NE2Root(NE2A _) -> 1; case NE2Root(NE2B _) -> 2; }; } }
sealed interface NE3 permits NE3A, NE3B, NE3C { }
record NE3A() implements NE3 { }
record NE3B() implements NE3 { }
record NE3C() implements NE3 { }
record NE3Root(NE3 b) { }
class NE3X { int m(NE3Root r) { return switch (r) { case NE3Root(NE3A _) -> 1; case NE3Root(NE3B _) -> 2; case NE3Root(NE3C _) -> 3; }; } }
sealed interface NE4 permits NE4A, NE4B { }
record NE4A() implements NE4 { }
record NE4B() implements NE4 { }
record NE4Root(NE4 a, NE4 b) { }
class NE4X { int m(NE4Root r) { return switch (r) { case NE4Root(NE4A _, NE4A _) -> 1; case NE4Root(NE4A _, NE4B _) -> 2; case NE4Root(NE4B _, NE4A _) -> 3; case NE4Root(NE4B _, NE4B _) -> 4; }; } }
class NE5X { int m(NE1Root r) { return switch (r) { case NE1Root(NE1A _) -> 1; }; } }
class NE6X { int m(Object o) { return switch (o) { case NE1Root(NE1A _) -> 1; case NE1Root(NE1B _) -> 2; }; } }
"#,
        );
        let non_exhaustive: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(non_exhaustive, ["switch", "switch"], "{diags:?}");
    }

    /// issue #607：记录模式的分量子模式也会支配后面的标签。
    #[test]
    fn nested_record_patterns_are_dominated() {
        let diags = check(
            r#"
record NDObj() { }
record NDRoot(Object o) { }
class ND1 { int m(NDRoot r) { return switch (r) { case NDRoot(Object o) -> 1; case NDRoot(NDObj()) -> 2; }; } }
sealed interface NDB permits NDB1, NDB2 { }
record NDB1() implements NDB { }
record NDB2() implements NDB { }
record NDBRoot(NDB b) { }
class ND2 { int m(NDBRoot r) { return switch (r) { case NDBRoot(NDB b) -> 1; case NDBRoot(NDB1 _) -> 2; }; } }
record NDOther() { }
record NDObject() { }
record NDRoot2(Object o) { }
class ND3 { int m(NDRoot2 r) { return switch (r) { case NDRoot2(Object o) -> 1; case NDRoot2(NDOther _) -> 2; }; } }
class ND4 { int m(NDRoot2 r) { return switch (r) { case NDRoot2(NDObject _) -> 1; case NDRoot2(NDOther _) -> 2; }; } }
"#,
        );
        let dominated: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DominatedCase)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            dominated,
            ["NDRoot(NDObj())", "NDBRoot(NDB1 _)", "NDRoot2(NDOther _)"],
            "{diags:?}"
        );
    }

    /// issue #608：switch 表达式的结果要和赋值、`yield`、返回、强制转换和条件表达式的
    /// 目标类型比较。
    #[test]
    fn switch_expression_results_are_checked_against_target() {
        let diags = check(
            r#"
class ST1 { int m(int x) { int y = switch (x) { default -> "s"; }; return y; } }
class ST2 { int m(int x) { int y = switch (x) { default -> { yield "s"; } }; return y; } }
class ST3 { String m(int x) { return switch (x) { default -> 1; }; } }
class ST4 { int m(int x) { int y = (switch (x) { default -> "s"; }); return y; } }
class ST5 { int m(int x) { int y; y = switch (x) { default -> "s"; }; return y; } }
class ST6 { int m(int x) { return (int) (switch (x) { default -> "s"; }); } }
class ST7 { int m(int x) { return true ? switch (x) { default -> "s"; } : 0; } }
class ST8 { int m(int x) { int y = switch (x) { default -> 1; }; return y; } }
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 7, "{diags:?}");
    }

    /// issue #619：条件不是常量表达式的循环可能正常结束，之后的模式变量不算确定匹配；
    /// 字面量 `true` 的死循环仍然算。
    #[test]
    fn non_constant_loop_condition_does_not_match_pattern_variable() {
        let diags = check(
            r#"
class PS1 {
    static void n(Object o, int x) {
        if (!(o instanceof String s)) { while (x == 0 || true) { } }
        s.length();
    }
    static void ok(Object o) {
        if (!(o instanceof String s)) { while (true) { } }
        s.length();
    }
    static void ok2(Object o) {
        if (!(o instanceof String s)) { for (;;) { } }
        s.length();
    }
}
"#,
        );
        let unresolved: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedName)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unresolved, ["s"], "{diags:?}");
    }

    /// `a: b: while (..)` 里的 `break a` 同样跳出循环：循环之后，条件为假时引入的模式变量不再有效，
    /// 同名的字段重新可见。javac 扫描循环体时不为内层循环登记 `break`，
    /// 所以内层 `while (true) break;` 之后的 `break a` 不算。
    #[test]
    fn break_to_any_label_of_a_loop_leaves_it() {
        let diags = check(
            r#"
class NL1 {
    static void w(Object o, boolean x) {
        a: b: while (!(o instanceof String s)) { if (x) break a; }
        s.length();
    }
    static void d(Object o, boolean x) {
        a: b: do { if (x) break a; } while (!(o instanceof String s));
        s.length();
    }
    static void triple(Object o, boolean x) {
        a: b: c: while (!(o instanceof String s)) { if (x) break a; }
        s.length();
    }
}
class NL2 {
    static void cont(Object o) {
        a: b: while (!(o instanceof String s)) { continue b; }
        s.length();
    }
    static void outerBlock(Object o, boolean x) {
        c: { a: b: while (!(o instanceof String s)) { if (x) break c; } s.length(); }
    }
    static void afterInnerLoop(Object o, boolean x) {
        a: b: while (!(o instanceof String s)) { while (true) break; if (x) break a; o = ""; }
        s.length();
    }
}
class NL3 {
    String s = "f";
    int field(Object o, boolean x) {
        a: b: while (!(o instanceof Integer s)) { if (x) break a; o = 1; }
        return s.length();
    }
}
"#,
        );
        let unresolved: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedName)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unresolved, ["s", "s", "s"], "{diags:?}");
        assert!(
            diags
                .iter()
                .all(|(code, _)| *code != DiagnosticCode::UnresolvedMethod),
            "{diags:?}"
        );
    }

    #[test]
    fn constant_variable_access_requires_a_type_qualified_or_simple_name() {
        let diags = check(
            r#"
class CA { static final int V=1; void f(CA obj,int x) { switch(x) { case obj.V: break; case 1: break; } } }
class CB { final int V=1; void f(int x) { switch(x) { case this.V: break; } } }
class CC { static final int V=1; void f(int x) { switch(x) { case new CC().V: break; } } }
class CD { final int V=1; void f(CD obj,int x) { switch(x) { case obj.V: break; } } }
class CE { static class Base { final int V=1; } static class Child extends Base { void f(int x) { switch(x) { case super.V: break; } } } }
class CF { static final int V=1; void f(int x) { switch(x) { case CF.V: break; case 1: break; } } }
class CG { static final int V=1; static final CG OBJ=new CG(); static final int A=OBJ.V; static final int B=A+1;
    void f(int x) { switch(x) { case A: break; case B: break; } }
}
class CH { static final int V=1; static final CH OBJ=new CH(); static final int A=OBJ.V;
    @interface N { int value(); }
    @N(OBJ.V) void f() {}
    @N(A) void g() {}
    @N(CH.V) void ok() {}
}
class CI { static final String V="a"; void f(CI obj,String x) { switch(x) { case obj.V: break; case "a": break; } } }
"#,
        );
        let count = |code| diags.iter().filter(|(actual, _)| *actual == code).count();
        assert_eq!(count(DiagnosticCode::NonConstantCaseLabel), 8, "{diags:?}");
        assert_eq!(count(DiagnosticCode::DuplicateCaseLabel), 1, "{diags:?}");
        assert_eq!(count(DiagnosticCode::InvalidAnnotation), 2, "{diags:?}");
    }

    #[test]
    fn value_qualified_constants_remain_nonconstant_in_annotation_operands() {
        let diags = check(
            r#"
class A25 {
    static final int V=1;
    static final A25 OBJ=new A25();
    static final int BAD=OBJ.V;
    static final int INDIRECT=BAD+1;
    @interface N { int value(); }
    @N(OBJ.V+1) void invalid1() {}
    @N(A25.OBJ.V) void invalid2() {}
    @N(INDIRECT+1) void invalid3() {}
    @N((BAD)) void invalid4() {}
    @N((OBJ.V)) void invalid5() {}
    @N(A25.V+1) void valid() {}
}
class A26 {
    static class T { static final int V=1; }
    static final T T=new T();
    @interface N { int value(); }
    @N(T.V) void invalid() {}
}
class A27 {
    static class Inner { static final int V=1; }
    @interface N { int value(); }
    @N(A27.Inner.V) void valid() {}
    void f(int x) { switch(x) { case A27.Inner.V: break; case 1: break; } }
}
class A28 {
    @java.lang.annotation.Target(java.lang.annotation.ElementType.TYPE_USE)
    @interface An { int[] value(); }
    static final int V=1;
    static final int A=(@An({1,2}) int) V;
    void f(int x) { switch(x) { case A: break; case 1: break; } }
}
"#,
        );
        let count = |code| diags.iter().filter(|(actual, _)| *actual == code).count();
        assert_eq!(count(DiagnosticCode::InvalidAnnotation), 6, "{diags:?}");
        assert_eq!(count(DiagnosticCode::DuplicateCaseLabel), 2, "{diags:?}");
        assert_eq!(count(DiagnosticCode::NonConstantCaseLabel), 0, "{diags:?}");
        // A malformed cyclic field reference must not create a Salsa query cycle.
        let _ = check(
            "class Cycle { static final int A=Cycle.B; static final int B=Cycle.A; void f(int x) { switch(x) { case A: break; } } }",
        );
    }

    /// issue #649：重复的 case 标签在常量折叠之后比较，命名的常量、算术表达式和字符串
    /// 常量的结果也要参与。
    #[test]
    fn duplicate_case_labels_after_constant_folding() {
        let diags = check(
            r#"
class CA { static final int A = 1; void m(int x) { switch (x) { case A: break; case 1: break; } } }
class CB { void m(int x) { switch (x) { case 1 + 1: break; case 2: break; } } }
class CC { static final String A = "a"; void m(String x) { switch (x) { case A: break; case "a": break; } } }
class CD { static final int A = 1; void m(int x) { switch (x) { case A: break; case 2: break; } } }
"#,
        );
        let duplicates: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(duplicates, ["1", "2", "\"a\""], "{diags:?}");
    }

    #[test]
    fn duplicate_case_labels_compare_compatible_char_and_int_values() {
        let diags = check(
            r#"
//- /Test.java
class CA { void m(int x) { switch (x) { case 'a': break; case 97: break; } } }
class CB { void m(char x) { switch (x) { case 97: break; case 'a': break; } } }
class CC { void m(Character x) { switch (x) { case 'a': break; case 97: break; default: break; } } }
class CD { void m(short x) { switch (x) { case 'a': break; case 97: break; } } }
class CE { void m(Short x) { switch (x) { case 'a': break; case 97: break; default: break; } } }
class CF { void m(byte x) { switch (x) { case 'a': break; case 97: break; } } }
class CG { void m(Byte x) { switch (x) { case 'a': break; case 97: break; default: break; } } }
class CH { void m(int x) { switch (x) { case (char)97: break; case 97: break; } } }
class CI { void m(int x) { switch (x) { case 97: break; case (char)97: break; } } }
class CJ { void m(char x) { switch (x) { case (char)65535: break; case 65535: break; } } }
class CK { void m(int x) { switch (x) { case (char)(1 + 96): break; case 97: break; } } }
class CL { void m(Integer x) { switch (x) { case 'a': break; case 97: break; default: break; } } }
class CM { void m(int x) { switch (x) { case -1: break; case (char)65535: break; } } }
class CN { void m(int x) { switch (x) { case 'a': break; case 98: break; } } }
class CO { void m(String x) { switch (x) { case "a": break; case "97": break; } } }
//- /java/lang/Short.java
package java.lang;
public final class Short {}
//- /java/lang/Byte.java
package java.lang;
public final class Byte {}
"#,
        );
        let duplicates: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            duplicates,
            ["97", "'a'", "97", "97", "97", "97", "97", "97", "(char)97", "65535", "97"],
            "{diags:?}"
        );
    }

    #[test]
    fn duplicate_default_labels_include_combined_null_default() {
        let diags = check(
            r#"
class CA { int f(Object x) { return switch(x) { case null, default -> 1; default -> 2; }; } }
class CB { int f(Object x) { return switch(x) { default -> 1; case null, default -> 2; }; } }
class CC { int f(Object x) { return switch(x) { case null, default -> 1; case null, default -> 2; }; } }
class CD { int f(Object x) { return switch(x) { case null -> 1; case null, default -> 2; }; } }
class CE { int f(Object x) { return switch(x) { case null, default -> 1; case null -> 2; }; } }
class CF { int f(Object x) { return switch(x) { case String s -> 1; case null, default -> 2; }; } }
class CG { int f(Object x) { return switch(x) { case null -> 1; default -> 2; }; } }
class CH { int f(Object x) { return switch(x) { default -> 1; default -> 2; }; } }
class CI { int f(Object x) { return switch(x) { case null, default -> 1; }; } }
class CJ { int f(Object x) { return switch(x) { case null, default -> 1; case String s -> 2; }; } }
"#,
        );
        let count = |code, text: &str| {
            diags
                .iter()
                .filter(|(actual, actual_text)| *actual == code && actual_text == text)
                .count()
        };
        assert_eq!(
            count(DiagnosticCode::DuplicateCaseLabel, "default"),
            4,
            "{diags:?}"
        );
        assert_eq!(
            count(DiagnosticCode::DuplicateCaseLabel, "null"),
            3,
            "{diags:?}"
        );
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::DominatedCase)
                .count(),
            2,
            "{diags:?}"
        );
    }

    /// issue #318：记录模式的规则（JLS 14.30.3）。嵌套模式的个数、组件的类型、
    /// 选择器的类型和显式类型实参都要对得上。
    #[test]
    fn record_patterns_are_checked() {
        let diags = check(
            r#"
class C {
    record Point(int x, int y) { }
    record Line(Point a, Point b) { }
    record Box<T>(T v) { }
    void f(Object o, Box<String> b) {
        if (o instanceof Point(int x)) { }
        if (o instanceof Point(String x, int y)) { }
        if (o instanceof Line(Point(int x, int x), Point p)) { }
        if ("x" instanceof Point(int x, int y)) { }
        if (b instanceof Box(Integer i)) { }
        if (b instanceof Box<Integer>(var v)) { }
    }
}
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidPattern
                        | DiagnosticCode::TypeMismatch
                        | DiagnosticCode::DuplicateVariable
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            relevant,
            [
                (DiagnosticCode::InvalidPattern, "Point"),
                (DiagnosticCode::TypeMismatch, "String"),
                (DiagnosticCode::DuplicateVariable, "x"),
                (DiagnosticCode::TypeMismatch, "Point"),
                (DiagnosticCode::TypeMismatch, "Integer"),
                (DiagnosticCode::TypeMismatch, "Box<Integer>"),
            ],
            "{diags:?}"
        );
    }

    /// issue #597：记录组件是 sealed 层次时，嵌套记录模式的并集也要算进 switch 的穷尽性；
    /// 单个组件的解构、多组件的叉积都算。`Circle` 只覆盖一部分时仍然要报。
    #[test]
    fn exhaustive_switch_through_nested_record_patterns() {
        let exhaustive = check(
            r#"
class C {
    sealed interface Shape permits Circle, Square { double area(); }
    record Circle(double r) implements Shape { public double area() { return r; } }
    record Square(double s) implements Shape { public double area() { return s; } }
    record Card(Shape shape) { }
    record Pair(Shape a, Shape b) { }
    double single(Card c) {
        return switch (c) {
            case Card(Circle r) -> r.area();
            case Card(Square s) -> s.area();
        };
    }
    double partialProduct(Pair p) {
        return switch (p) {
            case Pair(Circle r, var b) -> r.area();
            case Pair(Square s, var b) -> s.area();
        };
    }
    double product(Pair p) {
        return switch (p) {
            case Pair(Circle a, Circle b) -> a.area();
            case Pair(Circle a, Square b) -> b.area();
            case Pair(Square a, Circle b) -> a.area();
            case Pair(Square a, Square b) -> b.area();
        };
    }
    double total(Card c) {
        return switch (c) {
            case Card(var shape) -> shape.area();
        };
    }
}
"#,
        );
        assert!(
            !exhaustive
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch),
            "{exhaustive:?}"
        );

        let missing = check(
            r#"
class C {
    sealed interface Shape permits Circle, Square { double area(); }
    record Circle(double r) implements Shape { public double area() { return r; } }
    record Square(double s) implements Shape { public double area() { return s; } }
    record Card(Shape shape) { }
    double single(Card c) {
        return switch (c) {
            case Card(Circle r) -> r.area();
        };
    }
}
"#,
        );
        let found = missing
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch)
            .count();
        assert_eq!(found, 1, "{missing:?}");
    }

    /// 泛型 sealed 层次（GADT 写法）：子类型对父类型的参数化和选择器的类型实参对不上时，那个
    /// 子类型不用写（javac 接受）。下面这些照旧报：继承链上有原始类型或外层类实参，选择器的类型是
    /// 推断出来的，选择器是没有上界的类型变量或 `?`，去掉子类型之后仍然证明不了穷尽，或者 sealed
    /// 中间类型的子类型全都对不上（javac 仍要求覆盖它）。
    #[test]
    fn exhaustive_switch_over_generic_sealed_hierarchy() {
        let count = |text: &str| {
            check(text)
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch)
                .count()
        };
        for text in [
            // ints
            r#"
sealed interface Expr<T> permits Lit, Add, Eq, IntExpr {}
record Lit(int v) implements Expr<Integer> {}
record Add(Expr<Integer> l, Expr<Integer> r) implements Expr<Integer> {}
record Eq(int a) implements Expr<Boolean> {}
sealed interface IntExpr extends Expr<Integer> permits Neg {}
record Neg(int v) implements IntExpr {}
class C {
    int ints(Expr<Integer> e) {
        return switch (e) {
            case Lit l -> l.v();
            case Add a -> 0;
            case Neg n -> n.v();
        };
    }
    boolean bools(Expr<Boolean> e) {
        return switch (e) {
            case Eq q -> true;
        };
    }
    int local(Expr<Boolean> e) {
        Expr<Boolean> declared = e;
        return switch (declared) {
            case Eq q -> q.a();
        };
    }
}
"#,
            // generic
            r#"
import java.util.List;
sealed interface F<T> permits A, B, G, H {}
final class A implements F<String> {}
final class B<T> implements F<T> {}
final class G<X> implements F<List<String>> {}
final class H implements F<Number> {}
class C {
    int generic(F<Integer> f) {
        return switch (f) {
            case B<Integer> b -> 1;
        };
    }
}
"#,
            // levels
            r#"
sealed interface I<T> permits J {}
sealed interface J<U> extends I<U> permits K, L, M {}
final class K implements J<String> {}
final class L implements J<Integer> {}
sealed interface M extends J<Integer> permits N {}
final class N implements M {}
class C {
    int twoLevels(I<String> i) {
        return switch (i) {
            case K k -> 1;
        };
    }
}
"#,
            // constants
            r#"
sealed interface P<T> permits Q, Z {}
enum Q implements P<String> { U, V }
record Z() implements P<Integer> {}
class C {
    int constants(P<String> p) {
        return switch (p) {
            case Q.U -> 1;
            case Q.V -> 2;
        };
    }
}
"#,
            // recordComponent
            r#"
sealed interface Expr<T> permits Lit, Eq {}
record Lit(int v) implements Expr<Integer> {}
record Eq(int a) implements Expr<Boolean> {}
record Box(Expr<Boolean> e) {}
class C {
    int f(Box b) {
        return switch (b) {
            case Box(Eq q) -> q.a();
        };
    }
}
"#,
            // allImpossible: javac asks for one of the subtypes
            r#"
import java.util.List;
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B<X extends Number>(X x) implements F<X> {}
class C {
    int f(F<List<String>> s) {
        return switch (s) {
            case B<?> b -> 1;
        };
    }
}
"#,
            // componentPatternOutsideHierarchy
            r#"
sealed interface F<T> permits A, B {}
record A(E e) implements F<Integer> {}
record B() implements F<String> {}
interface Named {}
sealed interface E permits E1, E2 {}
record E1() implements E, Named {}
record E2() implements E {}
class C {
    int f(F<Integer> s) {
        return switch (s) {
            case A(Named n) -> 1;
            case A(E2 e) -> 2;
        };
    }
}
"#,
        ] {
            assert_eq!(count(text), 0, "{text}");
        }
        // javac 也报未穷尽
        for text in [
            // missingLeaf
            r#"
sealed interface Expr<T> permits Lit, Add, Eq {}
record Lit(int v) implements Expr<Integer> {}
record Add(int a) implements Expr<Integer> {}
record Eq(int a) implements Expr<Boolean> {}
class C {
    int f(Expr<Integer> e) {
        return switch (e) {
            case Lit l -> 1;
        };
    }
}
"#,
            // typeVariableLeaf
            r#"
sealed interface F<T> permits A, B {}
final class A implements F<String> {}
final class B<T> implements F<T> {}
class C {
    int f(F<String> f) {
        return switch (f) {
            case A a -> 1;
        };
    }
}
"#,
            // typeVariableSelector
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class C {
    <X> int f(F<X> e) {
        return switch (e) {
            case A a -> 1;
        };
    }
}
"#,
            // wildcardSelector
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class C {
    int f(F<?> e) {
        return switch (e) {
            case A a -> 1;
        };
    }
}
"#,
            // rawSupertype
            r#"
sealed interface I<T> permits J {}
sealed interface J<U> extends I<U> permits K, L {}
@SuppressWarnings("rawtypes") final class K implements J {}
final class L implements J<String> {}
class C {
    int f(I<String> i) {
        return switch (i) {
            case L l -> 1;
        };
    }
}
"#,
            // conditional
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class C {
    <T> int f(F<String> x, F<T> y) {
        return switch (x == null ? y : x) {
            case A a -> 1;
        };
    }
}
"#,
            // rawReceiver
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class H<T> { F<T> field; }
class S<X> extends H<X> {}
class C {
    @SuppressWarnings("rawtypes")
    int f(S x) {
        return switch (x.field) {
            case A a -> 1;
        };
    }
}
"#,
            // uncheckedCall
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class C {
    static F<String> pick(java.util.List<Integer> a) { return new A(); }
    @SuppressWarnings({"rawtypes", "unchecked"})
    int f(java.util.List x) {
        return switch (pick(x)) {
            case A a -> 1;
        };
    }
}
"#,
            // rawOuter
            r#"
sealed interface F<T> permits A, Outer.J {}
record A() implements F<String> {}
class Outer<T> { abstract sealed class J implements F<T> permits B {} }
@SuppressWarnings("rawtypes") class S extends Outer {}
final class B extends S.J { B(S o) { o.super(); } }
class C {
    int f(F<String> x) {
        return switch (x) {
            case A a -> 1;
        };
    }
}
"#,
            // arrayComponent
            r#"
sealed interface F<T> permits B, A {}
record A(Object[] xs) implements F<String> {}
record B() implements F<Integer> {}
class C {
    int f(F<String> x) {
        return switch (x) {
            case A(String[] s) -> 1;
        };
    }
}
"#,
            // rawRecord
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
record Box<T>(F<String> f) {}
class C {
    @SuppressWarnings("rawtypes")
    int f(Box x) {
        return switch (x) {
            case Box(A a) -> 1;
        };
    }
}
"#,
            // escapedVar
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B() implements F<Integer> {}
class C {
    <T> int f(F<String> e, F<T> other) {
        v\u0061r x = e == null ? other : e;
        return switch (x) {
            case A a -> 1;
        };
    }
}
"#,
            // sameNamedOuter
            r#"
package p;
class O<T> { class I {} }
class N { static class O<X> extends p.O<String> {} }
sealed interface F<T> permits A, B {}
record A<T>() implements F<T> {}
record B() implements F<N.O<Integer>.I> {}
class C {
    int f(F<O<String>.I> x) {
        return switch (x) {
            case A a -> 1;
        };
    }
}
"#,
            // intermediate
            r#"
sealed interface F<T> permits A, J {}
record A() implements F<String> {}
sealed interface J<U> extends F<U> permits B {}
record B() implements J<Integer> {}
class C {
    int f(F<String> x) {
        return switch (x) {
            case A a -> 1;
        };
    }
}
"#,
            // rawBoundedRecord
            r#"
sealed interface F<T> permits A, B {}
record A(int v) implements F<String> {}
record B(int v) implements F<Integer> {}
record Bounded<T extends Number>(F<T> f) {}
class C {
    int f(Bounded s) {
        return switch (s) {
            case Bounded(B b) -> 1;
        };
    }
}
"#,
            // wildcardBoundedRecord
            r#"
sealed interface F<T> permits A, B {}
record A(int v) implements F<String> {}
record B(int v) implements F<Integer> {}
record Bounded<T extends Number>(F<T> f) {}
class C {
    int f(Bounded<?> s) {
        return switch (s) {
            case Bounded<?>(B b) -> 1;
        };
    }
}
"#,
            // inferredBoundedRecord
            r#"
sealed interface F<T> permits A, B {}
record A(int v) implements F<String> {}
record B(int v) implements F<Integer> {}
record Bounded<T extends Number>(F<T> f) {}
class C {
    int f(Bounded<?> s) {
        return switch (s) {
            case Bounded(B b) -> 1;
        };
    }
}
"#,
            // writtenWildcard
            r#"
sealed interface F<T> permits A, B, P {}
record A(int v) implements F<String> {}
record B(int v) implements F<Integer> {}
record P<T>(T first, F<T> second) implements F<T> {}
class C {
    int f(F<Integer> s) {
        return switch (s) {
            case B b -> 1;
            case P<?>(var a, B b) -> 2;
            case P<?>(var a, P<?> b) -> 3;
        };
    }
}
"#,
            // wildcardAndParameterBounds
            r#"
sealed interface F<T> permits A, B {}
record A() implements F<String> {}
record B<X extends Number>(X x) implements F<X> {}
class C {
    int f(F<? extends String> s) {
        return switch (s) {
            case A a -> 1;
        };
    }
}
"#,
        ] {
            assert_eq!(count(text), 1, "{text}");
        }
        // 组件的 sealed 类型有很多子类型
        let names: Vec<String> = (0..300).map(|i| format!("E{i}")).collect();
        let records: String = names
            .iter()
            .map(|n| format!("record {n}() implements E {{}}\n"))
            .collect();
        let cases: String = names
            .iter()
            .map(|n| format!("            case A({n} e) -> 1;\n"))
            .collect();
        let many = format!(
            "sealed interface F<T> permits A, B {{}}
record A(E e) implements F<Integer> {{}}
record B() implements F<String> {{}}
sealed interface E permits {} {{}}
{records}class C {{
    int f(F<Integer> s) {{
        return switch (s) {{
{cases}        }};
    }}
}}
",
            names.join(", ")
        );
        assert_eq!(count(&many), 0);
        // javac 接受，这里保守地照旧报：实参里嵌着通配符
        let nested_wildcard = r#"
import java.util.List;
sealed interface W<T> permits WC, WD {}
final class WC implements W<List<String>> {}
final class WD implements W<List<?>> {}
class C {
    int f(W<List<?>> w) {
        return switch (w) {
            case WD d -> 1;
        };
    }
}
"#;
        assert_eq!(count(nested_wildcard), 1);
    }

    /// 选择器是 sealed 类型、子类型里有枚举时，限定名写出的枚举常量全列出也算覆盖了那个枚举
    /// （`case E.A`）；嵌套枚举、两个枚举、一个 case 写两个常量、和记录模式混用都算。
    /// 缺常量、只靠 guard 补上的仍然要报。
    #[test]
    fn exhaustive_switch_through_qualified_enum_constants() {
        let exhaustive = check(
            r#"
class C {
    sealed interface I permits E, R {}
    enum E implements I { X, Y }
    record R(int v) implements I {}
    sealed interface J permits F, G {}
    enum F implements J { X }
    enum G implements J { Y }
    sealed interface N { enum M implements N { A, B } }
    sealed interface P<T> permits Q {}
    enum Q implements P<String> { U, V }
    int mixed(I i) {
        return switch (i) {
            case E.X -> 1;
            case E.Y -> 2;
            case R r -> r.v();
        };
    }
    int twoEnums(J j) {
        return switch (j) {
            case F.X -> 1;
            case G.Y -> 2;
        };
    }
    int nested(N n) {
        return switch (n) {
            case N.M.A -> 1;
            case N.M.B -> 2;
        };
    }
    int oneCase(J j) {
        return switch (j) {
            case F.X, G.Y -> 1;
        };
    }
    int generic(P<String> p) {
        return switch (p) {
            case Q.U -> 1;
            case Q.V -> 2;
        };
    }
    int withNull(I i) {
        return switch (i) {
            case null -> 0;
            case E.X -> 1;
            case E.Y -> 2;
            case R r -> 3;
        };
    }
    void statement(I i) {
        switch (i) {
            case E.X -> {}
            case E.Y -> {}
            case R r -> {}
        }
    }
    int parenthesized(I i) {
        return switch (i) {
            case (E.X) -> 1;
            case E.Y -> 2;
            case R r -> 3;
        };
    }
}
"#,
        );
        assert!(
            !exhaustive
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch),
            "{exhaustive:?}"
        );

        let missing = check(
            r#"
class C {
    sealed interface I permits E, R {}
    enum E implements I { X, Y }
    record R(int v) implements I {}
    sealed interface J permits F, G {}
    enum F implements J { X }
    enum G implements J { Y }
    int missingConstant(I i) {
        return switch (i) {
            case E.X -> 1;
            case R r -> 2;
        };
    }
    int missingEnum(J j) {
        return switch (j) {
            case F.X -> 1;
        };
    }
    int guarded(I i) {
        return switch (i) {
            case E.X -> 1;
            case E e when e == E.Y -> 2;
            case R r -> 3;
        };
    }
    void statement(I i) {
        switch (i) {
            case E.X -> {}
            case R r -> {}
        }
    }
}
"#,
        );
        let found = missing
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch)
            .count();
        assert_eq!(found, 4, "{missing:?}");
    }

    /// 枚举常量的行不能盖掉已经确定的缺口：后面的叶子说不准（数组、泛型、深度上限）、
    /// 其余的行是记录解构或者层次外的类型（标记接口）时照旧报。permits 成环不能栈溢出，
    /// 重复的限定名常量要报重复。
    #[test]
    fn qualified_enum_constants_keep_known_gaps_reported() {
        let diags = check(
            r#"
class C {
    sealed interface I permits E, R, F {}
    enum E implements I { A }
    record R(Object[] x, Object y) implements I {}
    enum F implements I { B }
    int absentEnum(I i) {
        return switch (i) {
            case E.A -> 1;
            case R(Object[] x, Object y) -> 2;
        };
    }
    int partialArray(I i) {
        return switch (i) {
            case E.A -> 1;
            case F.B -> 2;
            case R(String[] s, Object y) -> 3;
        };
    }
    int laterComponent(I i) {
        return switch (i) {
            case E.A -> 1;
            case F.B -> 2;
            case R(_, String y) -> 3;
        };
    }
    sealed interface G<X> permits GE, GR {}
    enum GE implements G<Object> { A }
    record GR<X>(X x) implements G<X> {}
    int generic(G<Object> g) {
        return switch (g) {
            case GE.A -> 1;
            case GR(String s) -> 2;
        };
    }
    sealed interface D permits DE, DR {}
    enum DE implements D { A }
    record DR(int a, int b, int c, int d, int e, int f, int g, int h, Object x) implements D {}
    int deep(D d) {
        return switch (d) {
            case DE.A -> 1;
            case DR(_, _, _, _, _, _, _, _, String s) -> 2;
        };
    }
    int duplicate(I i) {
        return switch (i) {
            case E.A -> 1;
            case E.A -> 2;
            case F.B -> 3;
            case R r -> 4;
        };
    }
    sealed interface K permits KE, KJ {}
    enum KE implements K { A }
    sealed interface KJ extends K permits KS {}
    interface M {}
    final class KS implements KJ, M {}
    int marker(K k) {
        return switch (k) {
            case KE.A -> 1;
            case M m -> 2;
        };
    }
    // 菱形继承：K 在 J 底下，`M m` 也匹配它，但 javac 只按 permits 树算覆盖
    sealed interface Q permits QE, QJ, QM {}
    enum QE implements Q { A }
    sealed interface QJ extends Q permits QK {}
    non-sealed interface QM extends Q {}
    final class QK implements QJ, QM {}
    int diamond(Q q) {
        return switch (q) {
            case QE.A -> 1;
            case QM m -> 2;
        };
    }
    // 通配符和类型变量的选择器：javac 拒绝 `Q` 的常量（捕获后不相容）
    sealed interface V<T> permits VE, VW {}
    enum VE implements V<String> { U }
    static final class VW<T> implements V<T> {}
    int wildcard(V<?> v) {
        return switch (v) {
            case VE.U -> 1;
            case VW<?> w -> 2;
        };
    }
    <T> int typeVariable(V<T> v) {
        return switch (v) {
            case VE.U -> 1;
            case VW<T> w -> 2;
        };
    }
    int wrongArgument(V<String> v) {
        return switch (v) {
            case VE.U -> 1;
            case VW<Integer> w -> 2;
        };
    }
    sealed interface X<T> permits XE, XW {}
    enum XE implements X<String> { U }
    static final class XW<T> implements X<String> {}
    int unknownArgument(X<String> x) {
        return switch (x) {
            case XE.U -> 1;
            case XW<Integer> w -> 2;
        };
    }
    int localConstantGuard(I i) {
        final boolean t = true;
        return switch (i) {
            case E e when t -> 1;
            case E.A -> 2;
            case R r -> 3;
            case F.B -> 4;
        };
    }
    // 常量守卫之后的常量标签被支配：javac 报的是支配，不是穷尽
    int constantGuard(I i) {
        return switch (i) {
            case E e when true -> 1;
            case E.A -> 2;
            case R r -> 3;
            case F.B -> 4;
        };
    }
    int parenDuplicate(I i) {
        return switch (i) {
            case ((E.A)) -> 1;
            case E.A -> 2;
            default -> 3;
        };
    }
    // 局部的同名枚举遮蔽了 C.E：`E.A` 和 `e.A` 是两个不同的常量
    int shadowed(Object o, E e) {
        enum E { A }
        return switch (o) {
            case E.A -> 1;
            case e.A -> 2;
            default -> 3;
        };
    }
    sealed interface Z permits Z {}
    int cycle(Z z) {
        return switch (z) {
            case null -> 1;
        };
    }
}
"#,
        );
        let found = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NonExhaustiveSwitch)
            .count();
        // The constant-true guarded pattern covers E; javac reports the following E.A as dominated, not non-exhaustiveness.
        assert_eq!(found, 13, "{diags:?}");
        assert_eq!(
            diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::DominatedCase)
                .count(),
            1,
            "{diags:?}"
        );
        let duplicates = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateCaseLabel)
            .count();
        assert_eq!(duplicates, 2, "{diags:?}");
    }

    /// issue #318：合法的记录模式不报错：嵌套、泛型（含通配符）、`var` 组件、
    /// 匹配的类型实参、选择器的父类型，以及 switch 标签里的记录模式。
    #[test]
    fn legal_record_patterns_are_clean() {
        let diags = check(
            r#"
class C {
    record Point(int x, int y) { }
    record Line(Point a, Point b) { }
    record Box<T>(T v) { }
    void f(Object o, Box<String> b, Line line, Box<? extends Number> n) {
        if (o instanceof Point(int x, int y)) { }
        if (o instanceof Point(var x, var y)) { }
        if (line instanceof Line(Point(int x, int y), Point p)) { }
        if (line instanceof Line(Point(var x, int y), var p)) { }
        if (b instanceof Box(var v)) { }
        if (b instanceof Box<String>(String s)) { }
        if (b instanceof Box<? extends CharSequence>(CharSequence s)) { }
        if (n instanceof Box(Number x)) { }
        if (b instanceof Object) { }
    }
    void g(Object o) {
        switch (o) {
            case Point(int x, int y) -> { }
            case Box(String s) -> { }
            default -> { }
        }
    }
}
"#,
        );
        let relevant: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::InvalidPattern
                        | DiagnosticCode::TypeMismatch
                        | DiagnosticCode::DuplicateVariable
                )
            })
            .collect();
        assert!(relevant.is_empty(), "{diags:?}");
    }

    /// case 标签里的 `null`、`default`、守卫和模式从 Java 21 开始才有：之前的语言级别不按它们的规则报错。
    #[test]
    fn case_label_rules_need_java_21() {
        let source = r#"
class Main {
    void f(Integer i, Object o) {
        switch (i) {
            case 1, default -> {}
        }
        switch (o) {
            case String s when false -> {}
            default -> {}
        }
    }
}
"#;
        let label_codes = |codes: Vec<DiagnosticCode>| {
            codes
                .into_iter()
                .filter(|c| *c == DiagnosticCode::InvalidCaseLabel)
                .count()
        };
        let fx = test_fixture::fixture_with_level(source, 20);
        let file = fx.file().source;
        let old = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(label_codes(old.into_iter().map(|d| d.code).collect()), 0);
        let current = check(source);
        assert_eq!(
            label_codes(current.iter().map(|(c, _)| *c).collect()),
            2,
            "{current:?}"
        );
    }

    /// `when` 的守卫必须是 boolean（JLS 14.11.1，javac：incompatible types: X cannot be
    /// converted to boolean）：int、String 守卫报 type-mismatch；boolean 守卫、比较、
    /// 短路运算和 Boolean 包装类（自动拆箱）都不报。
    #[test]
    fn constant_true_switch_guards_cover_and_dominate() {
        let good = check(
            r#"
class C {
    static final boolean YES = 1 + 1 == 2;
    static final Boolean BOXED = true;
    C self() { return this; }
    static C make() { return new C(); }
    static final boolean FROM_CALL = make().YES;
    int a(Object x) { return switch (x) { case Object o when true -> 1; }; }
    int b(Object x) { return switch (x) { case Object o when !false -> 1; }; }
    int c(Object x) { return switch (x) { case Object o when YES -> 1; }; }
    int d(Object x, boolean flag) { return switch(x) { case String s when true || flag -> 1; case String s -> 2; default -> 3; }; }
    int e(Object x, C other) { return switch(x) { case String s when other.YES -> 1; case String s -> 2; default -> 3; }; }
    int f(Object x) { return switch(x) { case String s when self().YES -> 1; case String s -> 2; default -> 3; }; }
    int g(Object x) { return switch(x) { case String s when BOXED -> 1; case String s -> 2; default -> 3; }; }
    int h(Object x) { return switch(x) { case String s when FROM_CALL -> 1; case String s -> 2; default -> 3; }; }
    int i(Object x) { return switch(x) { case Object o when C.YES -> 1; }; }
}
"#,
        );
        assert!(
            !good.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::NonExhaustiveSwitch
                    | DiagnosticCode::DominatedCase
                    | DiagnosticCode::InvalidCaseLabel
            )),
            "{good:?}"
        );
        let bad = check(
            r#"
class C {
    static final boolean YES = 1 + 1 == 2;
    int a(Object x) { return switch (x) { case String s when true -> 1; case String s -> 2; default -> 3; }; }
    int b(Object x) { return switch (x) { case Object o when true -> 1; default -> 3; }; }
    int c(Object x) { return switch (x) { case String s when YES -> 1; case String s -> 2; default -> 3; }; }
    int d(Object x) { return switch (x) { case String s when 1 == 2 -> 1; default -> 2; }; }
}
"#,
        );
        assert_eq!(
            bad.iter()
                .filter(|(code, _)| *code == DiagnosticCode::DominatedCase)
                .count(),
            3,
            "{bad:?}"
        );
        assert_eq!(
            bad.iter()
                .filter(|(code, _)| *code == DiagnosticCode::InvalidCaseLabel)
                .count(),
            1,
            "{bad:?}"
        );
    }

    #[test]
    fn non_boolean_guard() {
        let diags = check(
            r#"
class G {
    int f(Object o, boolean b, boolean other, Boolean boxed, int n) {
        return switch (o) {
            case String s when s.length() -> 1;
            case String s when n -> 2;
            case String s when s -> 3;
            case String s when b -> 4;
            case String s when s.isEmpty() -> 5;
            case String s when s != null -> 6;
            case String s when b && other -> 7;
            case String s when boxed -> 8;
            case String s when (Boolean) b -> 9;
            default -> 0;
        };
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["s.length()", "n", "s"], "{diags:?}");
        assert_eq!(diags.len(), 3, "{diags:?}");
    }

    /// 初始化块里没有外层方法：javac 只报 `return outside method`，不再叠加跳出 switch 表达式。
    #[test]
    fn return_in_switch_expression_outside_method() {
        let diags = check(
            r#"
class R {
    static {
        int v = switch (1) {
            default -> { return; }
        };
    }
    int f(int i) {
        return switch (i) {
            default -> { return 1; }
        };
    }
}
"#,
        );
        let mut returns: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::MisplacedReturn | DiagnosticCode::MisplacedJump
                )
            })
            .map(|(code, text)| (code.as_str(), text.as_str()))
            .collect();
        returns.sort();
        assert_eq!(
            returns,
            [
                ("misplaced-jump", "return 1;"),
                ("misplaced-return", "return;")
            ],
            "{diags:?}"
        );
    }

    /// switch 表达式、箭头标签和 `yield` 从 Java 14 开始才有：之前的语言级别不按它们的规则报错。
    #[test]
    fn switch_rules_need_java_14() {
        let source = r#"
class Main {
    void yield(int i) {}
    void f(int i) {
        yield(1);
        switch (i) {
            case 0: break;
            case 1 -> System.out.println();
        }
    }
}
"#;
        let switch_codes = |codes: Vec<DiagnosticCode>| {
            codes
                .into_iter()
                .filter(|c| {
                    matches!(
                        c,
                        DiagnosticCode::MisplacedJump | DiagnosticCode::InvalidSwitch
                    )
                })
                .collect::<Vec<_>>()
        };
        let fx = test_fixture::fixture_with_level(source, 13);
        let file = fx.file().source;
        let old = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        assert_eq!(switch_codes(old.into_iter().map(|d| d.code).collect()), []);
        let current = check(source);
        assert_eq!(
            switch_codes(current.iter().map(|(c, _)| *c).collect()),
            [DiagnosticCode::MisplacedJump, DiagnosticCode::InvalidSwitch],
            "{current:?}"
        );
    }

    /// 由带通配符的实参推出的类型参数是捕获变量：返回值赋给上界、`? super T` 捕获出来的
    /// 类型实参放进 `? super T`，都合法。
    #[test]
    fn captured_type_arguments_are_assignable_to_their_bounds() {
        let diags = check(
            r#"
interface Ann { }
interface Box<T> { }
interface Pair<X, Y> { }
interface Coll<T, A> { Pair<A, T> acc(); }

class Main {
    static <A extends Ann> A get(Box<A> type) { return null; }
    static <T> T first(Box<T> box) { return null; }

    void f(Box<? extends Ann> t, Box<?> any) {
        Ann a = get(t);
        Object o = first(any);
    }

    <T, A> void g(Coll<? super T, A> c) {
        Pair<A, ? super T> p = c.acc();
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );
    }

    /// 表达式后面紧跟 `/*@名字*/` 时记录它的类型。
    fn marked_types(text: &str) -> FxHashMap<String, String> {
        let fx = fixture(text);
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        let source = file.text(&fx.db);
        let mut result = FxHashMap::default();
        for expr in root.descendants().filter_map(ast::Expr::cast) {
            let end = usize::from(expr.syntax().text_range().end());
            let Some(rest) = source[end..].strip_prefix("/*@") else {
                continue;
            };
            let Some(close) = rest.find("*/") else {
                continue;
            };
            let ty = sema
                .type_of_expr(file, &expr)
                .map(|ty| ty.display(&fx.db))
                .unwrap_or_else(|| "?".to_owned());
            result.insert(rest[..close].to_owned(), ty);
        }
        result
    }

    /// 每个实例创建表达式选中的构造器（所在类，下标）和表达式的类型。
    fn new_call_info(text: &str) -> Vec<(String, Option<u32>, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let sema = hir::Semantics::new(&fx.db);
        let root = base_db::parse(&fx.db, file).syntax_node();
        let mut result = Vec::new();
        for new in root.descendants().filter_map(ast::NewExpr::cast) {
            let Some(args) = new.arg_list() else {
                continue;
            };
            let Some(body) = sema.body_of(file, new.syntax()) else {
                continue;
            };
            let inference = sema.infer(body);
            let chosen = inference
                .call_info(args.syntax().text_range())
                .and_then(|info| info.chosen);
            let ty = inference
                .type_of(new.syntax().text_range())
                .map(|ty| ty.display(&fx.db))
                .unwrap_or_default();
            result.push((
                chosen.map_or_else(String::new, |m| m.class.binary_name(&fx.db).to_string()),
                chosen.map(|m| m.idx),
                ty,
            ));
        }
        result
    }

    /// #473：`Outer<String>.Inner` 的成员用外层类的类型实参代换，创建表达式的类型也带上它们。
    #[test]
    fn inner_class_of_generic_outer_substitutes_outer_args() {
        let text = r#"
class Main {
    void m() {
        OuterQ<String> o = new OuterQ<>();
        OuterQ<String>.Inner i = o.new Inner();
        String a = i.get()/*@get*/;
        String b = i.v/*@field*/;
        OuterQ<String>.Inner c = o.new Inner()/*@create*/;
        String d = new OuterQ<String>().new Inner().get()/*@chain*/;
        OuterQ<String>.Inner e = o.new Inner<>()/*@diamond*/;
    }
}

class OuterQ<T> {
    class Inner { T v; T get() { return null; } }
}
"#;
        let types = marked_types(text);
        assert_eq!(types["get"], "String");
        assert_eq!(types["field"], "String");
        assert_eq!(types["create"], "OuterQ<String>.Inner");
        assert_eq!(types["chain"], "String");
        assert_eq!(types["diamond"], "OuterQ<String>.Inner");
        let errors: Vec<_> = check(text)
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::UnresolvedField
                        | DiagnosticCode::UnresolvedMethod
                )
            })
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// #473：自己的类型实参在前、外层类的在后；继承来的成员也要代换。
    #[test]
    fn inner_class_args_mix_own_and_outer() {
        let text = r#"
class Main {
    void m() {
        OuterQ<String> o = new OuterQ<>();
        OuterQ<String>.Inner<Integer> i = o.new Inner<Integer>();
        String a = i.getT()/*@t*/;
        Integer b = i.getU()/*@u*/;
        OuterQ<String>.Child c = o.new Child();
        String d = c.inherited()/*@inherited*/;
        String e = c.inheritedField/*@inheritedField*/;
        OuterQ<String>.Inner<String> f = o.new Inner<>()/*@diamond*/;
    }
}

class Base<T> {
    T inherited() { return null; }
    T inheritedField;
}

class OuterQ<T> {
    class Inner<U> { T getT() { return null; } U getU() { return null; } }
    class Child extends Base<T> {}
}
"#;
        let types = marked_types(text);
        assert_eq!(types["t"], "String");
        assert_eq!(types["u"], "Integer");
        assert_eq!(types["inherited"], "String");
        assert_eq!(types["inheritedField"], "String");
        assert_eq!(types["diamond"], "OuterQ<String>.Inner<String>");
    }

    /// #473：构造器形参里的外层类型参数也要代换。
    #[test]
    fn inner_constructor_params_use_outer_args() {
        let text = r#"
class Main {
    void m(OuterQ<String> o) {
        new OuterQ<String>().new Inner("x");
        new OuterQ<String>().new Inner(1);
    }
}

class OuterQ<T> {
    class Inner { Inner(T t) {} }
}
"#;
        let diags = check(text);
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        // `new Inner("x")` 接受；`new Inner(1)` 的 `T` 是 `String`，不适用
        assert_eq!(mismatches, ["Inner"], "{diags:?}");
    }

    /// 文件里的 error 级诊断。
    fn error_diagnostics(text: &str) -> Vec<(DiagnosticCode, String)> {
        let fx = fixture(text);
        let file = fx.file().source;
        let source: &str = file.text(&fx.db);
        diagnostics(&fx.db, file, &DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| {
                let range = usize::from(d.range.start())..usize::from(d.range.end());
                (d.code, source[range].to_owned())
            })
            .collect()
    }

    /// #565：经由子类拿到的内部类，外层实参来自把使用处的类、限定符的类型或限定的类型
    /// 看成声明它的类（`Sub extends Base<String>` 里的 `Inner` 是 `Base<String>.Inner`）。
    #[test]
    fn inner_class_through_subclass_takes_outer_args_from_supertype() {
        let text = r#"
import java.util.List;

class Base<T> {
    class Inner {
        T get() { return null; }
    }
}
class Sub extends Base<String> {}
class Mid extends Sub {}
class GenSub<U> extends Base<List<U>> {}
class RawSub extends Base {}

class Use extends Mid {
    Inner field;
    void f(GenSub<Integer> g, RawSub r) {
        String a = new Inner().get()/*@implicit*/;
        String b = this.new Inner().get()/*@this*/;
        String c = new Sub().new Inner().get()/*@qualified*/;
        Inner i = null;
        String d = i.get()/*@simpleName*/;
        Sub.Inner j = null;
        String e = j.get()/*@qualifiedName*/;
        Base<String>.Inner k = null;
        String h = k.get()/*@explicit*/;
        String m = field.get()/*@field*/;
        Base<String>.Inner n = new Inner()/*@create*/;
        List<Integer> o = g.new Inner().get()/*@generic*/;
        GenSub<Integer>.Inner p = null;
        List<Integer> q = p.get()/*@genericName*/;
        Object s = r.new Inner().get()/*@raw*/;
        RawSub.Inner t = null;
        Object u = t.get()/*@rawName*/;
        Object w = new Sub() {
            String x = new Inner().get()/*@anonymous*/;
        };
    }
    class Deep {
        String v = new Inner().get()/*@nested*/;
    }
}

class GenUse<V> extends GenSub<V> {
    List<V> g = new Inner().get()/*@genericSite*/;
}
"#;
        let types = marked_types(text);
        for key in [
            "implicit",
            "this",
            "qualified",
            "simpleName",
            "qualifiedName",
            "explicit",
            "field",
            "anonymous",
            "nested",
        ] {
            assert_eq!(types[key], "String", "{key}");
        }
        assert_eq!(types["create"], "Base<String>.Inner");
        assert_eq!(types["generic"], "List<Integer>");
        assert_eq!(types["genericName"], "List<Integer>");
        assert_eq!(types["genericSite"], "List<V>");
        assert_eq!(types["raw"], "Object");
        assert_eq!(types["rawName"], "Object");
        let errors = error_diagnostics(text);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// #565：外层类自己里面写的 `Inner`（不带外层实参）和经由子类拿到的（带着）可以互相赋值，
    /// 放进泛型实参里也一样。
    #[test]
    fn inner_class_with_and_without_outer_args_are_compatible() {
        let text = r#"
import java.util.List;

class Base<T> {
    class Inner {}
    Inner make() { return null; }
    List<Inner> all() { return null; }
    void take(Inner i) {}
    void takeAll(List<Inner> l) {}
}
class Sub extends Base<String> {}

class Use extends Sub {
    void f() {
        Inner a = make();
        List<Inner> b = all();
        take(new Inner());
        takeAll(b);
        Base<String>.Inner c = new Sub().new Inner();
        take(c);
    }
}
"#;
        let errors = error_diagnostics(text);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// #581：继承来的泛型内部类用菱形创建时，外层的类型实参要按使用处的父类代换。
    #[test]
    fn inherited_inner_diamond_uses_enclosing_type_args() {
        let text = r#"
import java.util.List;

class Base<T> {
    class Inner<U> {
        Inner(U u) {}
        T get() { return null; }
        U own() { return null; }
    }
}
class Sub extends Base<String> {}
class Mid extends Sub {}
class GenSub<V> extends Base<List<V>> {}

class Use extends Mid {
    void f() {
        String a = new Inner<>(1).get()/*@diamond*/;
        Integer b = new Inner<>(1).own()/*@diamondOwn*/;
        String c = new Inner<Integer>(1).get()/*@explicitOwn*/;
        String d = this.new Inner<>(1).get()/*@this*/;
        String e = new Sub().new Inner<>(1).get()/*@qualified*/;
        String f = new Mid().new Inner<>(1).get()/*@deeper*/;
        List<Integer> g = new GenSub<Integer>().new Inner<>(1).get()/*@generic*/;
        String h = new Base<String>.Inner<>(1).get()/*@explicitOuter*/;
        String i = new Inner<>(1) {}.get()/*@anonymous*/;
        String j = new Sub.Inner<>(1).get()/*@subName*/;
        List<Integer> k = new GenSub<Integer>.Inner<>(1).get()/*@genericName*/;
        class Local {
            String l = new Inner<>(1).get()/*@local*/;
        }
    }
    class Deep {
        String m = new Inner<>(1).get()/*@nested*/;
    }
    Object anon = new Sub() {
        String n = new Inner<>(1).get()/*@anonSub*/;
    };
}

class GenUse<V> extends Base<V> {
    V v = new Inner<>(1).get()/*@typeVariable*/;
}
class InBase<T> {
    T t = new Inner<>(1).get()/*@inBase*/;
    class Inner<U> { Inner(U u) {} T get() { return null; } }
}
"#;
        let types = marked_types(text);
        for key in [
            "diamond",
            "explicitOwn",
            "this",
            "qualified",
            "deeper",
            "explicitOuter",
            "anonymous",
            "subName",
            "local",
            "nested",
            "anonSub",
        ] {
            assert_eq!(types[key], "String", "{key}: {types:?}");
        }
        assert_eq!(types["diamondOwn"], "Integer", "{types:?}");
        assert_eq!(types["generic"], "List<Integer>", "{types:?}");
        assert_eq!(types["genericName"], "List<Integer>", "{types:?}");
        assert_eq!(types["typeVariable"], "V", "{types:?}");
        assert_eq!(types["inBase"], "T", "{types:?}");
        assert!(
            error_diagnostics(text).is_empty(),
            "{:?}",
            error_diagnostics(text)
        );
    }

    /// #581：泛型外层类的实例方法返回的内部类要带上外层实参（`Outer<String>` 上 `make()`
    /// 是 `Outer<String>.Inner`），链式调用里的方法 / 字段才能把 `T` 代换成 `String`。
    #[test]
    fn method_returned_inner_class_uses_enclosing_type_args() {
        let text = r#"
class Outer<T> {
    private final T t;
    Outer(T t) { this.t = t; }
    class Inner {
        T field;
        T outer() { return t; }
    }
    Inner make() { return new Inner(); }
    Inner direct() { return null; }
}

class Main {
    void m() {
        Outer<String> o = new Outer<>("x");
        Outer<String>.Inner in = o.new Inner();
        String s = in.outer()/*@directCall*/;
        String s2 = o.make().outer()/*@chained*/;
        String s3 = o.direct().outer()/*@nullBody*/;
        String f = o.make().field/*@field*/;
        var v = o.make()/*@makeType*/;
    }
}
"#;
        let types = marked_types(text);
        assert_eq!(types["directCall"], "String", "{types:?}");
        assert_eq!(types["chained"], "String", "{types:?}");
        assert_eq!(types["nullBody"], "String", "{types:?}");
        assert_eq!(types["field"], "String", "{types:?}");
        assert_eq!(types["makeType"], "Outer<String>.Inner", "{types:?}");
        assert!(
            error_diagnostics(text).is_empty(),
            "{:?}",
            error_diagnostics(text)
        );
    }

    /// #581：同一个形状跨文件（别的源文件里的外层类）也要代换。
    #[test]
    fn method_returned_inner_class_uses_enclosing_type_args_across_files() {
        let text = r#"
//- /app/Main.java
package app;

import api.Outer;

class Main {
    void m() {
        Outer<String> o = new Outer<>("x");
        String s = o.make().outer()/*@chained*/;
    }
}
//- /api/Outer.java
package api;

public class Outer<T> {
    private final T t;
    public Outer(T t) { this.t = t; }
    public class Inner {
        public T outer() { return t; }
    }
    public Inner make() { return new Inner(); }
}
"#;
        let types = marked_types(text);
        assert_eq!(types["chained"], "String", "{types:?}");
        assert!(
            error_diagnostics(text).is_empty(),
            "{:?}",
            error_diagnostics(text)
        );
    }

    /// #581 审查：菱形匿名类的类体里 `this` 是推断出的父类型（`Generic<String>`），
    /// 继承来的内部类要用它的实参，不能退回声明里的 `Generic<V>`。
    #[test]
    fn inherited_inner_diamond_anonymous_body_keeps_inferred_args() {
        let text = r#"
class Base<T> {
    class Inner<U> {
        Inner(U u) {}
        T get() { return null; }
    }
}
class Generic<V> extends Base<V> {
    Generic(V v) {}
}
class Use {
    Object o = new Generic<>("x") {
        String s = new Inner<>(1).get()/*@diamondBody*/;
        String t = this.new Inner<>(1).get()/*@thisBody*/;
    };
}
"#;
        let types = marked_types(text);
        assert_eq!(types["diamondBody"], "String", "{types:?}");
        assert_eq!(types["thisBody"], "String", "{types:?}");
        assert!(
            error_diagnostics(text).is_empty(),
            "{:?}",
            error_diagnostics(text)
        );
    }

    /// #474：`new C<Explicit>(..)` 按实例化后的类的构造器决议，不认成类型实参的类。
    #[test]
    fn explicit_new_type_args_choose_the_constructor() {
        let calls = new_call_info(
            r#"
class Two<T> {
    <X> Two(X x) {}
    Two(String s) {}
}

class Main {
    void m() {
        Two<String> a = new Two<String>("a");
        Two<String> b = new Two<>("a");
    }
}
"#,
        );
        // 两个都是 `Two(String)`（下标 1），类型都是 `Two<String>`
        assert_eq!(calls.len(), 2, "{calls:?}");
        for (class, idx, ty) in &calls {
            assert_eq!(class, "Two");
            assert_eq!(*idx, Some(1));
            assert_eq!(ty, "Two<String>");
        }
    }

    /// #475：`? super X` 上的读是捕获变量（上界 Object、下界 X），不是通配符本身。
    #[test]
    fn lower_bounded_wildcard_reads_are_captures() {
        let text = r#"
import java.util.*;
import java.util.function.Supplier;

class Main {
    void m(
        List<? super Integer> sink,
        Iterator<? super Integer> it,
        Optional<? super Integer> opt,
        Supplier<? super Integer> sup,
        List<? extends Number> nums,
        List<List<? extends Number>> nested
    ) {
        Object a = sink.get(0)/*@sinkGet*/;
        Object b = it.next()/*@iterNext*/;
        Object c = opt.get()/*@optGet*/;
        Object d = sup.get()/*@supGet*/;
        Number e = nums.get(0)/*@extends*/;
        Number f = nested.get(0).get(0)/*@nested*/;
    }
}
"#;
        let types = marked_types(text);
        for marker in ["sinkGet", "iterNext", "optGet", "supGet"] {
            // 捕获变量按它的界显示：上界 Object、下界 Integer
            assert_eq!(types[marker], "? super Integer", "{marker}");
        }
        // 上界有界的通配符捕获后上界就是那个界，赋给它是安全的
        assert_eq!(types["extends"], "? extends Number");
        assert_eq!(types["nested"], "? extends Number");
    }

    /// #475：捕获变量能赋给 Object，不能赋给下界以外的具体类型。
    #[test]
    fn lower_bounded_wildcard_reads_check_the_capture() {
        let diags = check(
            r#"
import java.util.*;

class Main {
    static <T> void takeT(T t) {}
    void m(List<? super Integer> sink, List<? extends Integer> source) {
        Object a = sink.get(0);
        sink.add(1);
        sink.addAll(null);
        takeT(sink.get(0));
        Integer b = sink.get(0);
        Number c = sink.get(0);
        String d = sink.get(0);
        Integer e = source.get(0);
        System.out.println(a + "" + b + c + d + e);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["sink.get(0)", "sink.get(0)", "sink.get(0)"],
            "{diags:?}"
        );
    }

    /// 内层调用没有适用的候选（这里是因为 `of(t)` 推出的 `JList<TVar>` 没按形参调整）时，
    /// 选中的方法只是退路，它的结果类型不能拿来排除外层调用的候选。
    #[test]
    fn fallback_overload_results_do_not_reject_outer_candidates() {
        let diags = check(
            r#"
class Ty { }
class TVar extends Ty { void setUpper(Ty t) { } }
class JList<A> {
    static <A> JList<A> of(A x1) { return null; }
}

class Main {
    JList<Ty> subst(JList<Ty> ts, JList<Ty> from, JList<Ty> to) { return null; }
    Ty subst(Ty t, JList<Ty> from, JList<Ty> to) { return null; }

    void f(TVar t, Ty bound) {
        TVar tv = new TVar();
        tv.setUpper(subst(bound, JList.of(t), JList.of(tv)));
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::ArgumentMismatch),
            "{diags:?}"
        );
    }

    /// 实参本身是泛型调用时，它推出的绑定还能按目标类型调整：`collect(collector())` 的
    /// `Z` 可以定成目标要求的 `Tree`。
    #[test]
    fn bindings_from_generic_call_arguments_adapt_to_the_target() {
        let diags = check(
            r#"
interface Collector<T, A, R> { }
interface Stream<T> { <R, A> R collect(Collector<? super T, A, R> c); }
class Tree { }
class Decl extends Tree { }
class JList<E> {
    static <Z> Collector<Z, ?, JList<Z>> collector() { return null; }
}

class Main {
    JList<Tree> gen(Stream<Decl> decls) {
        return decls.collect(JList.collector());
    }
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );
    }
    /// #525：`Type::toString` 同时匹配静态 `toString(T)` 和实例 `toString()`，谁也不比谁更
    /// 具体时报歧义。只有一边适用时（静态方法的形参是包装类、实例的接收者正好是这个类、
    /// 绑定引用）保持安静。
    #[test]
    fn ambiguous_method_reference_between_static_and_instance() {
        let diags = check(
            r#"
import java.util.function.Function;
import java.util.function.Supplier;
class Boxed {
    static String toString(int x) { return ""; }
    public String toString() { return ""; }
}
class Ambiguous {
    static String toString(Ambiguous x) { return ""; }
    public String toString() { return ""; }
}
class Inherited {
    static String toString(Inherited x) { return ""; }
}
class Main {
    void m(Boxed b) {
        Function<Ambiguous, String> f = Ambiguous::toString;
        Function<Inherited, String> j = Inherited::toString;
        Function<Integer, String> g = Boxed::toString;
        Function<Boxed, String> h = Boxed::toString;
        Function<StringBuilder, String> k = StringBuilder::toString;
        Supplier<String> i = b::toString;
    }
}
"#,
        );
        let ambiguous: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::AmbiguousCall)
            .collect();
        assert_eq!(
            ambiguous,
            [
                (
                    DiagnosticCode::AmbiguousCall,
                    "Ambiguous::toString".to_owned()
                ),
                (
                    DiagnosticCode::AmbiguousCall,
                    "Inherited::toString".to_owned()
                ),
            ]
        );
    }

    /// #526：`super::gs` 是绑定查找，静态方法没有接收者；实例方法的 `super::g` 合法。
    #[test]
    fn static_method_in_bound_lookup_is_invalid() {
        let diags = check(
            r#"
class A { static void gs() { } void g() { } }
class B extends A {
    Runnable ok = super::g;
    Runnable r = super::gs;
}
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedMethod)
            .collect();
        assert_eq!(
            errors,
            [(DiagnosticCode::UnresolvedMethod, "super::gs".to_owned())]
        );
    }

    /// #502：通过类型变量的上界访问成员时形参仍是那个类型变量，具体类型（装箱后也不行）
    /// 不能传进去；同一个类型变量和上界里别的类的方法照常。
    #[test]
    fn bounded_type_variable_member_arguments() {
        let diags = without_unused(check(
            r#"
class C<T extends Comparable<T>> {
    void f(T t) {
        t.compareTo(1);
        t.compareTo(t);
    }
}
class D<T extends Number & Comparable<T>> {
    void g(T t) {
        t.compareTo(1);
        t.compareTo(t);
        int i = t.intValue();
    }
}
"#,
        ));
        assert_eq!(
            diags,
            [
                (DiagnosticCode::ArgumentMismatch, "compareTo".to_owned()),
                (DiagnosticCode::ArgumentMismatch, "compareTo".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// #503：抽象方法自己是泛型方法时 lambda 不能实现它（JLS 15.27.3），方法引用和构造器引用
    /// 可以（JLS 15.13.2）；匿名类实现、非泛型 SAM 的方法引用照常。
    #[test]
    fn generic_sam_is_not_functional() {
        let diags = without_unused(check(
            r#"
@FunctionalInterface
interface G { <T> void f(T t); }
interface Fn<T> { int apply(T t); }
class U {
    void a() {
        G lam = x -> { };
    }
    void b() {
        Fn<String> mref = String::valueOf;
    }
    void ok() {
        Fn<String> good = String::length;
        G anon = new G() { public <T> void f(T t) { } };
        G ref = U::any;
        Make make = Box::new;
    }
    static <T> void any(T t) { }
}
interface Make { <K> Box<K> make(); }
class Box<K> { }
"#,
        ));
        assert_eq!(
            diags,
            [
                (DiagnosticCode::TypeMismatch, "x -> { }".to_owned()),
                (DiagnosticCode::TypeMismatch, "String::valueOf".to_owned()),
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn qualified_super_constructor_receiver_compatibility() {
        let diags = without_unused(check(
            r#"
class Outer { class Inner { <T> Inner(T x) {} } static class Nested { <T> Nested(T x) {} } }
class Other {}
class Top { <T> Top(T x) {} }
class Derived extends Outer {}
class Bad1 extends Outer.Inner { Bad1(Other wrong) { wrong.super(1); } }
class Bad2 extends Outer.Inner { Bad2(Object obj) { obj.<Integer>super(1); } }
class Bad3 extends Top { Bad3(Outer topQualifier) { topQualifier.super(1); } }
class Bad4 extends Outer.Nested { Bad4(Outer staticQualifier) { staticQualifier.<Integer>super(1); } }
class Good1 extends Outer.Inner { Good1(Outer outer) { outer.super(1); } }
class Good2 extends Outer.Inner { Good2(Derived outer) { outer.<Integer>super(1); } }
class Good3 extends Outer.Inner { Good3(Outer[] arr) { arr[0].super(1); } }
class Good4 extends Outer.Inner { Good4(Object x) { ((Outer)x).super(1); } }
class G<T> { class Inner { <U> Inner(U u) {} } }
class Good5 extends G<String>.Inner { Good5(G<String> g) { g.<Integer>super(1); } }
class Good6 extends G.Inner { Good6(G g) { g.super(1); } }
class Bad5 extends G<String>.Inner { Bad5(G<Integer> wrongGeneric) { wrongGeneric.super(1); } }
class Bad6 extends Outer.Inner { Bad6(int n) { (n).super(1); } }
class Bad7 extends Outer.Inner { Bad7() { ((Object)null).super(1); } }
class Good7 extends Outer.Inner { Good7() { ((Outer)null).super(1); } }
class GDer extends G<String> {}
class OtherGDer extends G<Integer> {}
class Good8 extends G<String>.Inner { Good8(GDer g) { g.super(1); } }
class Bad8 extends G<String>.Inner { Bad8(OtherGDer wrongSubtype) { wrongSubtype.super(1); } }
class RawDer extends G {}
class RawQualifier extends G<String>.Inner { RawQualifier(RawDer raw) { raw.super(1); } }
class RawDirect extends G<String>.Inner { RawDirect(G raw) { raw.super(1); } }
class Generic<T> extends G<T>.Inner { Generic(G<T> g) { g.super(1); } }
class Unqualified extends Top { Unqualified() { <Integer>super(1); } }
class Box<A> { class Member<B> { Member(B b) {} } }
class BothGood extends Box<String>.Member<Integer> { BothGood(Box<String> outer) { outer.super(1); } }
class BothBad extends Box<String>.Member<Integer> { BothBad(Box<Integer> wrongBoth) { wrongBoth.super(1); } }
class BothRaw extends Box<String>.Member<Integer> { BothRaw(Box raw) { raw.super(1); } }
class BothGeneric<T> extends Box<T>.Member<Integer> { BothGeneric(Box<T> outer) { outer.super(1); } }
class ConcreteBox extends Box<String> {}
class BothGoodSub extends Box<String>.Member<Integer> { BothGoodSub(ConcreteBox outer) { outer.super(1); } }
class OtherBox extends Box<Integer> {}
class BothBadSub extends Box<String>.Member<Integer> { BothBadSub(OtherBox wrongBothSubtype) { wrongBothSubtype.super(1); } }
class Uncertain extends Outer.Inner { Uncertain(Missing missing) { missing.super(1); } }
class UnknownSuper extends Missing { UnknownSuper(Outer outer) { outer.super(1); } }
"#,
        ));
        let mismatches: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            mismatches,
            [
                "wrong",
                "obj",
                "topQualifier",
                "staticQualifier",
                "wrongGeneric",
                "(n)",
                "((Object)null)",
                "wrongSubtype",
                "wrongBoth",
                "wrongBothSubtype",
            ],
            "{mismatches:?}"
        );
    }

    /// #504：构造器的显式类型实参固定它自己的类型参数，实参按代换后的形参检查。
    #[test]
    fn explicit_constructor_type_witness() {
        let diags = without_unused(check(
            r#"
class C {
    <T> C(T t) { }
}
class Use {
    void f() {
        C good = new C("a");
        C good2 = new <String>C("a");
        C bad = new <String>C(1);
    }
}
"#,
        ));
        assert_eq!(
            diags,
            [(DiagnosticCode::ArgumentMismatch, "C".to_owned())],
            "{diags:?}"
        );
    }

    #[test]
    fn explicit_call_type_arguments_validate_bounds_and_arity() {
        let diags = without_unused(check(
            r#"
class B { <T extends Number> B(T x) {} }
class Zero { <T extends Number> Zero() {} }
class C<T> { <U extends T> C(U x) {} }
class Raw<T> {
    <U extends Number> Raw(U x) {}
    <U extends Number> void m(U x) {}
    static <U extends Number> void s() {}
}
class Use {
    static <T extends Number> void zero() {}
    static <T> void one(T x) {}
    static <T extends Number> void many(T... xs) {}
    static void plain() {}
    void f(Raw raw) {
        new <String>B(1);
        new <Integer, Long>B(1);
        new <String>Zero();
        new <String>C<Number>(null);
        Use.<String>zero();
        Use.<Integer, Long>one(1);
        Use.<String>many();
        Raw.<String>s();
        new <Integer>B(1);
        new <Number>Zero();
        new <String>Raw(1);
        new <Integer, Long>Raw(1);
        raw.<String>m(1);
        raw.<Integer, Long>m(1);
        Raw.<Integer>s();
        Use.<String>plain();
    }
}
"#,
        ));
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(errors, ["B", "B", "Zero", "C", "zero", "one", "many", "s"]);
    }

    /// #505 / #506：交叉类型的界必须两两不同；转换时每个界都必须有可能。
    #[test]
    fn intersection_cast_rules() {
        let diags = without_unused(check(
            r#"
interface Cl {}
interface Ser {}
class Use {
    void repeated() {
        Object s = (Runnable & Runnable) () -> { };
    }
    void distinct() {
        Object p = (Runnable & Ser & Cl) () -> { };
    }
    void badBound() {
        Object u = (Cl & Ser & Comparable<String>) "x";
    }
    void okBound() {
        Object p = (Comparable<String> & CharSequence) "x";
    }
}
"#,
        ));
        assert_eq!(
            diags,
            [
                (DiagnosticCode::TypeMismatch, "() -> { }".to_owned()),
                (DiagnosticCode::TypeMismatch, "\"x\"".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// #507：子类方法对父类型代入后的方法只是更宽的重载时，按声明处的擦除比较仍是
    /// name clash（`A<T>.f(T)` 和 `f(Object)` 擦除后相同）。@Override 不影响这条规则；
    /// 代入后是真正的覆写、或者擦除后不同的重载都照常。
    #[test]
    fn substituted_erasure_name_clash() {
        let diags = check(
            r#"
class A<T> { void f(T t) { } }
class B extends A<String> { @Override void f(Object o) { } }
class C extends A<String> { void f(Object o) { } }
class D extends A<String> { void f(Integer i) { } }
class E<T extends Number> { void f(T t) { } }
class F extends E<Integer> { @Override void f(Integer i) { } }
class G extends A<String> { @Override void f(String s) { } }
"#,
        );
        let clashes: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NameClash)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(clashes, ["f", "f"], "{diags:?}");
    }

    /// name clash 比较声明处的擦除：`Base<T>.put(T)` 擦除成 `put(Object)`，和子类的
    /// `put(List<Integer>)` 不冲突，哪怕代换后是 `put(List<String>)`；`T` 有 `List` 上界时
    /// 才冲突。没有覆写的抽象方法照样要报缺少实现。
    #[test]
    fn name_clash_compares_declared_erasures() {
        let diags = check(
            r#"
import java.util.List;

class Base<T> { void put(T t) { } void all(T[] t) { } }
class Overloads extends Base<List<String>> {
    void put(List<Integer> l) { }
    void all(List<Integer>[] l) { }
}
class Middle<U> extends Base<List<U>> { }
class Indirect extends Middle<String> { void put(List<Integer> l) { } }

class Bounded<T extends List<?>> { void put(T t) { } }
class Clash extends Bounded<List<String>> { void put(List<Integer> l) { } }
class Overrider extends Base<List<String>> { @Override void put(List<String> l) { } }
class Below extends Overrider { void put(List<Integer> l) { } }

interface Sink<T> { void put(T t); }
abstract class Partial implements Sink<List<String>> { public void put(List<Integer> l) { } }
class Missing implements Sink<List<String>> { public void put(List<Integer> l) { } }
class Both implements Sink<List<String>> {
    public void put(List<Integer> l) { }
    public void put(List<String> l) { }
}
class Raw implements Sink<List<String>> { public void put(List l) { } }
"#,
        );
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code != DiagnosticCode::RawType)
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                (DiagnosticCode::NameClash, "put"),
                (DiagnosticCode::NameClash, "put"),
                (DiagnosticCode::MissingImplementation, "Missing"),
                (DiagnosticCode::NameClash, "put"),
            ],
            "{diags:?}"
        );
    }

    /// 体里的匿名类在体自己的语法树上检查：name clash 报在方法名上，不随体的位置错开。
    #[test]
    fn name_clash_in_a_body_is_reported_at_the_method() {
        let diags = check(
            r#"
interface Order<T> { int compare(T a, T b); }

class A {
    Order<String> order() {
        return new Order<String>() {
            public int compare(Object a, Object b) {
                int first = a == null ? 0 : 1;
                int second = b == null ? 0 : 1;
                return first - second;
            }
        };
    }
}
"#,
        );
        assert!(
            diags.contains(&(DiagnosticCode::NameClash, "compare".to_string())),
            "{diags:?}"
        );
    }

    /// 类型实参写到一半的方法（`Class<>`、`Map<String>`）覆写了什么说不准：不报没有实现、没有覆写，
    /// 也不报 name clash，和 javac 一样只报类型实参。别的方法照常检查。
    #[test]
    fn half_written_type_arguments_do_not_decide_overriding() {
        for (declared, written) in [
            ("Class<T> type", "Class<> type"),
            ("Class<T> type", "Class<T, T> type"),
            ("Map<T, T> type", "Map<T> type"),
            ("Map<T, Class<T>> type", "Map<T, Class<>> type"),
            ("Class<> type", "Class<T> type"),
        ] {
            let diags = check(&format!(
                "import java.util.Map;
interface I {{ <T> T read({declared}); }}
class C implements I {{
    @Override public <T> T read({written}) {{ return null; }}
}}
interface J {{ void other(); }}
class D implements I, J {{
    public <T> T read({written}) {{ return null; }}
}}
enum E implements I {{
    ONE {{ }}, TWO;
    public <T> T read({written}) {{ return null; }}
}}"
            ));
            let override_errors: Vec<_> = diags
                .iter()
                .filter(|(code, _)| {
                    matches!(
                        code,
                        DiagnosticCode::NameClash
                            | DiagnosticCode::InvalidOverride
                            | DiagnosticCode::MissingImplementation
                    )
                })
                .collect();
            assert_eq!(
                override_errors,
                [&(DiagnosticCode::MissingImplementation, "D".to_string())],
                "{declared} / {written}: {diags:?}"
            );
        }
    }

    /// 签名比不出相同、又说不准是不是不同时不报：和 javac 一样，这些程序要么没有错误，要么只报还没
    /// 写完的那一处。
    #[test]
    fn undecided_overrides_are_not_reported() {
        let sources = [
            // 外层类和子类同名，外层类的类型实参对应错了
            "abstract class Lib { static abstract class O<A> { class N { } abstract void f(Box<N> x); } }
class Box<T> { }
class O<T> extends Lib.O<String> { @Override void f(Box<O<T>.N> x) { } }",
            // 外层类的 `?` 隐含的上界
            "class O<A, B extends A> { class N { } }
interface I { <T extends Number> void f(O<? extends T, ?>.N x); }
class C implements I { @Override public <T extends Number> void f(O<? extends T, ? extends Number>.N x) { } }",
            // 上界里面的 `?` 又有隐含的上界
            "class N<E extends Number> { }
class B<X extends N<?>> { }
interface I { <T> void f(B<?> x, T t); }
class C implements I { @Override public <T> void f(B<? extends N<? extends Number>> x, T t) { } }",
            // 父类型的类型实参没写完，或者写成了通配符
            "interface I<T> { void f(T x); }
class C<T> implements I<> { @Override public void f(T x) { } }",
            "interface I<T> { void f(T x); }
interface J extends I<Class<>> { }
class C<T> implements J { @Override public void f(Class<T> x) { } }",
            "interface I<T> { void f(Class<T> x); }
class C<T> implements I<? extends T> { @Override public void f(Class<T> x) { } }",
            // 外层类写了类型实参，里面的没写完
            "class O<T> { class N<X> { } }
interface I<T> { void f(O<T>.N<T> x); }
class C<T> implements I<T> { @Override public void f(O<T>.N<> x) { } }",
            // 上界循环，或者不合法
            "interface I { <T extends T> void f(Class<T> x); }
class C implements I { @Override public <T extends Number> void f(Class<T> x) { } }",
            "interface I { <T extends Number & Integer> void f(Class<T> x); }
class C implements I { @Override public <T extends Number> void f(Class<T> x) { } }",
            // `int` 后面还没写 `[]`
            "interface I<T> { void f(Class<? extends T> x); }
class C<T> implements I<T> { @Override public void f(Class<? extends int> x) { } }",
        ];
        for source in sources {
            let diags = check(source);
            assert!(
                !diags.iter().any(|(code, _)| matches!(
                    code,
                    DiagnosticCode::NameClash
                        | DiagnosticCode::InvalidOverride
                        | DiagnosticCode::MissingImplementation
                )),
                "{source}: {diags:?}"
            );
        }
    }

    /// 菱形匿名类覆写了什么，看推断出来的父类型实参。
    #[test]
    fn a_wrong_override_in_a_diamond_anonymous_class_is_reported() {
        let codes = |source: &str| {
            let diags = check(source);
            [
                DiagnosticCode::InvalidOverride,
                DiagnosticCode::MissingImplementation,
                DiagnosticCode::NameClash,
            ]
            .map(|code| diags.iter().filter(|(c, _)| *c == code).count())
        };
        let types = "class Box<T> { }
interface I<T> { void f(Box<T> x); }
";
        let wrong = format!(
            "{types}class C {{ I<String> v = new I<>() {{ @Override public void f(Box<Integer> x) {{ }} }}; }}"
        );
        assert_eq!(codes(&wrong), [1, 1, 1]);
        let unimplemented =
            format!("{types}class C {{ I<String> v = new I<>() {{ public void g() {{ }} }}; }}");
        assert_eq!(codes(&unimplemented)[1], 1);
        let right = format!(
            "{types}class C {{ I<String> v = new I<>() {{ @Override public void f(Box<String> x) {{ }} }}; }}"
        );
        assert_eq!(codes(&right), [0, 0, 0]);
    }

    /// 同名的重载多了以后，比较覆写关系的时间不能比重载不同名时多出好几十倍。
    #[test]
    fn many_overloads_are_compared_quickly() {
        let time = |same_name: bool| {
            let n = 72;
            let name = |i: usize| {
                if same_name {
                    String::new()
                } else {
                    i.to_string()
                }
            };
            let declarations: String = (0..n)
                .map(|i| {
                    format!(
                        "class N{i} {{ }}
"
                    )
                })
                .collect();
            let inherited: String = (0..n)
                .map(|i| {
                    format!(
                        "void visit{}(N{i} node, Map rest);
",
                        name(i)
                    )
                })
                .collect();
            let own: String = (0..n)
                .map(|i| {
                    format!(
                        "public void visit{}(N{i} node, Map rest) {{ }}
",
                        name(i)
                    )
                })
                .collect();
            let source = format!(
                "class Map<K, V> {{ }}
{declarations}interface I<K> {{
{inherited}}}
class C<K> implements I<K> {{
{own}}}"
            );
            (0..3)
                .map(|_| {
                    let start = std::time::Instant::now();
                    check(&source);
                    start.elapsed()
                })
                .min()
                .unwrap()
        };
        let (same, distinct) = (time(true), time(false));
        assert!(same < distinct * 12, "{same:?} {distinct:?}");
    }

    /// 匿名类的方法体里写了 `<>`，不影响它的方法覆写了什么。
    #[test]
    fn a_diamond_in_an_anonymous_class_does_not_hide_a_wrong_override() {
        let diags = check(
            "class Box<T> { }
interface I { void f(Box x); }
class C {
    I v = new I() { @Override public void f(Box<String> x) { Box<String> y = new Box<>(); } };
}",
        );
        for code in [
            DiagnosticCode::NameClash,
            DiagnosticCode::InvalidOverride,
            DiagnosticCode::MissingImplementation,
        ] {
            assert!(diags.iter().any(|(c, _)| *c == code), "{code:?}: {diags:?}");
        }
    }

    /// 声明的方法覆写的方法也参与 name clash：`put(List<String>)` 覆写 `First<T>.put(T)`，
    /// `Second<U>.put(U)` 同样擦除成 `put(Object)`。两个都覆写了就不冲突。
    #[test]
    fn overridden_method_clashes_with_another_supertype() {
        let diags = check(
            r#"
import java.util.List;

interface First<T> { void put(T t); }
interface Second<U> { void put(U u); }
abstract class Different implements First<List<String>>, Second<List<Integer>> { public void put(List<String> l) { } }
class Same implements First<String>, Second<String> { public void put(String s) { } }
class Erased implements First<List<String>>, Second<List<Integer>> { public void put(List l) { } }
"#,
        );
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code != DiagnosticCode::RawType)
            .collect();
        assert_eq!(
            errors,
            [&(DiagnosticCode::NameClash, "put".to_string())],
            "{diags:?}"
        );
    }

    /// 哪些父类型的方法参与冲突检查（和 javac 一致）：接口的私有方法、父类的私有方法不被继承；静态方法
    /// 不和接口的方法比较；代换之后签名相同时，子接口的声明压过父接口的。
    #[test]
    fn only_inherited_methods_clash() {
        let errors = |src: &str| -> Vec<(DiagnosticCode, String)> {
            check(src)
                .into_iter()
                .filter(|(code, _)| {
                    matches!(
                        code,
                        DiagnosticCode::NameClash
                            | DiagnosticCode::IncompatibleDefaults
                            | DiagnosticCode::InvalidOverride
                            | DiagnosticCode::MissingImplementation
                    )
                })
                .collect()
        };
        let valid = errors(
            r#"
import java.util.List;

interface Private { private void f(String t) { } private void g(List<String> t) { } }
class Sub implements Private { public int f(String o) { return 1; } void g(List<Integer> o) { } }
interface SubPrivate extends Private { default int f(String o) { return 1; } }
record Rec(int i) implements Private { public int f(String o) { return 1; } }
class Anon { Object o = new Private() { public int f(String o) { return 1; } }; }

interface Default { default void f(List<String> t) { } }
class Static implements Default { static void f(List<Integer> o) { } }
enum Constants { A; static int compareTo(Object o) { return 0; } }

interface Text { default void f(String t) { } }
interface Generic<T> extends Text { default void f(T t) { } }
interface Abstract { void f(String t); }
class Same implements Generic<String> { }
interface SameInterface extends Text, Generic<String> { }
abstract class SameAbstract implements Generic<String> { }

class Hidden { private void f(String t) { } }
abstract class NotImplemented extends Hidden implements Abstract { }
"#,
        );
        assert_eq!(valid, []);

        let invalid = errors(
            r#"
import java.util.List;

interface Default { default void f(List<String> t) { } }
class Instance implements Default { public void f(List<Integer> o) { } }
class Parent { void s(List<String> t) { } }
class Static extends Parent { static void s(List<Integer> o) { } }
interface Private { private void p(List<String> t) { } private void p(List<Integer> t) { } }
interface Named { default void n(String t) { } }

interface Text { default void f(String t) { } }
interface Generic<T> extends Text { default void f(T t) { } }
interface Other { default void f(String t) { } }
interface Overloaded<T> { default void f(T t) { } default void f(String t) { } }
class Unrelated implements Generic<String>, Other { }
class Twice implements Overloaded<String> { }

interface Abstract { void f(String t); }
interface GenericAbstract<T> extends Abstract { default void f(T t) { } }
class Substituted implements GenericAbstract<String> { }
class Hidden { private void f(String t) { } }
class Missing extends Hidden implements Abstract { }
class Package { void f(String t) { } }
abstract class Weaker extends Package implements Abstract { }
interface Bounded<T> { <X extends T> void b(X t); }
abstract class Private2 implements Bounded<String> { private void b(String t) { } }
abstract class Inherits extends Private2 { }
interface GenericMethod<T> extends Text { <X> void f(T t); }
interface Conflict extends Text, Abstract, GenericMethod<String> { }
interface GenericAbstractMethod { <X> void f(String t); }
interface GenericClash extends Text, Generic<String>, GenericAbstractMethod { }
interface Number1 { default Integer r(String t) { return 0; } }
interface Number2<T> extends Number1 { default Double r(T t) { return 0.0; } }
interface Returns extends Number2<String> { }
interface RawBase<T> extends Generic<String> { }
interface RawConflict extends Text, Abstract, RawBase { }
"#,
        );
        let expected = [
            (DiagnosticCode::NameClash, "f"),
            (DiagnosticCode::NameClash, "s"),
            (DiagnosticCode::NameClash, "p"),
            (DiagnosticCode::IncompatibleDefaults, "Unrelated"),
            (DiagnosticCode::IncompatibleDefaults, "Twice"),
            (DiagnosticCode::MissingImplementation, "Substituted"),
            (DiagnosticCode::MissingImplementation, "Missing"),
            (DiagnosticCode::InvalidOverride, "Weaker"),
            // javac 在 Private2 里也报，这里还没有报
            (DiagnosticCode::InvalidOverride, "Inherits"),
            (DiagnosticCode::IncompatibleDefaults, "Conflict"),
            (DiagnosticCode::IncompatibleDefaults, "GenericClash"),
            (DiagnosticCode::IncompatibleDefaults, "Returns"),
            (DiagnosticCode::IncompatibleDefaults, "RawConflict"),
        ];
        assert_eq!(
            invalid,
            expected.map(|(code, text)| (code, text.to_owned()))
        );
    }

    /// 父类里只是擦除后相同的重载不算实现，真正的实现访问级别更窄时照常报在类上；没有继承到的
    /// 私有方法、重新声明成抽象的方法不算。
    #[test]
    fn inherited_overload_is_not_an_implementation() {
        let diags = check(
            r#"
import java.util.List;

interface Sink<T> { void put(T t); }
abstract class Partial implements Sink<List<String>> { public void put(List<Integer> l) { } }
class Missing extends Partial { }

abstract class Generic<U> implements Sink<U> { public void put(List<String> l) { } }
class Implemented extends Generic<List<String>> { }

class Narrow<T> { void put(T t) { } }
class Weaker extends Narrow<List<String>> implements Sink<List<String>> {
    public void put(List<Integer> l) { }
}
class Hidden<T> { private void put(T t) { } }
abstract class NotInherited extends Hidden<List<String>> implements Sink<List<String>> {
    public void put(List<Integer> l) { }
}
class Unrelated { void put(List<Integer> l) { } }
abstract class Widened extends Unrelated implements Sink<List<String>> {
    @Override public void put(List<Integer> l) { }
}

class Values { List<String> values() { return null; } }
abstract class Redeclared extends Values { @Override abstract java.util.ArrayList<String> values(); }
"#,
        );
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                !matches!(
                    code,
                    DiagnosticCode::UnusedPrivateMember | DiagnosticCode::UnusedParameter
                )
            })
            .cloned()
            .collect();
        assert_eq!(
            errors,
            [
                (DiagnosticCode::MissingImplementation, "Missing".to_string()),
                (DiagnosticCode::InvalidOverride, "Weaker".to_string()),
            ],
        );
    }

    /// #527：类型参数只能由 lambda / 方法引用的形参类型推断、又没有函数式接口上界时，
    /// javac 推断失败；有目标类型或显式类型实参时是合法的，lambda 的类型也不能是 `?`。
    #[test]
    fn cannot_infer_type_variable_from_lambda_argument() {
        let diags = check(
            r#"
interface IntSupplier { int getAsInt(); }
class Main {
    static <T> T id(T t) { return t; }
    static <T extends Runnable> T run(T t) { return t; }
    static <T extends Number> T num(T t) { return t; }
    void m() {
        var a = id(() -> {});
        var b = java.util.List.of(() -> {});
        var c = java.util.Optional.of(() -> {});
        var d = num(() -> {});
        var e = run(() -> {});
        java.util.List<Runnable> ok = java.util.List.of(() -> {});
        java.util.Optional<Runnable> ok2 = java.util.Optional.of(() -> {});
        java.util.List<Runnable> ok3 = java.util.List.<Runnable>of(() -> {});
        java.util.List<IntSupplier> ok4 = java.util.List.of(() -> 1);
        java.util.List<? extends Runnable> ok5 = java.util.List.of(() -> {});
        java.util.Optional<? extends Runnable> ok6 = java.util.Optional.of(() -> {});
        java.util.List<? super Runnable> ok7 = java.util.List.of(() -> {});
        Runnable ok8 = id(() -> {});
        java.util.List<?> bad1 = java.util.List.of(() -> {});
        java.util.List<? extends Number> bad2 = java.util.List.of(() -> {});
        Object bad3 = id(() -> {});
        java.io.Serializable ok9 = orElse(Main::task, x -> {});
        Object ok10 = orElse(() -> task(), x -> {});
        java.util.function.Consumer<String> ok11 = switch (bad3.hashCode()) {
            case 1 -> id(x -> x.length());
            default -> { yield id(x -> x.isEmpty()); }
        };
        set(ok11 == null ? java.util.Optional.of(() -> "x") : java.util.Optional.empty());
        Nested ok12 = orElse(() -> nested(), () -> id(() -> "x"));
        Nested ok13 = orElse(() -> nested(), () -> { return id(() -> "x"); });
        var bad4 = java.util.List.of(() -> {}, () -> {});
        switch (bad3.hashCode()) {
            case 1 -> id(() -> {});
            default -> { }
        }
    }
    interface Task extends java.io.Serializable { void run(String s); }
    static Task task() { return null; }
    interface Nested { Object get(); }
    interface SubNested extends Nested { java.util.function.Supplier<String> get(); }
    static SubNested nested() { return null; }
    static <T> T orElse(java.util.function.Supplier<T> fallback, T value) { return value; }
    void set(java.util.Optional<java.util.function.Supplier<String>> o) { }
}
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert_eq!(errors.len(), 9, "{errors:?}");
        assert!(
            errors.iter().all(|(_, text)| text == "() -> {}"),
            "{errors:?}"
        );
    }

    /// #528：强制转换也是 lambda 的目标类型：`(Runnable) () -> 1` 的体是值，和 void 的
    /// `run()` 不兼容；`(Runnable) () -> {}` 和 `(IntSupplier) () -> 1` 合法。
    #[test]
    fn value_lambda_body_under_void_cast() {
        let diags = check(
            r#"
interface IntSupplier { int getAsInt(); }
class Main {
    void m() {
        Runnable ok = (Runnable) () -> {};
        IntSupplier ok2 = (IntSupplier) () -> 1;
        var q = (Runnable) () -> 1;
    }
}
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert_eq!(errors, [(DiagnosticCode::TypeMismatch, "1".to_owned())]);
    }

    #[test]
    fn generic_method_reference_receiver_uses_fixed_input() {
        let diags = check(
            r#"
import java.util.Optional;
import java.util.stream.Stream;
import java.util.function.Function;
class Mixed {
    int value() { return 1; }
    static int value(Integer x) { return 2; }
    int bound(String x) { return 3; }
}
interface IntString { int apply(String x); }
class Input<T> {
    <R> R use(Function<? super T, ? extends R> f) { return null; }
    <R> R exact(Function<T, R> f) { return null; }
    <R> R upper(Function<? extends T, R> f) { return null; }
    <R> R overloaded(Function<T, R> f) { return null; }
    <R> R overloaded(IntString f) { return null; }
}
class Main {
    int bad1(Optional<Integer> x) { return x.map(String::length).orElse(0); }
    Stream<Integer> bad2(Stream<Integer> x) { return x.map(String::length); }
    Integer bad3(Input<Integer> x) { return x.use(CharSequence::length); }
    Integer bad4(Input<Integer> x) { return x.exact(String::length); }
    int good1(Optional<String> x) { return x.map(String::length).orElse(0); }
    Stream<Integer> good2(Stream<String> x) { return x.map(CharSequence::length); }
    int good3(Optional<Integer> x) { return x.map(Mixed::value).orElse(0); }
    int good4(Input<String> x) { return x.upper(String::length); }
    int good5(Input<Integer> x) { return x.overloaded(String::length); }
    int good6(Input<Integer> x) { return x.use(Object::hashCode); }
    int good7(Optional<String> x, Mixed m) { return x.map(m::bound).orElse(0); }
    static <T,R> R generic(Function<T,R> f) { return null; }
    int good8() { return generic(String::length); }
}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::TypeMismatch, "String::length".to_owned()),
                (DiagnosticCode::TypeMismatch, "String::length".to_owned()),
                (
                    DiagnosticCode::TypeMismatch,
                    "CharSequence::length".to_owned()
                ),
                (DiagnosticCode::TypeMismatch, "String::length".to_owned()),
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn explicit_method_ref_witnesses_constrain_selection_and_return() {
        let diags = check(
            r#"
import java.util.function.Function;
import java.util.function.Supplier;
class Ref {
    static class B { <T extends Number> B(T t) {} }
    static class Z { <T extends Number> Z() {} }
    static <T extends Number> T num(T t) { return t; }
    static <T> T any() { return null; }
    static <T extends Number> T varargs(T... xs) { return null; }
    Function<String,B> badCtor = B::<String>new;
    Function<String,B> badCtorParam = B::<Integer>new;
    Function<Integer,B> badCount = B::<Integer,Long>new;
    Supplier<Z> badBound = Z::<String>new;
    Function<String,String> badMethod = Ref::<String>num;
    Supplier<String> badReturn = Ref::<Integer>any;
    Function<String,Integer> badVararg = Ref::<Integer>varargs;
    Function<Integer,B> goodCtor = B::<Integer>new;
    Supplier<Number> goodReturn = Ref::<Integer>any;
    Function<Integer[],Integer> fixed = Ref::<Integer>varargs;
    Function<Integer,Integer> expanded = Ref::<Integer>varargs;
}
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            errors,
            [
                "B::<String>new",
                "B::<Integer>new",
                "B::<Integer,Long>new",
                "Z::<String>new",
                "Ref::<String>num",
                "Ref::<Integer>any",
                "Ref::<Integer>varargs"
            ]
        );
    }

    /// #529：方法引用也要检查成员访问权限；同一个类里的 `this::pm` 合法。
    #[test]
    fn method_reference_checks_member_access() {
        let diags = check(
            r#"
import java.util.function.Consumer;
class A { private void pm() { } void in() { Runnable r = this::pm; } }
class B { void bad(A f) { Runnable r = f::pm; } }
class C { void also(A f) { Consumer<A> c = A::pm; } }
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .collect();
        assert_eq!(
            errors,
            [
                (DiagnosticCode::InaccessibleMember, "f::pm".to_owned()),
                (DiagnosticCode::InaccessibleMember, "A::pm".to_owned()),
            ]
        );
    }

    /// #609：方法 / 构造器引用解析到了声明但函数类型上不适用时（形参个数、接收者、返回类型、
    /// 数组构造器、抽象类 / 内部类构造器、显式类型实参），javac 报 incompatible types。
    #[test]
    fn method_and_constructor_reference_applicability() {
        let diags = check(
            r#"
class CR1 { java.util.function.Supplier<String> s = Object::new; }
class CR2 { java.util.function.Supplier<String> s = StringBuilder::new; }
class CR3 { java.util.function.Function<Integer,String> s = String::new; }
class CR4 { java.util.function.Function<Integer,String> s = String[]::new; }
class CR5 { java.util.function.Supplier<String[]> s = String[]::new; }
class CR6 { java.util.function.Function<Integer,long[]> s = int[]::new; }
class OuterCR { class Inner { } }
class CRV1 { java.util.function.Supplier<OuterCR.Inner> s = OuterCR.Inner::new; }
abstract class AbsCR { }
class CRV2 { java.util.function.Supplier<AbsCR> s = AbsCR::new; }
class MR1 { java.util.function.Function<Object,Integer> f = String::length; }
class MR2 { java.util.function.Function<CharSequence,Integer> f = String::length; }
class MRG { static <T> T id(T t) { return t; } }
class MR3 { java.util.function.Function<String,Integer> f = MRG::<Integer>id; }
class MRP { static void g(Runnable x) { } void m() { g(String::length); } }
class CMP { static int compare(String a, String b) { return 0; } }
class MRQ { static void g(Runnable x) { } void m() { g(CMP::compare); } }
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert_eq!(mismatches.len(), 13, "{diags:?}");

        // 适用的写法保持安静：结果类型相容的构造器引用、接收者正好是第一个形参的实例方法
        // 引用、参数为 int 的数组构造器、外层类实例里创建内部类。
        let diags = check(
            r#"
import java.util.function.*;
class Outer {
    class Inner { }
    Supplier<Inner> a = Inner::new;
    void m() { Supplier<Outer.Inner> b = Outer.Inner::new; }
}
class Valid {
    Supplier<Object> a = StringBuilder::new;
    Supplier<String> b = String::new;
    Function<String,Integer> c = String::length;
    Function<Integer,String[]> d = String[]::new;
    Function<Integer,int[]> e = int[]::new;
}
"#,
        );
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::TypeMismatch),
            "{diags:?}"
        );
    }

    /// 泛型调用的结果作为实参时还会按形参调整类型实参：`of(sub, sub)` 能传给 `Box<Base>`；
    /// 调整也救不回来时（`Integer` 不是 `String` 的子类型）才报没有适用的方法。
    #[test]
    fn generic_call_results_adapt_to_the_parameter() {
        let diags = check(
            r#"
interface Box<T> { }
class Base { }
class Sub extends Base { }

class Main {
    static <T> Box<T> of(T a, T b) { return null; }
    static void takeBase(Box<Base> b) { }
    static void takeStrings(Box<String> b) { }

    void f() {
        takeBase(of(new Sub(), new Sub()));
        takeStrings(of(1, 2));
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["takeStrings"], "{diags:?}");
    }

    #[test]
    fn erased_raw_invocation_results_are_not_target_adaptable() {
        for source in [
            "class Main { static class Box<T> { T get() { return null; } } void f(Box raw) { String s = raw.get(); } }",
            "class Main { static class Box<T> { <R> R identity(R v) { return v; } } void f(Box raw) { String s = raw.identity(\"x\"); } }",
            "class Main { static class Box<T> { T get() { return null; } } String f(Box raw) { return (raw.get()); } }",
            "class Main { static class Box<T extends Number> { T get() { return null; } } void f(Box raw) { String s = raw.get(); } }",
            "class Main { static class Box<T> { T[] get() { return null; } } void f(Box raw) { String[] s = raw.get(); } }",
            "class Main { void f(java.util.List raw) { String s = raw.get(0); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } void f(Stream raw) { String s = raw.collect(\"x\"); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } static class Source<T> { Stream<T> stream() { return null; } } void f(Source raw) { String grouped = raw.stream().collect(\"x\"); } }",
        ] {
            let diags = check(source);
            assert!(diags.iter().any(|(code, _)| *code == DiagnosticCode::TypeMismatch), "{source}: {diags:?}");
        }
        for source in [
            "class Main { static class Box<T> { T get() { return null; } } void f(Box raw) { Object s = raw.get(); } }",
            "class Main { static class Box<T> { <R> R identity(R v) { return v; } } void f(Box raw) { Object s = raw.identity(\"x\"); } }",
            "class Main { static class Box<T> { <R> R identity(R v) { return v; } } void f(Box<Integer> box) { String s = box.identity(\"x\"); } }",
            "class Main { static class Box<T> { static <R> R identity(R v) { return v; } } void f() { String s = Box.identity(\"x\"); } }",
            "class Main { static class Box<T extends Number> { T get() { return null; } } void f(Box raw) { Number n = raw.get(); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } void f(Stream raw) { Object s = raw.collect(\"x\"); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } void f(Stream raw) { String s = (String) raw.collect(\"x\"); } }",
            "import java.util.*; class Main { static class Box<T> { List<T> values() { return null; } } void f(Box raw) { List<String> s = raw.values(); } }",
        ] {
            let diags = check(source);
            assert!(diags.iter().all(|(code, _)| *code != DiagnosticCode::TypeMismatch), "{source}: {diags:?}");
        }
    }

    #[test]
    fn erased_raw_invocation_results_cannot_adapt_to_unrelated_formals() {
        for source in [
            "class Main { static class Box<T> { T get() { return null; } } void take(String s) {} void f(Box raw) { take(raw.get()); } }",
            "class Main { static class Box<T> { <R> R identity(R v) { return v; } } void take(String s) {} void f(Box raw) { take(raw.identity(\"x\")); } }",
            "class Main { static class Box<T> { T[] get() { return null; } } void take(String[] s) {} void f(Box raw) { take(raw.get()); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } void take(String s) {} void f(Stream raw) { take(raw.collect(\"x\")); } }",
        ] {
            let diags = check(source);
            assert!(diags.iter().any(|(code, _)| *code == DiagnosticCode::ArgumentMismatch), "{source}: {diags:?}");
        }
        for source in [
            "class Main { static class Box<T> { T get() { return null; } } void take(Object s) {} void f(Box raw) { take(raw.get()); } }",
            "class Main { static class Box<T> { T get() { return null; } } void take(String s) {} void take(Object o) {} void f(Box raw) { take(raw.get()); } }",
            "class Main { static class Box<T> { T[] get() { return null; } } void take(Object[] s) {} void f(Box raw) { take(raw.get()); } }",
            "class Main { static class Box<T> { <R> R identity(R v) { return v; } } void take(String s) {} void f(Box<Integer> box) { take(box.identity(\"x\")); } }",
            "class Main { static class Stream<T> { <R> R collect(R arg) { return arg; } } void take(Object s) {} void f(Stream raw) { take(raw.collect(\"x\")); } }",
        ] {
            let diags = check(source);
            assert!(diags.iter().all(|(code, _)| *code != DiagnosticCode::ArgumentMismatch), "{source}: {diags:?}");
        }
    }

    #[test]
    fn fixed_generic_return_classes_do_not_adapt_to_unrelated_formals() {
        let diags = check(
            r#"
import java.util.*;
class Main {
    static <T> List<T> values() { return null; }
    static <T> Set<T> set() { return null; }
    static <T> T any() { return null; }
    static <T> List<T> overloaded(T value) { return null; }
    static <T> T overloaded(String value) { return null; }
    static void number(Number n) {}
    static void text(String n) {}
    static void list(List<String> n) {}
    static void collection(Collection<Integer> n) {}
    static class Raw<T extends Number> { void receive(T item) {} }
    void f(Raw raw) {
        number(List.of());
        text(values());
        list(set());
        text((values()));
        raw.receive(List.of());

        list(values());
        collection(set());
        list(List.of());
        number(any());
        text(overloaded(""));
        raw.receive(any());
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["number", "text", "list", "text", "receive"],
            "{diags:?}"
        );
    }

    /// 跨包引用包私有的顶层类 / 成员类型，以及不满足访问规则的 protected 成员类型（#308）。
    /// javac 在 import 行和每次使用处都报错；这里只在使用处报。
    #[test]
    fn reports_inaccessible_types_across_packages() {
        let errors = errors_in_all_files(
            r#"
//- /app/a/S.java
package app.a;
class S { }
//- /app/a/A.java
package app.a;
public class A { static class N { } }
//- /app/a/P.java
package app.a;
public class P { protected static class M { } }
//- /app/b/C.java
package app.b;
import app.a.S;
import app.a.A;
import app.a.P;
class C extends S { }
class D { A.N n; P.M m; }
"#,
        );
        assert_eq!(
            errors,
            [
                (
                    "/app/b/C.java".to_owned(),
                    DiagnosticCode::InaccessibleMember,
                    "S".to_owned()
                ),
                (
                    "/app/b/C.java".to_owned(),
                    DiagnosticCode::InaccessibleMember,
                    "N".to_owned()
                ),
                (
                    "/app/b/C.java".to_owned(),
                    DiagnosticCode::InaccessibleMember,
                    "M".to_owned()
                ),
            ],
            "{errors:#?}"
        );
    }

    /// 子类的成员类里继承 protected 成员类型：访问处的各层外层类都算，中间那层是子类也行。
    #[test]
    fn protected_member_types_from_nested_classes_of_subclasses() {
        let errors = errors_in_all_files(
            r#"
//- /app/a/P.java
package app.a;
public class P {
    protected static class M { }
    protected abstract static class W<A, B> { }
}
//- /app/a/Q.java
package app.a;
public class Q<A, B> extends P { }
//- /app/b/C.java
package app.b;
class Outer {
    class Pane extends app.a.P {
        final class X extends M { }
    }
    class Sorter extends app.a.Q<String, Integer> {
        private class Y extends W<String, Integer> { }
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// 同包、public 的嵌套类型、在声明类 / 子类里使用的 protected 成员类型都合法。
    #[test]
    fn accepts_accessible_types() {
        let errors = errors_in_all_files(
            r#"
//- /app/a/S.java
package app.a;
class S { }
//- /app/a/A.java
package app.a;
public class A { public static class N { } }
//- /app/a/P.java
package app.a;
public class P {
    protected static class M { }
    protected class I { }
    M own;
    class Inner { M m; I i; }
}
//- /app/a/Use.java
package app.a;
class Use { S s; A.N n; P.M m; P.I i; }
//- /app/b/Sub.java
package app.b;
import app.a.P;
class Sub extends P {
    M m;
    I i;
    P.M pm;
    P.I pi;
}
"#,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    /// 别的类的私有成员类型在类外也访问不到。
    #[test]
    fn reports_private_member_type_from_outside() {
        let errors = errors_in_all_files(
            r#"
//- /app/a/A.java
package app.a;
public class A { private static class Hidden { } }
//- /app/b/B.java
package app.b;
import app.a.A;
class B { A.Hidden h; }
"#,
        );
        assert_eq!(
            errors,
            [(
                "/app/b/B.java".to_owned(),
                DiagnosticCode::InaccessibleMember,
                "Hidden".to_owned()
            )],
            "{errors:#?}"
        );
    }

    /// 报错文案是双语文案，且和 javac 的 `return outside method` 一致。
    #[test]
    fn return_outside_method_message() {
        let messages = messages_with_code(
            "class T { { return; } static { return 1; } }",
            DiagnosticCode::MisplacedReturn,
        );
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages.iter().all(|m| {
                m == "`return` 不在方法、构造器或 lambda 里"
                    || m == "`return` outside method, constructor or lambda"
            }),
            "{messages:?}"
        );
    }

    /// `var` 当类型名、写在 javac 不接受的类型位置，以及 lambda 形参写法混用；合法的 `var`
    /// 和名叫 `var` 的局部变量不报。
    #[test]
    fn misplaced_var_and_mixed_lambda_params() {
        let text = r#"
interface Op { int apply(int a, int b); }
class var {}
class Main {
    var field;
    void m(var p, String[] words) {
        var ok = 1;
        var[] arr = words;
        int var = 2;
        Op f = (x, var y) -> x + y;
        Op g = (var x, var y) -> x + y + var;
    }
}
"#;
        let found = |level| {
            check_fixture(test_fixture::fixture_with_level(text, level))
                .into_iter()
                .filter(|(code, _)| {
                    matches!(
                        code,
                        DiagnosticCode::IllegalVar | DiagnosticCode::InvalidLambdaParameters
                    )
                })
                .map(|(code, text)| (code.as_str(), text))
                .collect::<Vec<_>>()
        };
        let var = || ("illegal-var", "var".to_owned());
        let mixed = ("invalid-lambda-parameters", "(".to_owned());
        assert_eq!(found(25), [var(), var(), var(), var(), mixed.clone()]);
        // 语言级别 10 之前 `var` 是普通的类型名：只剩省略类型和写明类型的混用
        assert_eq!(found(8), [mixed]);
    }

    /// #611：`record`、`sealed`、`permits`、`yield` 不能当类型声明名或类型参数名；
    /// 它们当字段 / 方法名仍然合法。
    #[test]
    fn restricted_type_names() {
        let diags = check_fixture(test_fixture::fixture_with_level(
            r#"
class record { }
interface sealed { }
class permits { }
class yield { }
class RT1<sealed> { }
class Ok { int record; int sealed; int permits; int yield; void record() { } }
"#,
            25,
        ));
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalVar)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            found,
            ["record", "sealed", "permits", "yield", "sealed"],
            "{diags:?}"
        );
    }

    /// 只保留类型不匹配的诊断，返回诊断覆盖的源码文本。
    fn mismatches(text: &str) -> Vec<String> {
        check(text)
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text)
            .collect()
    }

    /// 没有类型层面的错误（类型不匹配、实参不匹配、调用不明确）。
    fn assert_clean(text: &str) {
        let diags = check(text);
        let wrong: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::AmbiguousCall
                )
            })
            .collect();
        assert!(wrong.is_empty(), "{diags:?}");
    }

    /// #443：`null` 既不是数组也不是 `Iterable`，增强 for 不能遍历它。
    #[test]
    fn enhanced_for_rejects_null() {
        assert_eq!(
            mismatches("class M2 { void m() { for (int i : null) { } } }"),
            ["null"]
        );
        // 数组（基本类型数组的元素可以装箱）和 Iterable 仍然合法
        assert_clean(
            r#"
class Main {
    void m(java.util.List<String> list, String[] names, int[] numbers) {
        for (int i : numbers) { }
        for (Integer i : numbers) { }
        for (String s : names) { }
        for (String s : list) { }
    }
}
"#,
        );
    }

    /// 条件表达式的数值提升类型要按目标类型检查：包装类目标不接受拓宽后再装箱，
    /// 也不接受窄分支拼出来的类型（#623）。
    #[test]
    fn conditional_numeric_target_is_checked_for_wrappers() {
        let diags = check(
            r#"
class Main {
    void m(boolean b) {
        Integer i1 = b ? 1 : 2L;
        Long l1 = b ? 1 : 2;
        Double d1 = b ? 1 : 2L;
        Double d3 = b ? 1 : 2;
        Integer i3 = b ? 'a' : 'b';
        Integer ok1 = b ? 1 : 2;
        Long ok2 = b ? 1L : 2L;
        Number ok3 = b ? 1 : 2L;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "b ? 1 : 2L",
                "b ? 1 : 2",
                "b ? 1 : 2L",
                "b ? 1 : 2",
                "b ? 'a' : 'b'"
            ],
            "{diags:?}"
        );
    }

    /// 增强 for 的元素类型要能赋给循环变量，包括基本类型之间的转换和数组创建表达式（#623）。
    #[test]
    fn foreach_primitive_element_is_checked() {
        let diags = check(
            r#"
class Main {
    void m() {
        for (String x : new int[] {1, 2}) { }
        for (long x : new int[] {1, 2}) { }
        for (int x : new long[] {1, 2}) { }
        for (String x : new char[] {'a'}) { }
        for (int x : new String[] {"a"}) { }
        for (Long x : new int[] {1}) { }
        for (Integer x : new char[] {'a'}) { }
        for (char x : new int[] {1}) { }
        for (Integer ok : new int[] {1}) { }
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 7, "{diags:?}");
    }

    /// 泛型方法的类型参数由多个实参推断时，每个实参给出的下界都要在上界之内（#625）。
    #[test]
    fn generic_method_bound_checks_later_arguments() {
        let diags = check(
            r#"
class Main {
    <T extends Number> T f(T a, T b) { return a; }
    <T extends CharSequence> T g(T a, T b) { return a; }
    <T extends Number> T[] h(T... a) { return a; }
    void m() {
        f(1, "b");
        g("a", 1);
        h(1, "b");
        Number n = f(1, 2L);
    }
}
"#,
        );
        let mismatches: Vec<(&DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(code, text)| (code, text.as_str()))
            .collect();
        assert_eq!(
            mismatches,
            [
                (&DiagnosticCode::ArgumentMismatch, "f"),
                (&DiagnosticCode::ArgumentMismatch, "g"),
                (&DiagnosticCode::ArgumentMismatch, "h"),
            ],
            "{diags:?}"
        );
    }

    /// 数组元素类型不可具体化时不能创建数组；类字面量不能带类型实参（#625）。
    #[test]
    fn wildcard_arrays_and_parameterized_class_literals() {
        let diags = check(
            r#"
class Main {
    void m() {
        Object[] a = new java.util.List<? extends Number>[1];
        Object[] b = new java.util.List<? super Number>[1];
        Object[] c = new java.util.List<?>[1];
    }
    Object c1 = java.util.List<String>.class;
    Object c2 = java.util.Map<String, Integer>.class;
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 6, "{diags:?}");
        assert!(
            mismatches
                .iter()
                .any(|text| text.contains("? extends Number")),
            "{diags:?}"
        );
        assert!(
            mismatches
                .iter()
                .any(|text| text.contains("? super Number")),
            "{diags:?}"
        );
        assert!(
            mismatches.iter().any(|text| text.starts_with("<String>")),
            "{diags:?}"
        );
        assert!(
            mismatches
                .iter()
                .any(|text| text.contains("<String, Integer>")),
            "{diags:?}"
        );
    }

    /// 嵌套数组初始化器、维度顺序不对的数组创建、类型变量 catch 形参都要报（#626）。
    #[test]
    fn malformed_arrays_and_typevar_catch() {
        let diags = check(
            r#"
class Main {
    int[] a = {{1}};
    String[] b = {{"x"}};
    int[][] c = new int[][2];
    int[][] d = new int[2][];
    <T extends Exception> void m() { try { } catch (T e) { } }
    <T extends Exception> void n() { try { } catch (T | RuntimeException e) { } }
}
"#,
        );
        let array_errors: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidArrayCreation)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(array_errors.len(), 3, "{diags:?}");
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["T", "T"], "{diags:?}");
    }

    /// `var` 从 `null` 推断时类型参数取上界 `Object`，不能悄悄接受后面的赋值（#630）。
    #[test]
    fn var_from_null_infers_object() {
        let diags = check(
            r#"
import java.util.List;

class Main {
    <T> List<T> listOf(T t) { return null; }
    <T> T id(T t) { return t; }
    void m() {
        var l = listOf(null);
        String s = l.get(0);
        var x = id(null);
        String t = x;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["l.get(0)", "x"], "{diags:?}");
    }

    /// 匿名类使用显式类型实参时同样按目标类型检查；原始类型的继承关系对不上时也报（#633）。
    #[test]
    fn anonymous_generic_targets_and_raw_assignability() {
        let diags = check(
            r#"
class Box<T> {}
class RP<T> {}
class RC<T> extends RP<T> {}

class Main {
    void p(Box<Integer> b) {}
    void f() {
        String s = new Box<Number>() {};
        Box<Integer> b = new Box<String>() {};
        p(new Box<Number>() {});
    }
    Box<Integer> g() { return new Box<Number>() {}; }
    void m(RP p) { RC c = p; }
    RC r() { RP p = null; return p; }
    void a(java.util.List[] l) { java.util.ArrayList[] a = l; }
}
"#,
        );
        let type_mismatches = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .count();
        let argument_mismatches = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .count();
        assert_eq!(type_mismatches, 6, "{diags:?}");
        assert_eq!(argument_mismatches, 1, "{diags:?}");
    }

    /// 菱形匿名类的父类型要按无目标推断定下来，成员查找和赋值才能继续（#633）。
    #[test]
    fn anonymous_diamond_has_usable_supertype() {
        let diags = check(
            r#"
class Main {
    void m() {
        new java.util.ArrayList<>() {}.nonexistent();
        var x = new java.util.ArrayList<>() {};
        x.nonexistent();
        var y = new java.util.ArrayList<>() {};
        String s = y;
    }
}
"#,
        );
        let unresolved = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedMethod)
            .count();
        let mismatches = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .count();
        assert_eq!(unresolved, 2, "{diags:?}");
        assert_eq!(mismatches, 1, "{diags:?}");
    }

    /// 类型参数只在声明它的作用域里可见；上界不能是基本类型或数组类型（#639）。
    #[test]
    fn type_parameter_scope_and_bound_shape() {
        let diags = check(
            r#"
class TP1<T> {}
class TP2 { TP1<T> x; }
class TP3 { <T> void m() {} void n() { java.util.List<T> x; } }
class TP4 { void m() { class L<T> {} } java.util.List<T> x; }
class BD1<T extends int> {}
class BD2<T extends String[]> {}
class BD3<T extends int[]> {}
"#,
        );
        let unresolved = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .count();
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(unresolved, 3, "{diags:?}");
        assert_eq!(mismatches, ["int", "String[]", "int[]"], "{diags:?}");
    }

    /// #444：`int a[], b;` 里括号只属于 `a`，`b` 是 `int`，数组值不能赋给它。
    #[test]
    fn c_style_declarator_array_rhs_is_checked() {
        assert_eq!(
            mismatches(
                r#"
class M3 {
    void m() {
        int a[], b;
        b = new int[1];
    }
    void ok() {
        int[] c, d;
        int e, f[];
        c = new int[1];
        d = new int[1];
        e = 1;
        f = new int[1];
    }
}
"#
            ),
            ["new int[1]"]
        );
    }

    /// #445：数组的 `.clone()` 返回数组本身的类型，赋给别的类型要报错。
    #[test]
    fn array_clone_assignment_is_checked() {
        assert_eq!(
            mismatches(
                r#"
class M5 {
    void m() {
        String[] s3 = new int[] {1}.clone();
        String s = new int[] {2}.clone();
    }
    void ok() {
        int[] c = new int[] {1}.clone();
        Object o = new int[] {1}.clone();
        Cloneable cl = new String[] {"a"}.clone();
        String[] s = new String[] {"a"}.clone();
        Object[] objs = new String[] {"a"}.clone();
    }
}
"#
            ),
            ["new int[] {1}.clone()", "new int[] {2}.clone()"]
        );
    }

    /// #446：泛型方法推出的结果也要和目标类型核对，不能因为调用本身成立就放过赋值。
    #[test]
    fn generic_call_result_assignment_is_checked() {
        let rejected: Vec<String> = check(
            r#"
class M6 {
    static <T> T[] id(T[] x) { return x; }
    static <T> T id2(T x) { return x; }
    static <T> T[] copy(T[] x, int n) { return x; }
    void m() {
        long[] c3 = id(new int[] {1});
        int[] c4 = id(new int[] {2});
        long[] c5 = copy(new int[] {1}, 2);
    }
    void ok() {
        Integer[] a = id(new Integer[] {1});
        int[] b = id2(new int[] {2});
        Integer[] c = copy(new Integer[] {1}, 2);
        Object[] d = copy(new String[] {"a"}, 1);
    }
}
"#,
        )
        .into_iter()
        .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
        .map(|(_, text)| text)
        .collect();
        assert_eq!(rejected, ["id", "id", "copy"]);
    }

    /// #447：赋值表达式作条件时，结果也必须是 boolean。
    #[test]
    fn assignment_conditions_must_be_boolean() {
        assert_eq!(
            mismatches(
                r#"
class M7 {
    void m(int x) { if (x = 1) { } }
    void n(int x) { while (x = 2) ; }
    void o(int x) { do { } while (x = 3); }
    void p(int x) { for (; x = 4; ) { } }
    void q(String s) { while (s = "a") { } }
    void r(int x) { if ((x = 5)) { } }
    void ok(boolean b, int x, String s) {
        if (b = true) { }
        while (b = false) { }
        if ((b = true)) { }
        if ((x = 1) == 1) { }
        for (; (s = "a").isEmpty(); ) { }
    }
}
"#
            ),
            ["x = 1", "x = 2", "x = 3", "x = 4", "s = \"a\"", "(x = 5)"]
        );
    }

    /// #448：`null` 不能转换成基本类型，只能转换成引用类型。
    #[test]
    fn null_cast_to_primitive_is_rejected() {
        assert_eq!(
            mismatches(
                r#"
class M9 {
    void m() {
        int f = (int) null;
        double g = (double) null;
        boolean h = (boolean) null;
    }
    void ok() {
        Object a = (int[]) null;
        Object b = (Throwable) null;
        Integer c = (Integer) null;
        Object d = (Object) null;
        int e = (int) (Integer) null;
        long l = (long) (Long) null;
    }
}
"#
            ),
            ["null", "null", "null"]
        );
    }

    /// 语言级别和语法诊断，用来测 Java 8 前后的规则。
    fn level_diags(text: &str, level: u32) -> Vec<(DiagnosticCode, String)> {
        check_fixture(test_fixture::fixture_with_level(text, level))
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::FeatureNotAvailable | DiagnosticCode::SyntaxError
                )
            })
            .collect()
    }

    /// try-with-resources 直接写已有变量从 Java 9 开始才有；声明形式在 8 也合法。
    #[test]
    fn try_with_resources_variable_needs_java_9() {
        let text = r#"
class A implements AutoCloseable { public void close() {} }
class Main {
    void m() throws Exception {
        A r = new A();
        try (r) { }
        try (A a = new A()) { }
    }
}
"#;
        assert_eq!(
            level_diags(text, 8),
            [(DiagnosticCode::FeatureNotAvailable, "r".to_owned())]
        );
        assert_eq!(level_diags(text, 25), []);
    }

    /// 匿名类的菱形语法 `<>` 从 Java 9 开始才有；写明类型参数的匿名类和平凡的菱形在 8 也合法。
    #[test]
    fn diamond_anonymous_class_needs_java_9() {
        let text = r#"
import java.util.ArrayList;
class Main {
    void m() {
        ArrayList<String> anon = new ArrayList<>() { };
        ArrayList<String> explicit = new ArrayList<String>() { };
        ArrayList<String> plain = new ArrayList<>();
    }
}
"#;
        assert_eq!(
            level_diags(text, 8),
            [(DiagnosticCode::FeatureNotAvailable, "<>".to_owned())]
        );
        assert_eq!(level_diags(text, 25), []);
    }

    /// 内部类（非静态成员类、局部类、匿名类）里的静态成员从 Java 16 开始才有；
    /// 常量变量、静态嵌套类和接口里的成员在 8 也合法。
    #[test]
    fn static_members_in_inner_classes_need_java_16() {
        let text = r#"
class Outer {
    class Inner {
        static int x = 1;
        static void f() { }
        static { }
        static class N { }
        interface I { }
        static final int K = 1;
        static final String S = "s";
    }
    static class Nested {
        static int y = 1;
        interface J { }
    }
}
interface Iface {
    class InInterface {
        static int z = 1;
    }
}
"#;
        let statics =
            |count: usize| vec![(DiagnosticCode::FeatureNotAvailable, "static".to_owned()); count];
        let mut expected = statics(4);
        expected.push((DiagnosticCode::FeatureNotAvailable, "interface".to_owned()));
        assert_eq!(level_diags(text, 8), expected);
        assert_eq!(level_diags(text, 25), []);
    }

    /// 局部类、匿名类以及枚举里的成员类同样是内部类，静态成员受同一条规则约束。
    #[test]
    fn static_members_in_local_and_anonymous_classes_need_java_16() {
        let text = r#"
class Main {
    void m() {
        class Local {
            static int l = 1;
            static final int LK = 1;
        }
        Runnable anon = new Runnable() {
            static int a = 1;
            public void run() { }
        };
    }
}
enum E {
    A;
    class Inner {
        static int e = 1;
    }
}
"#;
        assert_eq!(
            level_diags(text, 8),
            [
                (DiagnosticCode::FeatureNotAvailable, "static".to_owned()),
                (DiagnosticCode::FeatureNotAvailable, "static".to_owned()),
                (DiagnosticCode::FeatureNotAvailable, "static".to_owned()),
            ]
        );
        assert_eq!(level_diags(text, 25), []);
    }

    /// `b = {1}`：数组初始化式只能出现在声明或 `new T[] {...}` 里，赋值右边是语法错误。
    #[test]
    fn array_initializer_is_not_an_assignment_rhs() {
        let text = r#"
class Main {
    int[] field = {1};
    void m() {
        int[] b;
        b = {1};
        b = new int[]{1};
        int[] c = {1};
        int[][] d = {{1}, {2}};
    }
}
"#;
        for level in [8, 25] {
            assert_eq!(
                level_diags(text, level),
                [(DiagnosticCode::SyntaxError, "{".to_owned())],
                "level {level}"
            );
        }
    }

    /// #403：泛型方法的返回值是类型变量时，目标类型固定下来的值要同时满足声明的上界
    /// （`String s = num()`，而 `T extends Number`）。目标类型给的是上界而不是等式：和上界
    /// 能有公共子类型的目标（`CharSequence`、`Comparable<Integer>`）javac 接受。
    #[test]
    fn generic_method_bound_conflicts_with_target() {
        let diags = check(
            r#"
class Infer {
    static <T extends Number> T num() { return null; }
    static <T> T id(T v) { return v; }
    static <T extends Number> java.util.List<T> nums() { return null; }
    void run() {
        String s = num();
        String t = id(1);
        java.util.List<String> xs = nums();
        Number n = num();
        Integer i = num();
        int x = num();
        CharSequence cs = num();
        Comparable<Integer> c = num();
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["num()", "id(1)", "nums()"], "{diags:?}");
    }

    /// #404：显式写出的类型实参先代换进形参，再检查实参（`Expl.<String>self(1)`）。
    #[test]
    fn explicit_type_arguments_substitute_parameters() {
        let diags = check(
            r#"
class Expl {
    static <T> T self(T x) { return x; }
    void run() {
        Expl.<String>self(1);
        Expl.<String>self("x");
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::ArgumentMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["self"], "{diags:?}");
    }

    /// #405：菱形的类型实参由构造器实参推断，和声明的目标类型冲突时报告
    /// （`List<String> l = new ArrayList<>(List.of(1))`）。
    #[test]
    fn diamond_inference_conflicts_with_target() {
        let diags = check(
            r#"
class Dia {
    java.util.List<String> bad = new java.util.ArrayList<>(java.util.List.of(1));
    java.util.List<String> ok = new java.util.ArrayList<>(java.util.List.of("a"));
    java.util.List<Number> widened = new java.util.ArrayList<>(java.util.List.of(1));
    java.util.List<Object> upcast = new java.util.ArrayList<>(java.util.List.of("a"));
    java.util.List<Integer> badLong = new java.util.ArrayList<>(java.util.List.of(1L));
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "new java.util.ArrayList<>(java.util.List.of(1))",
                "new java.util.ArrayList<>(java.util.List.of(1L))"
            ],
            "{diags:?}"
        );
    }

    /// 源码根推断得比真正的根高（没有构建工具时按顶层目录推断）：目录以声明的包结尾，不报。
    #[test]
    fn package_declaration_below_an_inferred_root_is_not_reported() {
        let mut fx = fixture(
            r#"
//- /jdk/java.base/java/lang/Thing.java
package java.lang;

class Thing {}
"#,
        );
        assign_source_roots(&mut fx, &[("/jdk", SourceRootKind::Main)]);
        assert_eq!(check_fixture(fx), Vec::<(DiagnosticCode, String)>::new());
    }

    /// 包声明和文件在源码根下的目录不一致：IDEA 报，javac 不报。
    #[test]
    fn package_declaration_must_match_the_source_root_directory() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/com/example/Wrong.java
package com.bbb.demo;

class Wrong {}
"#,
        );
        assign_source_roots(&mut fx, &[("/app/src/main/java", SourceRootKind::Main)]);
        assert_eq!(
            check_fixture(fx),
            [(
                DiagnosticCode::PackageMismatch,
                "package com.bbb.demo;".to_owned()
            )]
        );
    }

    /// 目录和包声明一致（包括文件就在源码根下、用默认包）时不报。
    #[test]
    fn matching_package_and_default_package_are_clean() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/com/example/Ok.java
package com.example;

class Ok {}
//- /app/src/main/java/Main.java
class Main {}
"#,
        );
        assign_source_roots(&mut fx, &[("/app/src/main/java", SourceRootKind::Main)]);
        // check_path 不装工程，这里直接看第一个文件之外的：整个 fixture 一起检查
        for path in [
            "/app/src/main/java/com/example/Ok.java",
            "/app/src/main/java/Main.java",
        ] {
            let file = fx.file_by_path(path).source;
            let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
            assert!(diags.is_empty(), "{path}: {diags:?}");
        }
    }

    /// test 源码根也按它自己的目录检查（同一个相对路径，main 和 test 是两棵树）。
    #[test]
    fn package_declaration_is_checked_in_test_source_roots() {
        let mut fx = fixture(
            r#"
//- /app/src/test/java/com/example/WrongTest.java
package com.bbb.test;

class WrongTest {}
"#,
        );
        assign_source_roots(
            &mut fx,
            &[
                ("/app/src/main/java", SourceRootKind::Main),
                ("/app/src/test/java", SourceRootKind::Test),
            ],
        );
        assert_eq!(
            check_fixture(fx),
            [(
                DiagnosticCode::PackageMismatch,
                "package com.bbb.test;".to_owned()
            )]
        );
    }

    /// 生成代码的目录结构不可靠，不检查。
    #[test]
    fn generated_source_roots_are_skipped() {
        let mut fx = fixture(
            r#"
//- /app/target/generated-sources/com/example/Gen.java
package com.bbb.gen;

class Gen {}
"#,
        );
        assign_source_roots(
            &mut fx,
            &[("/app/target/generated-sources", SourceRootKind::Generated)],
        );
        assert!(check_fixture(fx).is_empty());
    }

    /// 散落文件（不属于任何源码根）没有目录可核对，相信声明。
    #[test]
    fn package_outside_a_source_root_is_not_checked() {
        let diags = check(
            r#"
package com.bbb.demo;

class Main {}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// 报文同时给出声明的包和文件实际所在的包。
    #[test]
    fn package_mismatch_message_names_both_packages() {
        let mut fx = fixture(
            r#"
//- /app/src/main/java/com/example/Wrong.java
package com.bbb.demo;

class Wrong {}
"#,
        );
        assign_source_roots(&mut fx, &[("/app/src/main/java", SourceRootKind::Main)]);
        let file = fx.file().source;
        let diags = diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        let message = diags
            .iter()
            .find(|d| d.code == DiagnosticCode::PackageMismatch)
            .map(|d| d.message.as_str())
            .unwrap_or_else(|| panic!("没有 package-mismatch: {diags:?}"));
        assert!(
            message.contains("com.bbb.demo") && message.contains("com.example"),
            "{message}"
        );
    }

    /// #406：泛型方法的擦除和继承来的（或同一个类里的）方法相同、又互不覆写时是
    /// name clash（JLS 8.4.8.3）。合法的泛型覆写、按擦除覆写泛型方法不报。
    #[test]
    fn generic_method_with_inherited_erasure_clashes() {
        let diags = check(
            r#"
class Base { void f(java.util.List<String> l) { } }
class Sub extends Base { <T> void f(java.util.List<T> l) { } }
interface I { void g(java.util.List<String> l); }
class Impl implements I { public <T> void g(java.util.List<T> l) { } }
class Dup {
    void h(java.util.List<String> l) { }
    <T> void h(java.util.List<T> l) { }
}
class Base2 { <T> void k(java.util.List<T> l) { } }
class Sub2 extends Base2 { @Override void k(java.util.List l) { } }
interface J { <T> void m(java.util.List<T> l); }
class Impl2 implements J { public <T> void m(java.util.List<T> l) { } }
"#,
        );
        let clashes: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::NameClash)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(clashes, ["f", "g", "h"], "{diags:?}");
    }

    /// #407：`@FunctionalInterface` 要求接口恰好有一个抽象方法（JLS 9.6.4.4）：
    /// `Object` 的公有方法、`default` / `static` 方法不算，继承来的抽象方法算。
    #[test]
    fn functional_interface_annotation_requires_one_abstract_method() {
        let diags = check(
            r#"
@FunctionalInterface interface Two { void a(); void b(); }
@FunctionalInterface interface Empty {}
@FunctionalInterface interface SameName { void a(String s); void a(int i); }
@FunctionalInterface class NotInterface { void a() {} }
@FunctionalInterface interface One { void a(); }
@FunctionalInterface interface WithDefault { void a(); default void b() {} }
@FunctionalInterface interface WithObject { void a(); boolean equals(Object o); int hashCode(); String toString(); }
@FunctionalInterface interface Inherited extends java.util.function.Supplier<String> { String get(); }
@interface Custom {}
@Custom interface CustomAnnotated { void a(); }
"#,
        );
        let found: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::FunctionalInterface)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["@FunctionalInterface"; 4], "{diags:?}");
    }

    /// javac: sealed class must have subclasses。有 permits 子句、或者工作区里有子类型时
    /// 不报；嵌套的 sealed 类型各自检查。
    #[test]
    fn sealed_type_needs_subclasses() {
        let diags = check(
            r#"
sealed class Root { }
sealed interface Shape { }
sealed class WithPermits permits Leaf { }
final class Leaf extends WithPermits { }
sealed class WithSubclass { }
final class Sub extends WithSubclass { }
class Outer {
    sealed class Nested { }
    sealed class NestedOk { }
    final class NestedSub extends NestedOk { }
}
"#,
        );
        let sealed: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::SealedSubtype)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(sealed, ["Root", "Shape", "Nested"], "{diags:?}");
        assert_eq!(diags.len(), 3, "{diags:?}");
    }

    /// 没写 permits 时，允许的子类型只看同一个编译单元：子类型在别的文件里时
    /// javac 报 `sealed class must have subclasses`，子类型自己也因为不在允许列表里报错。
    #[test]
    fn sealed_type_with_subclass_in_another_file_needs_permits() {
        let diags = check_path(
            r#"
//- /app/Root.java
package app;
sealed class Root { }
//- /app/Leaf.java
package app;
final class Leaf extends Root { }
"#,
            "/app/Root.java",
        );
        let sealed: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::SealedSubtype)
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            sealed,
            [(DiagnosticCode::SealedSubtype, "Root")],
            "{diags:?}"
        );
    }

    /// 返回值的函数式接口：块体必须每条路径都 return 值（或 throw / 停不下来）。
    /// javac: incompatible types: bad return type in lambda expression, missing return value。
    #[test]
    fn lambda_block_must_return_a_value_on_every_path() {
        let diags = check(
            r#"
import java.util.function.*;
class Main {
    static boolean flag = true;
    Supplier<Integer> missing = () -> { if (flag) return 1; };
    Supplier<Integer> empty = () -> { };
    Supplier<Integer> bare = () -> { return; };
    Supplier<Integer> partial = () -> { if (flag) return 1; else return; };
    Supplier<Integer> complete = () -> { if (flag) return 1; return 2; };
    Supplier<Integer> throwsOnly = () -> { throw new RuntimeException(); };
    Supplier<Integer> loops = () -> { while (true) { } };
    Supplier<Integer> ifElse = () -> { if (flag) return 1; else throw new RuntimeException(); };
    Runnable ok = () -> { if (flag) return; };
    Runnable bad = () -> { if (flag) return 1; return; };
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "{ if (flag) return 1; }",
                "{ }",
                "{ return; }",
                "{ if (flag) return 1; else return; }",
                "{ if (flag) return 1; return; }",
            ],
            "{diags:?}"
        );
    }

    /// #612：permits 子句里不能重复、不能引用自己、必须直接继承 sealed 类型。
    #[test]
    fn sealed_permits_clause_is_validated() {
        let diags = check(
            r#"
sealed class SP1 permits SP1A, SP1A { }
final class SP1A extends SP1 { }
sealed class SP2 permits SP2A { }
class SP2A { }
sealed class SP3 permits SP3 { }
sealed class SP4 permits SP4A { }
final class SP4A { }
sealed class Ok permits OkA { }
final class OkA extends Ok { }
"#,
        );
        let sealed: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::SealedSubtype)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(sealed, ["SP1A", "SP2A", "SP3", "SP4A"], "{diags:?}");
    }

    /// #612：匿名模块里 permitted 子类型必须和 sealed 类型在同一个包里。
    #[test]
    fn sealed_permitted_subtype_must_be_in_the_same_package() {
        let diags = check_path(
            r#"
//- /p/SP5.java
package p;
public sealed class SP5 permits q.SP5A { }
//- /q/SP5A.java
package q;
public final class SP5A extends p.SP5 { }
"#,
            "/p/SP5.java",
        );
        let sealed: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::SealedSubtype)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(sealed, ["SP5A"], "{diags:?}");
    }

    /// #627：接口字段必须带初值，接口不能声明构造器，default 方法不能覆盖 `equals`。
    #[test]
    fn interface_field_constructor_and_default_equals_rules() {
        let diags = check(
            r#"
interface I3 { int X; }
class E3 implements I3 { }
interface IF1 { Object o; }
interface IF2 { static int y; }
interface I2 { I2() { } }
interface I1 { default boolean equals(Object o) { return false; } }
class E1 implements I1 { }
"#,
        );
        let invalid: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidDeclaration)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["X", "o", "y", "I2"], "{diags:?}");
        // default equals 的检查要求 java.lang.Object 来自类路径（测试里的 minicore 是源码），
        // 这里只确认没有把合法的接口方法误报成非法声明。
        assert!(
            !diags
                .iter()
                .any(|(code, text)| *code == DiagnosticCode::InvalidDeclaration && text == "equals"),
            "{diags:?}"
        );
    }

    /// #629：继承非静态成员类时，子类的外层实例链里必须有这个外层类的实例。
    #[test]
    fn inner_superclass_needs_an_enclosing_instance() {
        let diags = check(
            r#"
class O { class A { } }
class C10 { class B extends O.A { B() { } } }
class O2 { class A { } class C { class B extends O2.A { } } }
class O3 { class A { } static class B extends O3.A { } }
"#,
        );
        let invalid: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidDeclaration)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(invalid, ["O.A", "O3.A"], "{diags:?}");
    }

    /// #631：静态导入非静态成员类型、从无名包 import 都不合法。
    #[test]
    fn static_import_of_instance_member_type_is_rejected() {
        let diags = check_path(
            r#"
//- /p/A.java
package p;
public class A { public class Inner { } }
//- /Main.java
import static p.A.Inner;
class M { Inner i; }
"#,
            "/Main.java",
        );
        let import: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(import, ["p.A.Inner"], "{diags:?}");
        let uses: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(uses, ["Inner"], "{diags:?}");
    }

    /// #631：无名包里的类型不能被 import。
    #[test]
    fn import_from_unnamed_package_is_rejected() {
        let diags = check_path(
            r#"
//- /A.java
class A { }
//- /Main.java
import A;
class Main { A a; }
"#,
            "/Main.java",
        );
        let import: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedImport)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(import, ["A"], "{diags:?}");
    }

    /// #634：重复的构造器、擦除后相同的构造器（含枚举、记录和局部类）。
    #[test]
    fn constructor_signature_clashes_are_reported() {
        let diags = check(
            r#"
class DC1 { DC1() {} DC1() {} }
class DC2 { DC2(int x) {} DC2(int y) {} }
class DC3 { DC3(java.util.List<String> a) {} DC3(java.util.List<Integer> b) {} }
class DC4 { DC4(int... a) {} DC4(int[] b) {} }
enum E { A; E() {} E(int x) {} E(int y) {} }
record R(int x) { R(int a, int b) {} R(int c, int d) {} }
class Outer { void f() { class L { L() {} L() {} } } }
"#,
        );
        let clashes: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::DuplicateVariable | DiagnosticCode::NameClash
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            clashes,
            [
                (DiagnosticCode::DuplicateVariable, "DC1"),
                (DiagnosticCode::DuplicateVariable, "DC2"),
                (DiagnosticCode::NameClash, "DC3"),
                (DiagnosticCode::DuplicateVariable, "DC4"),
                (DiagnosticCode::DuplicateVariable, "E"),
                (DiagnosticCode::DuplicateVariable, "R"),
                (DiagnosticCode::DuplicateVariable, "L"),
            ],
            "{diags:?}"
        );
    }

    /// #637：接口的静态方法不能通过实例调用；类的静态方法仍然可以。
    #[test]
    fn static_interface_method_cannot_be_called_through_an_instance() {
        let diags = check(
            r#"
class SI1 { interface I { static void s() {} } void m(I i) { i.s(); } }
class SI2 { interface J { private static void s() {} } void m(J j) { j.s(); } }
class SI3 { static class C { static void s() {} } void m(C c) { c.s(); } }
"#,
        );
        let static_context: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::StaticContext)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(static_context, ["s", "s"], "{diags:?}");
    }

    /// #638：限定类型的开头不是已知的包时，整个类型都解析不了（字段、`new`、catch、注解）。
    #[test]
    fn qualified_type_with_unknown_leading_package_is_reported() {
        let diags = check(
            r#"
class QP1 { no.such.Type t; }
class QP2 { void m() { foo.Bar b = null; } }
class QP3 { void m() { throw new no.such.E(); } }
class QP4 { void m() { try {} catch (no.such.E e) {} } }
@no.such.Ann class QP5 {}
@java.lang.NoSuchAnn class QP6 {}
class OK { java.util.List<String> x; @java.lang.Deprecated void f() {} }
"#,
        );
        let unresolved: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::UnresolvedType)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            unresolved,
            ["such", "Bar", "such", "such", "such", "NoSuchAnn"],
            "{diags:?}"
        );
    }

    /// #641：剩下的非法修饰符位置。
    #[test]
    fn remaining_illegal_modifier_positions() {
        let diags = check(
            r#"
class MD1 { void f(static String a) {} }
class MD2 { void f(private int x) {} }
class MD7 { void f() { static class L {} } }
class MD9 { void f(protected int x) {} }
class MD3 { native int f; }
class MD4 { strictfp int f; }
abstract class MD5 { volatile abstract void f(); }
volatile class MD6 {}
interface MD8 { private class Inner {} }
class MD10 { volatile void f() {} }
"#,
        );
        let modifiers: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IllegalModifiers)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            modifiers,
            ["a", "x", "L", "x", "f", "f", "f", "MD6", "Inner", "f"],
            "{diags:?}"
        );
    }

    /// 显式写出的 lambda 形参类型必须和函数式方法的形参类型一致：不装箱、不拓宽；
    /// 函数类型形参是通配符时按包含关系比较。javac: incompatible parameter types in lambda expression。
    #[test]
    fn explicit_lambda_parameter_types_match_the_function_type() {
        let diags = check(
            r#"
import java.util.*;
import java.util.function.*;
class Main {
    Function<Integer, Integer> ok = (Integer x) -> x;
    Function<Integer, Integer> boxed = (int x) -> x;
    Function<Integer, Integer> unrelated = (Number x) -> 1;
    Function<Number, Integer> narrowed = (Integer x) -> 1;
    Consumer<Object> narrower = (String s) -> {};
    Consumer<String> wider = (Object s) -> {};
    Function<? super Integer, Integer> lower = (Number x) -> 1;
    Function<? extends Number, Integer> upper = (Integer x) -> 1;
    Function<? extends Number, Integer> upperTooWide = (Object x) -> 1;
    Consumer<?> unbounded1 = (String s) -> {};
    Consumer<?> unbounded2 = (Object s) -> {};
    Function<Long, Integer> primitiveWiden = (int x) -> 1;
    Function<Integer, Integer> primitiveNarrow = (long x) -> 1;
    Function<int[], Integer> varargs = (int... x) -> 1;
    Function<int[], Integer> array = (int[] x) -> 1;
    Function<List<? extends Number>, Integer> nested = (List<Number> x) -> 1;
    Function<List<? extends Number>, Integer> nestedExact = (List<? extends Number> x) -> 1;
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "(int x) -> x",
                "(Number x) -> 1",
                "(Integer x) -> 1",
                "(String s) -> {}",
                "(Object s) -> {}",
                "(Object x) -> 1",
                "(int x) -> 1",
                "(long x) -> 1",
                "(List<Number> x) -> 1",
            ],
            "{diags:?}"
        );
    }

    /// lambda 的目标类型必须是函数式接口。javac: X is not a functional interface。
    #[test]
    fn lambda_target_must_be_a_functional_interface() {
        let diags = check(
            r#"
interface NotFn { }
interface DefaultOnly { default void m() {} }
interface StaticOnly { static void m() {} }
interface ObjectOnly { boolean equals(Object o); }
interface Two { void a(); void b(); }
abstract class OneAbstract { abstract void m(); }
@interface Ann { }
enum En { A }
class Main {
    NotFn a = () -> { };
    DefaultOnly b = () -> 1;
    StaticOnly c = (x) -> { };
    ObjectOnly d = () -> null;
    Two e = () -> { };
    OneAbstract f = () -> 0;
    En h = () -> { };
    Object i = () -> { };
    Runnable ok = () -> { };
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "() -> { }",
                "() -> 1",
                "(x) -> { }",
                "() -> null",
                "() -> { }",
                "() -> 0",
                "() -> { }",
                "() -> { }",
            ],
            "{diags:?}"
        );
    }

    /// 字段初值里引用正在声明的字段（包括 lambda 体里）是 self-reference；
    /// 用 `this.` 限定、或者引用别的字段不算。
    #[test]
    fn field_initializer_self_reference_inside_lambda() {
        let diags = check(
            r#"
import java.util.function.*;
class Main {
    Function<Integer, Integer> ok = x -> x;
    Function<Integer, Integer> other = x -> ok.apply(x);
    Function<Integer, Integer> self = x -> self.apply(x);
    Function<Integer, Integer> qualified = x -> this.qualified.apply(x);
    static Function<Integer, Integer> staticSelf = x -> staticSelf.apply(x);
    Supplier<Integer> block = () -> { return block.get(); };
}
"#,
        );
        assert_eq!(
            diags,
            [
                (DiagnosticCode::IllegalForwardReference, "self".to_owned()),
                (
                    DiagnosticCode::IllegalForwardReference,
                    "staticSelf".to_owned()
                ),
                (DiagnosticCode::IllegalForwardReference, "block".to_owned()),
            ],
            "{diags:?}"
        );
    }

    /// `_` 只能在无名变量 / 模式的位置声明：赋值目标、读取、方法形参都报。
    #[test]
    fn unnamed_variable_misuse() {
        let text = r#"
class Und {
    int f() { return 1; }
    void m() {
        int _ = 1;
        _ = 2;
        int y = _;
    }
    void p(int _) { }
    record R(int _) { }
}
"#;
        let found = |level| {
            check_fixture(test_fixture::fixture_with_level(text, level))
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::UnderscoreNotAllowed)
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
        };
        // 25：赋值目标、读取、方法形参、记录组件
        assert_eq!(found(25), ["_", "_", "_", "_"]);
        assert_eq!(found(22), ["_", "_", "_", "_"]);
        // Java 8 及以前 `_` 是普通标识符，javac 只警告
        assert_eq!(found(8), Vec::<String>::new());
    }

    /// 合法的无名变量 / 模式位置不报 `underscore-not-allowed`。
    #[test]
    fn unnamed_variable_legal_positions() {
        let text = r#"
import java.util.List;
import java.util.function.BiFunction;
import java.util.function.IntBinaryOperator;
import java.util.function.IntUnaryOperator;

class Legal implements AutoCloseable {
    int f() { return 1; }
    public void close() {}

    void m() {
        var _ = f();
        var _ = f();
        BiFunction<Integer, Integer, Integer> a = (_, _) -> 1;
        BiFunction<Integer, Integer, Integer> b = (Integer _, Integer y) -> y;
        BiFunction<Integer, Integer, Integer> c = (var _, var y) -> y;
        IntBinaryOperator d = (int _, int y) -> y;
        IntUnaryOperator e = _ -> 1;
        try { } catch (Exception _) {}
        try (var _ = new Legal()) {}
        for (var _ : new int[0]) {}
        for (int _ : new int[0]) {}
        Object o = "x";
        switch (o) { case String _ -> {} default -> {} }
        if (o instanceof String _) {}
    }
}
"#;
        let diags = check_fixture(test_fixture::fixture_with_level(text, 25));
        assert!(
            !diags.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::UnderscoreNotAllowed | DiagnosticCode::FeatureNotAvailable
            )),
            "{diags:?}"
        );
    }

    /// #594：sealed 接口的允许集是有向图，几个 sealed 接口可以共享同一批后代。每个类型
    /// 只展开一次，遍历次数与层次结构的大小成正比，不随共享路径指数增长。
    #[test]
    fn sealed_subtype_exclusion_visits_shared_subtrees_once() {
        const LEVELS: usize = 8;
        const WIDTH: usize = 16;
        let mut source = String::new();
        for level in 0..LEVELS {
            for idx in 0..WIDTH {
                let permitted: Vec<String> = if level + 1 < LEVELS {
                    (0..WIDTH)
                        .map(|next| format!("L{}_{next}", level + 1))
                        .collect()
                } else {
                    (0..WIDTH).map(|leaf| format!("Leaf{leaf}")).collect()
                };
                source.push_str(&format!(
                    "sealed interface L{level}_{idx} permits {} {{}}\n",
                    permitted.join(", ")
                ));
            }
        }
        let last: Vec<String> = (0..WIDTH)
            .map(|idx| format!("L{}_{idx}", LEVELS - 1))
            .collect();
        for idx in 0..WIDTH {
            source.push_str(&format!(
                "final class Leaf{idx} implements {} {{}}\n",
                last.join(", ")
            ));
        }
        source.push_str("class App {}\nclass Main { void f(L0_0 root) { App a = (App) root; } }\n");
        let start = std::time::Instant::now();
        let diags = check(&source);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "sealed traversal is not linear: {elapsed:?}"
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["root"], "{diags:?}");
    }

    /// #596：数组到数组的 `instanceof` 按组件类型判断能否安全转换。类型实参对得上的
    /// `List<String>[]` 到 `ArrayList<String>[]` 合法；从 `Object` 到参数化数组仍然需要
    /// 未经检查的转换。
    #[test]
    fn array_instanceof_conversions_use_component_types() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main {
    void f(List<String>[] xs, Object obj) {
        boolean a = xs instanceof ArrayList<String>[];
        boolean b = obj instanceof List<String>[];
        System.out.println("" + a + b);
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["List<String>[]"], "{diags:?}");
    }

    /// #596：当前作用域里同一个类型变量作为类型实参时，向下转换仍然可以安全检查
    /// （`List<T>` 到 `ArrayList<T>`）；不同的类型变量不能互换。
    #[test]
    fn instanceof_accepts_identical_type_variables() {
        let diags = check(
            r#"
import java.util.ArrayList;
import java.util.List;

class Main<T, U> {
    boolean f(List<T> xs, List<T[]> arrays, List<List<T>> nested) {
        boolean a = xs instanceof ArrayList<T>;
        boolean b = arrays instanceof ArrayList<T[]>;
        boolean c = nested instanceof ArrayList<List<T>>;
        boolean d = xs instanceof ArrayList<U>;
        return a || b || c || d;
    }
}
"#,
        );
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches, ["ArrayList<U>"], "{diags:?}");
    }

    /// #596：原始接收者上只擦除实例字段。静态字段 `Box.names` 的类型仍是
    /// `List<String>`（JLS §4.8），实例字段 `value` 仍然擦成 `Object`。
    #[test]
    fn raw_inherited_fields_use_erased_supertype_projection() {
        let diags = check(
            r#"
class Main {
    static class Parent<T> { T field; T[] array; static String name; }
    static class Child<T> extends Parent<String> {}
    static class Fixed extends Parent<String> {}
    void bad(Child raw, Fixed fixed, Child<Integer> typed) {
        String a = raw.field;
        String[] b = raw.array;
        String c = fixed.field;
        String d = typed.field;
        Object e = raw.field;
        String f = Child.name;
    }
    static class Inherited extends Child {
        String bad() { return field; }
        String[] badArray() { return array; }
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            ["raw.field", "raw.array", "field", "array"],
            "{diags:?}"
        );
    }

    #[test]
    fn raw_receivers_do_not_erase_static_fields() {
        let fx = fixture(
            r#"
import java.util.List;

class Box<T> {
    public T value;
    public static List<String> names;
}
class Main {
    void m(Box raw) {
        var a = raw.names;
        var b = Box.names;
        var c = raw.value;
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["raw.names", "Box.names", "raw.value"]);
        assert_eq!(
            types,
            ["List<String>", "List<String>", "Object"],
            "{types:?}"
        );
    }

    /// #596：后面的实参可以放宽已推出的交集：`A`、`B` 实现 `I` 和 `J`，`C` 只实现 `I`，
    /// `pick(A, B, C)` 的 `T` 是 `I`（javac 接受赋给 `I`）。
    #[test]
    fn later_arguments_widen_an_inferred_intersection() {
        let fx = fixture(
            r#"
class Main {
    interface I {}
    interface J {}
    static class A implements I, J {}
    static class B implements I, J {}
    static class C implements I {}
    static <T> T pick(T a, T b, T c) { return a; }
    void m() {
        var chosen = pick(new A(), new B(), new C());
        I ok = pick(new A(), new B(), new C());
        I ok2 = chosen;
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["chosen"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["Main.I"], "{types:?}");
    }

    /// #596：原始接收者上的显式类型实参被忽略（JLS §4.8）：`raw.<String>id("x")` 仍然
    /// 解析到被擦除的 `<U> U id(U)`，返回 `Object`。
    #[test]
    fn explicit_type_arguments_on_a_raw_receiver_are_ignored() {
        let fx = fixture(
            r#"
class Box<T> {
    <U> U id(U x) { return x; }
}
class Main {
    @SuppressWarnings({"rawtypes", "unchecked"})
    void m() {
        Box raw = new Box();
        Object a = raw.<String>id("x");
        var b = raw.<String>id("x");
    }
}
"#,
        );
        let types = expr_types_at(&fx, &["raw.<String>id(\"x\")"]);
        let diags = type_diags(check_fixture(fx));
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(types, ["Object"], "{types:?}");
    }

    /// 注解的类字面量参数：层次结构解析不全时（父类型缺失）子类型关系不可靠，宁可漏报；
    /// 完全解析的无关类仍然报 `InvalidAnnotation`。
    #[test]
    fn annotation_class_argument_with_an_unresolved_hierarchy_is_indeterminate() {
        let diags = invalid_annotation_diags(
            r#"
@interface A { Class<? extends Base> value(); }
class Base {}
class Sub extends MissingBase {}
class Other {}
@A(Sub.class) class Ok {}
@A(Other.class) class Bad {}
"#,
        );
        assert_eq!(diags, ["Other.class"]);
    }

    /// #605：未命名变量必须有初值，`for` 的初始化部分也一样。
    #[test]
    fn unnamed_variables_need_initializer() {
        let messages = messages_with_code(
            r#"class UU1 { void m() { int _; } }
class UU2 { void m() { final int _; } }
class UU3 { void m() { for (int _; ; ) { break; } } }
class UU4 { void m() { int _ = 1, _; } }
class UU5 { void m() { int _, _; } }
class UU6 { void m() { int \u005F; } }
class UU7 { void m() { for (final int _; ; ) { break; } } }
"#,
            DiagnosticCode::SyntaxError,
        );
        assert_eq!(messages.len(), 8, "{messages:?}");
        assert!(messages.iter().all(|m| m.contains('=')), "{messages:?}");
        let ok = messages_with_code(
            "class Ok { void m() { int _ = 1; for (int _ = 1; ; ) { break; } } }",
            DiagnosticCode::SyntaxError,
        );
        assert!(ok.is_empty(), "{ok:?}");
    }

    /// 资源变量没有初值时报一条；括号还没写完时只有语法错误。
    #[test]
    fn unfinished_resources_report_once() {
        let codes = |resource: &str| -> Vec<DiagnosticCode> {
            let text = format!(
                "class X implements AutoCloseable {{ public void close() {{}} void m() {{ try {resource} }} }}"
            );
            check(&text)
                .into_iter()
                .map(|(code, _)| code)
                .filter(|code| {
                    matches!(
                        code,
                        DiagnosticCode::InvalidDeclaration | DiagnosticCode::SyntaxError
                    )
                })
                .collect()
        };
        assert_eq!(codes("(X x) {}"), [DiagnosticCode::InvalidDeclaration]);
        assert_eq!(
            codes("(X x /* = */ ; X y = x) {}"),
            [DiagnosticCode::InvalidDeclaration]
        );
        assert_eq!(codes("(X x = ) {}"), [DiagnosticCode::SyntaxError]);
        assert_eq!(codes("(X _) {}"), [DiagnosticCode::SyntaxError]);
        assert_eq!(codes("(X x {}"), [DiagnosticCode::SyntaxError]);
    }

    /// 局部 enum / interface 从 Java 16 开始才有；局部记录已经按 16 门控。
    #[test]
    fn local_type_declarations_need_java_16() {
        let enum_text = r#"class T { void m() { enum E { A } } }"#;
        let interface_text = r#"class T { void m() { interface I { } } }"#;
        let record_text = r#"class T { void m() { record R(int x) { } } }"#;
        let count = |text, level| {
            check_fixture(test_fixture::fixture_with_level(text, level))
                .into_iter()
                .filter(|(code, _)| *code == DiagnosticCode::FeatureNotAvailable)
                .count()
        };
        for text in [enum_text, interface_text, record_text] {
            assert_eq!(count(text, 8), 1, "{text}");
            assert_eq!(count(text, 15), 1, "{text}");
            assert_eq!(count(text, 16), 0, "{text}");
            assert_eq!(count(text, 25), 0, "{text}");
        }
        // 作为成员声明时 enum / interface 一直是合法的
        for text in [
            "class T { enum E { A } }",
            "class T { interface I { } }",
            "interface T { enum E { A } }",
        ] {
            assert_eq!(count(text, 8), 0, "{text}");
        }
    }

    /// 局部注解类型在哪个级别都不允许（由 `placement` 报 not-allowed-here）。
    #[test]
    fn local_annotation_type_is_never_allowed() {
        let text = r#"class T { void m() { @interface A { } } }"#;
        for level in [8, 16, 25] {
            let diags = check_fixture(test_fixture::fixture_with_level(text, level));
            assert_eq!(
                diags
                    .iter()
                    .filter(|(code, _)| *code == DiagnosticCode::NotAllowedHere)
                    .count(),
                1,
                "level {level}: {diags:?}"
            );
        }
        // 成员位置和顶层是合法的
        for text in [
            "class T { @interface A { } }",
            "@interface A { }",
            "interface T { @interface A { } }",
        ] {
            let diags = check_fixture(test_fixture::fixture_with_level(text, 25));
            assert!(
                !diags
                    .iter()
                    .any(|(code, _)| *code == DiagnosticCode::NotAllowedHere),
                "{text}: {diags:?}"
            );
        }
    }

    /// Java 14 之前 `yield` 是普通标识符：`yield(3);` 调用同名方法时不报特性错误，
    /// 也不把后面的语句当成不可达。
    #[test]
    fn yield_method_call_before_java_14() {
        let text = r#"
class Y1 {
    void yield(int x) { }
    void m() {
        yield(3);
        int y = 1;
    }
}
class Y2 {
    int yield = 1;
    void yield(int x) { }
    void m() {
        yield = 2;
        yield(3);
    }
}
"#;
        let found = |level| {
            check_fixture(test_fixture::fixture_with_level(text, level))
                .into_iter()
                .filter(|(code, _)| {
                    matches!(
                        code,
                        DiagnosticCode::FeatureNotAvailable
                            | DiagnosticCode::MisplacedJump
                            | DiagnosticCode::UnreachableCode
                    )
                })
                .map(|(code, _)| code.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(found(8), Vec::<&str>::new());
        assert_eq!(found(13), Vec::<&str>::new());
    }

    /// #646：`yield` 是受限标识符，不加限定地调用同名方法（`yield()`）javac 拒绝；
    /// `this.yield()` 和 Java 14 之前的普通标识符写法保持安静。
    #[test]
    fn unqualified_yield_method_call_is_restricted() {
        let text = r#"
class Y {
    int yield() { return 1; }
    void m() { int x = yield(); }
    void n() { int x = this.yield(); }
}
"#;
        for level in [14, 17, 25] {
            let diags = check_fixture(test_fixture::fixture_with_level(text, level));
            let restricted: Vec<_> = diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::RestrictedIdentifier)
                .map(|(_, text)| text.as_str())
                .collect();
            assert_eq!(restricted, ["yield"], "level {level}: {diags:?}");
        }
        let diags = check_fixture(test_fixture::fixture_with_level(text, 13));
        assert!(
            !diags
                .iter()
                .any(|(code, _)| *code == DiagnosticCode::RestrictedIdentifier),
            "{diags:?}"
        );
    }

    /// switch 表达式里的真 yield 仍然按 Java 14 门控。
    #[test]
    fn real_yield_still_needs_java_14() {
        let text = r#"
class T {
    int f() {
        return switch (1) {
            default -> { yield 1; }
        };
    }
}
"#;
        let yields = |level| {
            check_fixture(test_fixture::fixture_with_level(text, level))
                .into_iter()
                .filter(|(code, text)| {
                    *code == DiagnosticCode::FeatureNotAvailable && text == "yield"
                })
                .count()
        };
        assert_eq!(yields(8), 1);
        assert_eq!(yields(13), 1);
        assert_eq!(yields(14), 0);
    }

    /// 紧凑源文件的隐式类：不能声明构造器（顶层 `Name(...)` 是缺少返回类型的方法声明），
    /// 不是抽象类（顶层的抽象方法必须实现），顶层字段和方法是实例成员（#454-#456）。
    #[test]
    fn compact_source_file_member_rules() {
        // 隐式类没有构造器；名字和文件派生的隐式类名相同也一样
        assert_eq!(
            check("Compact() { }\nvoid main() { }\n"),
            [(DiagnosticCode::CompactSourceFile, "Compact".to_owned())]
        );
        assert_eq!(
            check("Main() { }\nvoid main() { }\n"),
            [(DiagnosticCode::CompactSourceFile, "Main".to_owned())]
        );
        // 修饰符不改变它是一条缺少返回类型的方法声明：不再报构造器上的修饰符问题
        assert_eq!(
            check("static final Compact() { }\nvoid main() { }\n"),
            [(DiagnosticCode::CompactSourceFile, "Compact".to_owned())]
        );
        // 隐式类是具体类：抽象方法没有实现
        assert_eq!(
            check("abstract void absM();\nvoid main() { }\n"),
            [(DiagnosticCode::MissingImplementation, "absM".to_owned())]
        );
        // 顶层字段、方法是隐式类的实例成员：静态方法里不能用简单名引用
        assert_eq!(
            check(
                r#"
int field = 1;
void instanceMethod() { }
static void s() {
    instanceMethod();
    System.out.println(field);
}
void main() { }
"#
            ),
            [
                (DiagnosticCode::StaticContext, "instanceMethod".to_owned()),
                (DiagnosticCode::StaticContext, "field".to_owned()),
            ]
        );
        // 合法的写法：实例成员在实例方法里、静态成员在静态方法里，native / synchronized
        // 方法，和文件同名但有返回类型的方法，嵌套的抽象类和接口
        assert!(check(
            r#"
static int sf = 1;
int f = 2;
static void sm() { }
void im() { }
void use() { im(); System.out.println(f); }
static void useStatic() { sm(); System.out.println(sf); }
native void n();
synchronized void sy() { }
void Main() { }
abstract class A { abstract void m(); }
interface I { void m(); }
class Inner { void read() { System.out.println(f); } }
void main() { }
"#
        )
        .is_empty());
    }

    #[test]
    fn compact_source_implicit_enclosing_name_conflicts() {
        let cases = [
            ("void main() {} class Main {}", 25, 1),
            ("void main() {} interface Main {}", 25, 1),
            ("void main() { record Main(int n) {} }", 25, 1),
            ("void main() {} class Outer { class Main {} }", 25, 1),
            ("void main() {} class Main { class Main {} }", 25, 2),
            ("void main() { class Main {} }", 21, 0),
            ("package p; void main() {} class Main {}", 25, 0),
            ("void main() { class Main {", 25, 0),
            ("class Main {}", 25, 0),
            (
                "class Other { void f() { class Main {} } } class Main {}",
                25,
                0,
            ),
            (
                "void main() { { class Other {} } { class Other {} } }",
                25,
                0,
            ),
            ("void main() { int Main = 0; }", 25, 0),
        ];
        for (source, level, expected) in cases {
            let diags = check_fixture(test_fixture::fixture_with_level(source, level));
            let conflicts: Vec<_> = diags
                .iter()
                .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
                .map(|(_, text)| text.as_str())
                .collect();
            assert_eq!(conflicts, vec!["Main"; expected], "{source}: {diags:?}");
        }
    }

    #[test]
    fn compact_source_member_type_duplicates() {
        let duplicates = check_fixture(test_fixture::fixture_with_level(
            r#"
void main() {}
class A {}
class A {}
interface B {}
class B {}
enum C { X }
record C(int x) {}
@interface D {}
class D {}
class E {}
class E {}
interface E {}
"#,
            25,
        ));
        let found: Vec<&str> = duplicates
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateVariable)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["A", "B", "C", "D", "E", "E"], "{duplicates:?}");

        let enclosing = check_fixture(test_fixture::fixture_with_level(
            r#"
void main() {}
class Outer { class Outer {} }
class Other { void m() { class Other {} } }
"#,
            25,
        ));
        let found: Vec<&str> = enclosing
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::DuplicateClass)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(found, ["Outer", "Other"], "{enclosing:?}");

        let clean = check_fixture(test_fixture::fixture_with_level(
            r#"
int A;
void A() {}
class A {}
interface B {}
enum C { X }
record D(int x) {}
@interface E {}
class F { class X {} void m() { class X {} } }
class G { class X {} }
void main() { class A {} }
"#,
            25,
        ));
        assert!(
            !clean.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::DuplicateClass | DiagnosticCode::DuplicateVariable
            )),
            "{clean:?}"
        );
        // Java 21 in the analyzer does not enable compact-source preview.
        // Leave its unsupported syntax to the language-level diagnostic.
        let older = check_fixture(test_fixture::fixture_with_level(
            "void main() {} class A {} class A {}",
            21,
        ));
        assert!(
            !older.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::DuplicateClass | DiagnosticCode::DuplicateVariable
            )),
            "{older:?}"
        );
    }

    /// 紧凑源文件的构造器报错文案和 javac 的 `invalid method declaration; return type required` 对应。
    #[test]
    fn compact_source_file_constructor_message() {
        let messages: Vec<String> = check_messages("Compact() { }\nvoid main() { }\n")
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::CompactSourceFile)
            .map(|(_, message)| message)
            .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0] == "无效的方法声明；需要返回类型"
                || messages[0] == "Invalid method declaration; return type required",
            "unexpected message: {}",
            messages[0]
        );
    }

    /// 常量 `case` 标签的类型必须能转换成 switch 选择器的类型（JLS 14.11，javac：
    /// `constant label of type String is not compatible with switch selector type Object`）。
    #[test]
    fn incompatible_constant_case_labels() {
        let diags = check(
            r#"
class Main {
    enum E { X, Y }
    enum F { Z }
    static int f(Object o) {
        return switch (o) {
            case "a" -> 1;
            case 1 -> 2;
            case 'c' -> 3;
            case E.X -> 4;
            case null -> 5;
            default -> 6;
        };
    }
    static void g(E e, Number n) {
        switch (e) { case 1 -> {} default -> {} }
        switch (e) { case "a" -> {} default -> {} }
        switch (e) { case F.Z -> {} default -> {} }
        switch (n) { case 1 -> {} default -> {} }
    }
}
"#,
        );
        let reported: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::IncompatibleCaseLabel)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            reported,
            ["\"a\"", "1", "'c'", "1", "\"a\"", "F.Z", "1"],
            "{diags:?}"
        );
    }

    /// 报错文案是双语文案，和 javac 的 `constant label of type ... is not compatible ...` 对应。
    #[test]
    fn incompatible_constant_case_label_message() {
        let messages = messages_with_code(
            r#"class T { void m(Object o) { switch (o) { case 1 -> {} default -> {} } } }"#,
            DiagnosticCode::IncompatibleCaseLabel,
        );
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0] == "常量标签的类型 `int` 与 switch 选择器类型 `Object` 不兼容"
                || messages[0]
                    == "constant label of type `int` is not compatible with switch selector type `Object`",
            "{messages:?}"
        );
    }

    /// lambda 实参对所有候选都不适用时，和 javac 一样报"没有可以接受实参的重载"，而不是
    /// 悄悄选一个：`() -> 1` 对 `Runnable`（void，表达式体不是语句表达式）和
    /// `Callable<String>`（体返回 int，不是 String）都不相容。`() -> {}` 选 `Runnable`，
    /// `() -> "s"` 选 `Callable<String>`，`() -> 1` 对 `Callable<Integer>` 适用，都不报。
    #[test]
    fn lambda_with_no_applicable_overload() {
        let diags = check(
            r#"
interface Callable<V> { V call() throws Exception; }
interface Runnable { void run(); }
class O {
    static void f(Runnable x) { }
    static void f(Callable<String> x) { }
    static void g(Runnable x) { }
    static void g(Callable<Integer> x) { }
    void m() {
        f(() -> 1);
        f(() -> {});
        f(() -> "s");
        g(() -> 1);
    }
}
"#,
        );
        assert_eq!(diags, [(DiagnosticCode::ArgumentMismatch, "f".to_owned())]);
    }

    /// 只有一个候选的函数式接口与 lambda 体的结果类型相容时选它；参数个数合得上的候选
    /// 只有一个时，仍由 lambda 自己的检查报告具体错误（体的形状、返回类型），不重复报
    /// "没有适用的重载"。
    #[test]
    fn lambda_overload_selects_the_compatible_candidate() {
        let diags = check(
            r#"
interface StringSupplier { String get(); }
interface IntSupplier { int get(); }
class O {
    static String f(StringSupplier x) { return "s"; }
    static int f(IntSupplier x) { return 1; }
    int m() { return f(() -> 1); }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");

        let diags = check(
            r#"
interface Runnable { void run(); }
class O {
    static void h(Runnable x) { }
    void m() { h(() -> 1); }
}
"#,
        );
        assert_eq!(diags, [(DiagnosticCode::TypeMismatch, "1".to_owned())]);
    }

    /// An overload with an array, a primitive or type parameters in its signature does not keep a lambda of
    /// the wrong shape from being reported. An unfinished body is not a wrong shape.
    #[test]
    fn lambda_shape_rules_out_generic_and_non_functional_overloads() {
        let check_calls = |calls: &str| {
            check(&format!(
                r#"
interface F<A, R> {{ R apply(A a); }}
interface BF<A, B, R> {{ R apply(A a, B b); }}
interface R {{ void run(); }}
class O {{
    static <T, V> V then(T t, F<T, V> f) {{ return null; }}
    static <T, V> V then(T t, BF<T, String, V> f) {{ return null; }}
    static void on(String p, R r) {{ }}
    static void on(String p, long n) {{ }}
    static void on(String... ps) {{ }}
    void m(boolean b) {{
        {calls}
    }}
}}
"#
            ))
        };
        for call in [
            r#"then("", (x, y) -> { if (b) return x; });"#,
            r#"then("", (x, y) -> { if (b) return; return x; });"#,
            r#"then("", () -> 1);"#,
            r#"on("", x -> { });"#,
            r#"on("", () -> 1);"#,
            r#"on("", (() -> 1));"#,
        ] {
            let name = call.split('(').next().unwrap().to_owned();
            assert_eq!(
                check_calls(call),
                [(DiagnosticCode::ArgumentMismatch, name)],
                "{call}"
            );
        }
        for call in [
            r#"then("", (x, y) -> { if (b) return x; return y; });"#,
            r#"then("", x -> { throw new RuntimeException(); });"#,
            r#"on("", () -> { });"#,
            r#"on("", (() -> { return; }));"#,
            r#"then("", (x, y) -> );"#,
            r#"then("", (x, y) -> { if (b) return x; return });"#,
            r#"then("", (x, "#,
            r#"on("", (() -> );"#,
        ] {
            let diags = check_calls(call);
            let reported = diags.iter().any(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::ArgumentMismatch | DiagnosticCode::TypeMismatch
                )
            });
            assert!(!reported, "{call}: {diags:?}");
        }
    }

    /// 本身不是语句的表达式语句（`this;`）里 javac 只报 `not.stmt`：不再叠加引用和赋值的错误。
    #[test]
    fn constructor_rules_leave_rejected_statements() {
        let diags = check(
            r#"
class Main {
    Main() { this; -(this = null); super(); }
    void f() { -(this = null); }
}
"#,
        );
        assert!(
            !diags.iter().any(|(code, _)| matches!(
                code,
                DiagnosticCode::StaticContext | DiagnosticCode::AssignToFinal
            )),
            "{diags:?}"
        );
    }

    #[test]
    fn lombok_enum_required_args_constructor_with_varargs_overload() {
        let errors = errors_in_all_files(
            r#"
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {}
//- /java/util/Set.java
package java.util;
public interface Set<E> {}
//- /java/util/HashSet.java
package java.util;
public class HashSet<E> implements Set<E> {}
//- /java/util/Collections.java
package java.util;
public class Collections {
    public static <T> Set<T> emptySet() { return null; }
}
//- /app/Sets.java
package app;
import java.util.HashSet;
public class Sets {
    public static <E> HashSet<E> newHashSet(E... elements) { return null; }
}
//- /app/OrderStatus.java
package app;
import lombok.Getter;
import lombok.RequiredArgsConstructor;
import java.util.Collections;
import java.util.Set;

@Getter
@RequiredArgsConstructor
public enum OrderStatus {
    CREATED(1, "created", 10, 20),
    AUDIT_PASS(2, "pass");
    private final Integer code;
    private final String name;
    private final Set<Integer> useList;

    OrderStatus(Integer code, String name) {
        this(code, name, Collections.emptySet());
    }

    OrderStatus(Integer code, String name, Integer... useType) {
        this(code, name, Sets.newHashSet(useType));
    }
}
"#,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn method_refs_use_erased_raw_sam_descriptor() {
        let diags = check(
            r#"
import java.util.List;
import java.util.function.Function;

interface Bounded<T extends Number> { int take(T value); }
interface Nested<T> { int take(List<T> value); }
interface Inherited<T> extends Function<String, Integer> {}
class Example {
    static int number(Number n) { return 0; }
    static int integer(Integer n) { return 0; }
    static int list(List<String> xs) { return 0; }
    static int arrayList(java.util.ArrayList xs) { return 0; }
    Function bad = String::length;
    Function good = Object::toString;
    Function<String, Integer> parameterized = String::length;
    Bounded goodBound = Example::number;
    Bounded badBound = Example::integer;
    Nested goodNested = Example::list;
    Nested badNested = Example::arrayList;
    Inherited badInherited = String::length;
    Function badArray = String[]::new;
}
"#,
        );
        let errors: Vec<_> = diags
            .into_iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            errors,
            [
                "String::length",
                "Example::integer",
                "Example::arrayList",
                "String::length",
                "String[]::new"
            ]
        );
    }

    #[test]
    fn method_ref_overload_selects_compatible_varargs_over_incompatible_fixed() {
        let diags = check(
            r#"
//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /app/Main.java
package app;
import java.util.List;
import java.util.function.Function;
import java.util.function.Predicate;

interface Col<T, R> extends Function<T, R> {}
class FieldMeta {}
class Query<T> {
    Query<T> select(Predicate<FieldMeta> p) { return this; }
    Query<T> select(List<Col<T, ?>> cols) { return this; }
    Query<T> select(Col<T, ?>... cols) { return this; }
}
@lombok.Data
class Entity {
    private String code;
    private boolean flag;
}
class Main {
    void m(Query<Entity> q) {
        q.select(Entity::getCode);
        q.select(Entity::isFlag);
        q.select(Entity::getCode, Entity::isFlag);
    }
}
"#,
        );
        assert!(diags.is_empty(), "{diags:?}");

        // 真正不匹配的签名依然报错
        let bad = check(
            r#"
import java.util.function.Predicate;
class FieldMeta {}
class Query<T> {
    Query<T> select(Predicate<FieldMeta> p) { return this; }
}
class Entity { String getCode() { return ""; } }
class Main {
    void m(Query<Entity> q) { q.select(Entity::getCode); }
}
"#,
        );
        assert_eq!(
            bad,
            [(DiagnosticCode::TypeMismatch, "Entity::getCode".to_owned())],
            "{bad:?}"
        );
    }

    /// 方法引用里候选自己的类型参数、`Foo::new` 里原始类名的类型参数要推断（JLS 15.13.1），
    /// 出现在嵌套的类型实参里（`Collection<List<T>>`）时也不能当作不适用；`Foo<String>::new`
    /// 要代换写出的类型实参。
    #[test]
    fn method_ref_infers_type_params_nested_in_type_arguments() {
        let diags = check(
            r#"
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.Function;

interface Indexer<A, R> {
    R make(A index, int size);
}

class Group<T> {
    Group(Collection<List<T>> rows) {}
    <K> Group(Map<K, List<K>> index, int size) {}
}

class Main {
    static <T> List<T> flatten(Collection<List<T>> rows) { return null; }
    static String pick(Set<String> rows) { return null; }
    static <T> List<T> pick(Collection<List<T>> rows) { return null; }
    static <T> Integer nested(Collection<List<T>> rows) { return 0; }
    static String nested(List<List<String>> rows) { return ""; }

    <T> void m() {
        Function<Collection<List<String>>, Group<String>> raw = Group::new;
        Function<Collection<List<String>>, Group<String>> explicit = Group<String>::new;
        Function<Collection<List<T>>, Group<T>> generic = Group::new;
        Indexer<Map<String, List<String>>, Group<String>> own = Group::new;
        Function<Collection<List<String>>, List<String>> method = Main::flatten;
        Function<Collection<List<String>>, List<String>> overload = Main::pick;
        Function<List<List<String>>, String> declared = Main::nested;
    }
}
"#,
        );
        assert_eq!(without_unused(diags), [], "unexpected diagnostics");

        // 外层或嵌套的类型对不上、推出的类型参数前后矛盾或违反上界时依然报错
        let bad = check(
            r#"
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.Function;

interface Indexer<A, R> {
    R make(A index, int size);
}

class Group<T> {
    Group(Collection<List<T>> rows) {}
    <K> Group(Map<K, List<K>> index, int size) {}
}

class Main {
    static <T> List<T> flatten(Collection<List<T>> rows) { return null; }
    static <T extends Number> List<T> numbers(Collection<List<T>> rows) { return null; }

    void m() {
        Function<String, Group<String>> outer = Group::new;
        Function<Collection<Set<String>>, Group<String>> nested = Group::new;
        Indexer<Map<String, List<Integer>>, Group<String>> conflict = Group::new;
        Function<String, List<String>> method = Main::flatten;
        Function<Collection<Set<String>>, List<String>> nestedMethod = Main::flatten;
        Function<Collection<List<String>>, List<String>> bound = Main::numbers;
    }
}
"#,
        );
        assert_eq!(
            without_unused(bad),
            [
                (DiagnosticCode::TypeMismatch, "Group::new".to_owned()),
                (DiagnosticCode::TypeMismatch, "Group::new".to_owned()),
                (DiagnosticCode::TypeMismatch, "Group::new".to_owned()),
                (DiagnosticCode::TypeMismatch, "Main::flatten".to_owned()),
                (DiagnosticCode::TypeMismatch, "Main::flatten".to_owned()),
                (DiagnosticCode::TypeMismatch, "Main::numbers".to_owned()),
            ]
        );
    }

    #[test]
    fn nested_grouping_by_mapping_retargets_overloaded_method_ref() {
        let diags = check(&format!(
            r#"
{INFERENCE_STUBS}
class Collectors2 {{
    static <T, U, A, R> Collector<T, ?, R> mapping(
            Function<? super T, ? extends U> mapper,
            Collector<? super U, A, R> downstream) {{ return null; }}
}}
class PoA {{ String key() {{ return ""; }} }}
class PoB {{ String key() {{ return ""; }} }}
class BoOther {{}}
class BoA {{}}
class BoB {{}}
class PoOther {{}}
class Conv {{
    static final Conv INSTANCE = new Conv();
    BoOther toBO(PoOther po) {{ return null; }}
    BoA toBO(PoA po) {{ return null; }}
    BoB toBO(PoB po) {{ return null; }}
}}
class Main {{
    void m(Flow<PoA> fa, Flow<PoB> fb) {{
        Map<String, List<BoA>> a = fa.collect(Collectors.groupingBy(
                PoA::key,
                Collectors2.mapping(Conv.INSTANCE::toBO, Collectors.toList())
        ));
        Map<String, List<BoB>> b = fb.collect(Collectors.groupingBy(
                PoB::key,
                Collectors2.mapping(Conv.INSTANCE::toBO, Collectors.toList())
        ));
        Map<String, List<BoOther>> bad = fa.collect(Collectors.groupingBy(
                PoA::key,
                Collectors2.mapping(Conv.INSTANCE::toBO, Collectors.toList())
        ));
        System.out.println("" + a + b + bad);
    }}
}}
"#
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(mismatches.len(), 1, "{diags:?}");
    }

    #[test]
    fn functional_arg_result_is_only_a_lower_bound_of_the_type_variable() {
        let diags = check(
            r#"
import java.util.List;
import java.util.function.Function;
import java.util.function.Supplier;

interface Func1<P, R> { R call(P p); }
class Entity {
    String getName() { return ""; }
    Integer getAge() { return 1; }
    Long getId() { return 1L; }
}
class Chain<T> {
    <V> Chain<T> set(Function<T, V> field, V value) { return this; }
    <V> Chain<T> in(Function<T, V> field, List<V> values) { return this; }
}
class Main {
    static <P, R> void ignore(Func1<P, R>... funcs) {}
    static <V> V pick(Supplier<V> first, V second) { return second; }
    void m(Chain<Entity> c, List<Integer> ints) {
        c.set(Entity::getName, 2).set(Entity::getAge, "x").set(e -> e.getName(), 2);
        ignore(Entity::getAge, Entity::getName);
        ignore(Entity::getAge, Entity::getName, Entity::getId);
        Object o = pick(Entity::getName, 2);
        c.<Integer>set(Entity::getName, 2);
        c.in(Entity::getName, ints);
    }
}
"#,
        );
        let flagged: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            flagged,
            [
                (DiagnosticCode::TypeMismatch, "Entity::getName"),
                (DiagnosticCode::TypeMismatch, "Entity::getName"),
                (DiagnosticCode::TypeMismatch, "Entity::getName"),
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn raw_target_does_not_decide_a_functional_arg_type() {
        let diags = check(
            r#"
import java.util.function.Consumer;
import java.util.function.Supplier;

interface F<X> { X apply(X x); }
interface G extends F<String> {}
class Main {
    static <T extends Consumer<String>> T checked(T t) { return t; }
    static <T> T mix(Supplier<T> a, T b) { return b; }
    static G g() { return null; }
    static void hit(String x) {}
    @SuppressWarnings("rawtypes")
    Consumer c = checked(x -> { String s = x; });
    @SuppressWarnings("rawtypes")
    F a = mix(() -> g(), x -> { hit(x); return x; });
    @SuppressWarnings("rawtypes")
    Consumer bad = checked(x -> { Integer i = x; });
}
"#,
        );
        let flagged: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(flagged, [(DiagnosticCode::TypeMismatch, "x")], "{diags:?}");
    }

    #[test]
    fn method_ref_throws_bound_a_thrown_type_variable() {
        let diags = check(
            r#"
import java.io.IOException;

class SqlEx extends Exception {}
interface Thrower<E extends Exception> { void run() throws E; }
class Main {
    static <E extends Exception> void run2(Thrower<E> t, E e) throws E {}
    static void io() throws IOException {}
    static void quiet() {}
    static void widened() throws Exception {
        try {
            run2(Main::io, new SqlEx());
        } catch (IOException e) {
        }
        try {
            run2(() -> io(), new SqlEx());
        } catch (IOException e) {
        }
    }
    static void exact() {
        try {
            run2(Main::io, new IOException());
        } catch (SqlEx e) {
        } catch (IOException e) {
        }
        try {
            run2(Main::quiet, new IOException());
        } catch (IOException e) {
        }
    }
    static void unhandled() {
        run2(Main::io, new SqlEx());
    }
}
"#,
        );
        let flagged: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::UnhandledException | DiagnosticCode::ExceptionNeverThrown
                )
            })
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            flagged,
            [
                (DiagnosticCode::ExceptionNeverThrown, "SqlEx"),
                (DiagnosticCode::UnhandledException, "run2"),
            ],
            "{diags:?}"
        );
    }

    /// #580：菱形构造作泛型方法实参时是多态表达式（JLS §15.9），它的类型实参要和
    /// 外层调用的目标类型一起推断，不能先按构造器实参定死。`List.of` / `Map.of` /
    /// `Optional.of` / `Arrays.asList` 都不该报类型不匹配；`take(List.of(...))` 里
    /// 内层调用的形参类型同样是确定的目标类型。
    #[test]
    fn diamond_argument_is_inferred_with_the_call_target_type() {
        let diags = without_unused(check(
            r#"
import java.util.List;
import java.util.Map;
import java.util.Optional;

class Box<U> { Box(U u) {} }
class Maps { static <K, V> Map<K, V> of(K k, V v) { return null; } }
class Arrays2 { static <T> List<T> asList(T... a) { return null; } }

class Main {
    void f() {
        List<Box<Number>> a = List.of(new Box<>(1));
        Map<String, Box<Number>> b = Maps.of("k", new Box<>(1));
        Optional<Box<Number>> c = Optional.of(new Box<>(1));
        List<Box<Number>> d = Arrays2.asList(new Box<>(1));
        take(List.of(new Box<>(1)));
        List<Box<Number>> explicit = List.of(new Box<Number>(1));
        Box<Number> throughId = id(new Box<>(1));
    }
    void take(List<Box<Number>> l) {}
    static <T> T id(T t) { return t; }
}
"#,
        ));
        assert_eq!(diags, [(DiagnosticCode::Unchecked, "a".into())]);
    }

    /// #580：目标类型要求的类型实参和构造器实参冲突时仍要报告，不能靠目标类型把错误吞掉。
    #[test]
    fn diamond_argument_conflicting_with_the_call_target_is_reported() {
        let diags = without_unused(check(
            r#"
import java.util.List;
import java.util.Map;

class Box<U> { Box(U u) {} }
class Maps { static <K, V> Map<K, V> of(K k, V v) { return null; } }

class Main {
    void f() {
        List<Box<String>> a = List.of(new Box<>(1));
        Map<String, Box<String>> b = Maps.of("k", new Box<>(1));
        take(List.of(new Box<>("x")));
        takeBox(new Box<>("x"));
    }
    void take(List<Box<Number>> l) {}
    void takeBox(Box<Number> b) {}
}
"#,
        ));
        let mismatches: Vec<&str> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            mismatches,
            [
                "List.of(new Box<>(1))",
                "Maps.of(\"k\", new Box<>(1))",
                "take",
                "takeBox"
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn diamond_never_changes_the_constructed_outer_class() {
        let diags = without_unused(check(
            r#"
class Box<T> { Box(T value) {} }
class Main {
    static void number(Number n) {}
    static void array(String[] a) {}
    static void varargs(String... a) {}
    String make() { return new Box<>(1); }
    void f() {
        String bad = new Box<>(1);
        number(new Box<>(1));
        array(new Box<>(1));
        varargs((new Box<>(1)));
        Box<Number> good = new Box<>(1);
        Object object = new Box<>(1);
    }
}
"#,
        ));
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(
            errors,
            [
                DiagnosticCode::TypeMismatch,
                DiagnosticCode::TypeMismatch,
                DiagnosticCode::ArgumentMismatch,
                DiagnosticCode::ArgumentMismatch,
                DiagnosticCode::ArgumentMismatch,
            ],
            "{diags:?}"
        );
    }

    #[test]
    fn diamond_self_construction_checks_fixed_target_without_rebinding_caller_params() {
        let diags = without_unused(check(
            r#"
class Other {}
class Pair<A, B> {
    A first;
    B second;
    Pair(A a, B b) { first = a; second = b; }
    Pair<Other,A> badOther(B b, A a) { return new Pair<>(b,a); }
    Pair<Other,A> badField() { return new Pair<>(second,first); }
    Pair<String,A> badString(B b, A a) { return new Pair<>(b,a); }
    Pair<A,B> badSwap(A a,B b) { return new Pair<>(b,a); }
    static Pair<String,Integer> badFixed() { return new Pair<>(1,2); }
    Pair<B,A> good(B b,A a) { return new Pair<>(b,a); }
    Pair<Object,A> goodWide(B b,A a) { return new Pair<>(b,a); }
    Pair<? extends Object,A> wildcard(B b,A a) { return new Pair<>(b,a); }
    Pair<Number,Object> boxed() { return new Pair<>(1,2); }
    Pair<A,B> nulls() { return new Pair<>(null,null); }
    static Pair<String,Integer> goodFixed() { return new Pair<>("x",2); }
}
class Bounded<A extends Number, B extends A> {
    Bounded(A a,B b) {}
    Bounded<A,B> good(B b) { return new Bounded<>(b,b); }
}
class Overloaded<T> {
    Overloaded(T t) {}
    Overloaded(int t) {}
    Overloaded<String> good() { return new Overloaded<>(1); }
}
"#,
        ));
        let errors: Vec<_> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            errors,
            [
                "new Pair<>(b,a)",
                "new Pair<>(second,first)",
                "new Pair<>(b,a)",
                "new Pair<>(b,a)",
                "new Pair<>(1,2)"
            ],
            "{diags:?}"
        );
        assert_eq!(diags.len(), errors.len(), "{diags:?}");
    }

    /// #580：嵌套的菱形逐层和对应的目标类型一起推断；普通菱形赋值（含直接赋值和
    /// 写明类型实参的实参）保持原样。
    #[test]
    fn nested_and_plain_diamond_assignments() {
        let diags = without_unused(check(
            r#"
import java.util.List;

class Box<U> { Box(U u) {} }

class Main {
    void f() {
        List<Box<Box<Number>>> nested = List.of(new Box<>(new Box<>(1)));
        Box<Box<Number>> nestedPlain = new Box<>(new Box<>(1));
        List<Box<Number>> plain = new java.util.ArrayList<>();
        Box<Number> plainBox = new Box<>(1);
    }
}
"#,
        ));
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// A diamond constructor call is a poly expression (JLS §15.9): as an argument of a
    /// generic method it constrains the method's type variable like any other argument
    /// (`Adapter<Boolean> <: Iterable<T>` gives `T = Boolean`). When the call has no other
    /// constraint on that variable (`Object o = first(new Adapter<>(list))`), the argument
    /// decides it and nothing is reported.
    #[test]
    fn diamond_argument_constrains_an_otherwise_free_type_variable() {
        let diags = without_unused(check(
            r#"
import java.util.List;

class Adapter<E> implements java.lang.Iterable<E> {
    private final Iterable<E> source;
    Adapter(Iterable<E> source) { this.source = source; }
    public java.util.Iterator<E> iterator() { return source.iterator(); }
}

class Main {
    static <T> T first(Iterable<T> it) { return null; }

    void f() {
        List<Boolean> list = new java.util.ArrayList<>();
        Object a = first(new Adapter<>(list));
        Object b = first(new Adapter<>(List.of(1)));
        Iterable<CharSequence> chars = new Adapter<>(List.of("x"));
        Object c = first(new Adapter<>(chars));
        Object d = first(new java.util.ArrayList<>(list));
        Adapter<Boolean> typed = new Adapter<>(list);
        Object e = first(typed);
    }
}
"#,
        ));
        assert!(diags.is_empty(), "{diags:?}");
    }

    /// The diamond argument still has to fit the parameter type it is checked against:
    /// a target type the diamond's own type does not satisfy is reported as before.
    #[test]
    fn diamond_argument_still_checked_against_the_call_target() {
        let diags = without_unused(check(
            r#"
import java.util.List;

class Adapter2<E> implements java.lang.Iterable<E> {
    private final Iterable<E> source;
    Adapter2(Iterable<E> source) { this.source = source; }
    public java.util.Iterator<E> iterator() { return source.iterator(); }
}

class Main2 {
    static <T> T first(Iterable<T> it) { return null; }

    void f() {
        List<Boolean> list = new java.util.ArrayList<>();
        String bad = first(new Adapter2<>(list));
        List<Boolean> notABoolean = List.of(new Adapter2<>(list));
    }
}
"#,
        ));
        let mismatches: Vec<(DiagnosticCode, &str)> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .map(|(code, text)| (*code, text.as_str()))
            .collect();
        assert_eq!(
            mismatches,
            [
                (DiagnosticCode::TypeMismatch, "first(new Adapter2<>(list))"),
                (
                    DiagnosticCode::TypeMismatch,
                    "List.of(new Adapter2<>(list))"
                ),
            ],
            "{diags:?}"
        );
    }

    /// A method-reference classifier (`Object::toString`) gives `groupingBy` no lower bound
    /// for its element type, so the standalone inference fixes `T = Object` and the outer
    /// call's target type is never consulted (javac infers both together per JLS 18.5.2 and
    /// gets `T = Integer` from the target). The poly argument must be re-inferred against
    /// the formal; none of the three shapes (one argument, with a downstream collector, a
    /// nested `List<T>` result) reports a false type-mismatch any more.
    #[test]
    fn collector_arguments_with_method_reference_classifiers_retarget_to_the_outer_target() {
        let diags = check(
            r#"
//- /Main.java
import java.util.*;
import java.util.function.*;

interface Collector<T, A, R> {}
interface Stream<T> {
    <R, A> R collect(Collector<? super T, A, R> collector);
}

class Collectors {
    static <T, K> Collector<T, ?, Map<K, List<T>>> groupingBy(
            Function<? super T, ? extends K> classifier) { return null; }
    static <T, K, A, D> Collector<T, ?, Map<K, D>> groupingBy(
            Function<? super T, ? extends K> classifier, Collector<? super T, A, D> downstream) {
        return null; }
    static <T> Collector<T, ?, List<T>> toList() { return null; }
    static Collector<CharSequence, ?, String> joining(CharSequence delimiter) { return null; }
}

class Boxes {
    static Stream<Integer> ints() { return null; }
}

class Main {
    Map<String, List<Integer>> ok1() {
        return Boxes.ints().collect(Collectors.groupingBy(Object::toString));
    }
    Map<String, List<Integer>> ok2() {
        return Boxes.ints().collect(Collectors.groupingBy(Object::toString, Collectors.toList()));
    }
    Map<Integer, List<Integer>> ok3() {
        return Boxes.ints().collect(Collectors.groupingBy(Object::hashCode, Collectors.toList()));
    }
    Map<String, List<String>> bad() {
        return Boxes.ints().collect(Collectors.groupingBy(Object::toString, Collectors.joining(",")));
    }
    // `String::length` is not valid for `Integer` elements (`length` cannot be called on
    // an `Integer`): the re-inference must not "fix" it, the type mismatch stays reported
    Map<Integer, List<Integer>> badReceiver() {
        return Boxes.ints().collect(Collectors.groupingBy(String::length));
    }
    void run() {
        System.out.println(ok1() + " " + ok2() + " " + ok3() + " " + bad() + " " + badReceiver());
    }
}
"#,
        );
        let bad: Vec<&(DiagnosticCode, String)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .collect();
        assert_eq!(bad.len(), 2, "{diags:?}");
        assert!(
            bad.iter()
                .all(|(code, text)| *code == DiagnosticCode::ArgumentMismatch && text == "collect"),
            "{diags:?}"
        );
    }
    /// A generic method invocation argument whose own type variable is pinned by its own
    /// arguments (`newListWith(-1)` gives `E = Integer`) still must not pin the outer call's
    /// type parameter: it is a poly expression and javac infers it together with the call
    /// (JLS 18.5.1), so `E` takes the value the outer bound requires (`Object` when another
    /// argument forced `T = Object`). The first pass pinned `R = List<Integer>` and reported
    /// a false argument-mismatch. Real shapes that must adapt: a varargs factory argument
    /// next to an `Object[]` array, and a poly argument of `into(R)` on a receiver whose own
    /// type parameter stays free. Shapes javac rejects must stay reported: an argument whose
    /// type is written out (`new ArrayList<Integer>()`), an inner call whose type parameter
    /// cannot take the required value (`E extends Number` vs `Object`), and an expected type
    /// that pins `R` to a type no solution satisfies.
    #[test]
    fn inapplicable_call_adapts_a_generic_invocation_argument_to_the_formal_bound() {
        let diags = check(
            r#"
//- /Main.java
import java.util.Collection;
import java.util.List;
import java.util.ArrayList;

class Arrays2 {
    static <T> List<T> asList(T... xs) { return null; }
    static <E extends Number> List<E> nums(E... es) { return null; }
}

class Lists2 {
    static <E> List<E> with(E... es) { return null; }
}

interface Repo<T> {
    <R extends Collection<T>> R into(R target);
}

final class EmptyRepo<T> implements Repo<T> {
    private EmptyRepo() { }
    static <T> Repo<T> getInstance() { return null; }
    public <R extends Collection<T>> R into(R target) { return target; }
}

class Drop {
    static <T, R extends Collection<T>> R drop(T[] array, int count, R target) { return target; }
}

class Main {
    static Object[] objs() { return null; }
    Object ok1() {
        Integer[] ints = { 1 };
        return Drop.drop(ints, 5, Lists2.with(-1));
    }
    Object ok2() {
        return Drop.drop(objs(), 5, Lists2.with(-1));
    }
    Object ok3() {
        return EmptyRepo.getInstance().into(Lists2.with(-1));
    }
    Object bad1() {
        return Drop.drop(objs(), 5, new ArrayList<Integer>());
    }
    Object bad2() {
        return Drop.drop(objs(), 5, Arrays2.nums(1));
    }
    List<Integer> bad3() {
        return Drop.drop(objs(), 5, Lists2.with(-1));
    }
    void run() {
        System.out.println("" + ok1() + ok2() + ok3() + bad1() + bad2() + bad3());
    }
}
"#,
        );
        let bad: Vec<&(DiagnosticCode, String)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .collect();
        assert_eq!(bad.len(), 3, "{diags:?}");
        assert!(
            bad.iter().all(|(_, text)| text.contains("drop")),
            "{diags:?}"
        );
    }
    /// A protected member accessed from inside an anonymous class body written with a
    /// diamond is accepted by javac exactly when the anonymous class subclasses the
    /// member's declaring class (JLS 6.6.2, the implicit-this and super forms). The superclass
    /// of a qualified creation is unknown — the report cannot be concluded. Real shapes
    /// from kafka-clients: `ConsumerRecords` and `AbstractRecords` return `new
    /// AbstractIterator<>() { ... return allDone(); }` across packages. A written-out
    /// receiver (`other.allDone()`) pins the receiver rule and keeps its report, as does a
    /// package-private member (the package comparison does not need the superclass), and
    /// an anonymous class with written type arguments is registered and keeps working.
    #[test]
    fn protected_access_inside_an_unregistered_anonymous_class_is_not_reported() {
        let diags = check(
            r#"
//- /app/Main.java
package app;

import base.Base;

class Main {
    java.util.Iterator<String> ok1() {
        return new Base<>() {
            @Override
            protected String makeNext() {
                return allDone();
            }
        };
    }
    java.util.Iterator<String> ok2() {
        return new Base<>() {
            @Override
            protected String makeNext() {
                return super.allDone();
            }
        };
    }
    java.util.Iterator<String> ok3() {
        return new Base<>() {
            @Override
            protected String makeNext() {
                Class<base.Base.Sub> c = base.Base.Sub.class;
                return c.getSimpleName();
            }
        };
    }
    java.util.Iterator<String> ok4() {
        return new Base<String>() {
            @Override
            protected String makeNext() {
                return allDone();
            }
        };
    }
    java.util.Iterator<String> bad1() {
        return new Base<>() {
            @Override
            protected String makeNext() {
                Base other = null;
                return other.allDone();
            }
        };
    }
    java.util.Iterator<String> bad2() {
        return new Base<>() {
            @Override
            protected String makeNext() {
                helper();
                return null;
            }
        };
    }
}

//- /base/Base.java
package base;

import java.util.Iterator;

public abstract class Base<T> implements Iterator<T> {
    public T next() { return makeNext(); }
    protected abstract T makeNext();
    protected T allDone() { return null; }
    void helper() { }
    protected static class Sub { }
    public boolean hasNext() { return true; }
}
"#,
        );
        let inaccessible: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .collect();
        assert_eq!(inaccessible.len(), 1, "{diags:?}");
        assert!(inaccessible[0].1.contains("allDone"), "{diags:?}");
    }
    /// A protected STATIC member is decided by the enclosing class alone — JLS 6.6.2's
    /// receiver rule covers instance fields and methods only, so from a subclass body any
    /// qualifier works (`Base.CONST`, a subclass's name, a plain simple name). An anonymous
    /// class body is such a subclass body, including through a local class declared inside
    /// it. A qualified anonymous class is not registered by the lowering, so
    /// its superclass is unknown to `enclosing_classes`; the superclass is the written
    /// creation type, and the anonymous is a subclass of it — the subclass clause of the
    /// protected check uses it. The anonymous's own package is the enclosing class's
    /// package (`from`), so the same-package clause must NOT be satisfied through the
    /// superclass: an unrelated protected static member of another class in the
    /// superclass's package keeps its report. Written type arguments register the class
    /// and keep working.
    #[test]
    fn protected_static_access_inside_an_unregistered_anonymous_class_is_concluded() {
        let diags = check(
            r#"
//- /app/Main.java
package app;

import base.Base;
import base.Foreign;

class Sub extends Base<String> { }

class Main {
    Base<String> ok1() {
        return new Base<>() {
            @Override
            public String toString() { return "" + Base.CONST + Sub.CONST; }
        };
    }
    Base<String> ok2() {
        return new Base<>() {
            @Override
            public String toString() {
                class Local {
                    int x = Base.CONST;
                }
                return "" + new Local().x;
            }
        };
    }
    Base<String> ok3() {
        return new Base<String>() {
            @Override
            public String toString() { return "" + Base.CONST; }
        };
    }
    int bad1() { return Base.CONST; }
    int bad2() { return Foreign.SECRET; }
    Base<String> bad3() {
        return new Base<>() {
            @Override
            public String toString() { return "" + Foreign.SECRET; }
        };
    }
}

//- /base/Base.java
package base;

public class Base<T> {
    protected static int CONST = 1;
}

//- /base/Foreign.java
package base;

public class Foreign {
    protected static int SECRET = 2;
}
"#,
        );
        let inaccessible: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InaccessibleMember)
            .collect();
        assert_eq!(inaccessible.len(), 3, "{diags:?}");
        assert!(
            inaccessible
                .iter()
                .all(|(_, text)| text.contains("CONST") || text.contains("SECRET")),
            "{diags:?}"
        );
    }

    /// A poly-expression wrapper around the argument must not stop the adaptation:
    /// parentheses are transparent (`(with(-1))` is a poly expression exactly when its
    /// operand is), and a reference conditional in an invocation context is itself a poly
    /// expression whose every reference operand is typed against the target (JLS 15.25) —
    /// so `flag ? with(-1) : null` and `flag ? with(-1) : with(-2)` adapt their operands
    /// like the bare call does. The first pass pinned the operand's type variable
    /// standalone (`E = Integer` from `-1`) and reported a false argument-mismatch on
    /// code javac compiles. Shapes javac rejects must stay reported: a conditional whose
    /// arm cannot take the target's value (`E extends Number` vs `Object`) and one whose
    /// arm is a `new` expression that fixes the conditional's own inference.
    #[test]
    fn inapplicable_call_adapts_poly_expression_wrappers_around_the_argument() {
        let diags = check(
            r#"
//- /Main.java
import java.util.Collection;
import java.util.List;

class Drop {
    static <T, R extends Collection<T>> R drop(T[] array, int count, R target) { return target; }
}

class Lists {
    static <E> List<E> with(E... es) { return null; }
}

class Nums {
    static <E extends Number> List<E> nums(E... es) { return null; }
}

class Main {
    static Object[] objs() { return null; }
    Object ok1() {
        return Drop.drop(objs(), 5, (Lists.with(-1)));
    }
    Object ok2() {
        return Drop.drop(objs(), 5, ((Lists.with(-1))));
    }
    Object ok3(boolean flag) {
        return Drop.drop(objs(), 5, flag ? Lists.with(-1) : null);
    }
    Object ok4(boolean flag) {
        return Drop.drop(objs(), 5, flag ? Lists.with(-1) : Lists.with(-2));
    }
    Object bad1(boolean flag) {
        return Drop.drop(objs(), 5, flag ? Lists.with(-1) : Nums.nums(1));
    }
    Object bad2(boolean flag) {
        return Drop.drop(objs(), 5, flag ? Lists.with(-1) : new java.util.ArrayList<Integer>());
    }
    void run() {
        System.out.println("" + ok1() + ok2() + ok3(true) + ok4(false) + bad1(true) + bad2(true));
    }
}
"#,
        );
        let bad: Vec<&(DiagnosticCode, String)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .collect();
        assert_eq!(bad.len(), 2, "{diags:?}");
        assert!(
            bad.iter().all(|(_, text)| text.contains("drop")),
            "{diags:?}"
        );
    }
    /// The poly-expression wrappers extend to switch expressions (JLS 15.28) and nested
    /// conditionals: javac types every result expression of a switch argument and every
    /// reference arm of a conditional argument against the target, so their generic
    /// invocations join the enclosing call's inference like the bare and flat-wrapper
    /// shapes do. The first pass pinned the operand standalone (`E = Integer` from `-1`)
    /// and reported a false argument-mismatch on code javac compiles. Shapes javac
    /// rejects keep their report: a switch whose rule provides neither a value nor a
    /// throw (an empty rule body, a switch without any result expression), a rule body
    /// with an anonymous class, and a conditional arm that fixes the inference.
    #[test]
    fn inapplicable_call_adapts_switch_and_nested_conditional_arguments() {
        let diags = check(
            r#"
//- /Main.java
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;

class Drop {
    static <T, R extends Collection<T>> R drop(T[] array, int count, R target) { return target; }
}

class Lists {
    static <E> List<E> with(E... es) { return null; }
}

class Main {
    static Object[] objs() { return null; }
    static int sel() { return 1; }
    static Object any() { return null; }
    Object switchArrow() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> Lists.with(-1); default -> null; });
    }
    Object switchOfArms() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> List.of(1); default -> List.of(2); });
    }
    Object switchParenthesized() {
        return Drop.drop(objs(), 5, (switch (sel()) { case 1 -> List.of(1); default -> null; }));
    }
    Object switchYield() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1: yield Lists.with(-1); default: yield null; });
    }
    Object switchSharedLabels() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1: case 2: yield Lists.with(-1); default: yield null; });
    }
    Object switchThrowArm() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> Lists.with(-1); default -> throw new RuntimeException(); });
    }
    Object switchPatternLabel(Object o) {
        return Drop.drop(objs(), 5, switch (o) { case Integer i -> Lists.with(-1); default -> null; });
    }
    Object switchGuardedLabel(Object o) {
        return Drop.drop(objs(), 5, switch (o) { case Integer i when i > 0 -> Lists.with(-1); default -> null; });
    }
    Object switchNestedConditionalArm(boolean flag) {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> (flag ? Lists.with(-1) : null); default -> null; });
    }
    Object nestedConditional(boolean a, boolean b) {
        return Drop.drop(objs(), 5, a ? (b ? Lists.with(-1) : Lists.with(-2)) : null);
    }
    Object instanceofPatternConditional(Object o) {
        return Drop.drop(objs(), 5, o instanceof String s ? Lists.with(-1) : null);
    }
    Object badEmptyRuleArm() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> Lists.with(-1); default -> { } });
    }
    Object badClassBodyArm() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> Lists.with(-1); default -> new ArrayList<Integer>() { }; });
    }
    Object badAllThrow() {
        return Drop.drop(objs(), 5, switch (sel()) { case 1 -> throw new RuntimeException(); default -> throw new RuntimeException(); });
    }
    void run() {
        System.out.println(
            "" + switchArrow() + switchOfArms() + switchParenthesized() + switchYield()
                + switchSharedLabels() + switchThrowArm() + switchPatternLabel(any())
                + switchGuardedLabel(any()) + switchNestedConditionalArm(true)
                + nestedConditional(true, false) + instanceofPatternConditional(any())
                + badEmptyRuleArm() + badClassBodyArm() + badAllThrow()
        );
    }
}
"#,
        );
        let bad: Vec<&(DiagnosticCode, String)> = diags
            .iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    DiagnosticCode::TypeMismatch | DiagnosticCode::ArgumentMismatch
                )
            })
            .collect();
        // only the arm with a class body; the erroneous switches are reported on their own
        assert_eq!(bad.len(), 1, "{diags:?}");
        assert!(
            bad.iter().all(|(_, text)| text.contains("drop")),
            "{diags:?}"
        );
        let invalid_switch: Vec<&(DiagnosticCode, String)> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InvalidSwitch)
            .collect();
        assert_eq!(invalid_switch.len(), 2, "{diags:?}");
    }
    /// A constructor reference pins the enclosing call's own inference variables from
    /// its candidates: `new Flat<>(Blank::new)` against a formal `Fn<X, Sc<Y>>` makes
    /// `X = String` (the `Blank(String)` constructor is the only candidate the function
    /// type's parameter list can take). Comparing the reference against the still
    /// unbound `X` reported a false "constructor parameters do not match the functional
    /// interface" on code javac compiles (real shape: cactoos `Capitalized` with
    /// `new org.cactoos.func.Flattened<>(IsBlank::new)`). A reference no candidate can
    /// take is still reported.
    #[test]
    fn constructor_ref_constrains_the_target_inference() {
        let diags = check(
            r#"
//- /Main.java
interface Fn<X, Y> {
    Y apply(X x) throws Exception;
}

interface Sc<T> {
    T value() throws Exception;
}

class Blank implements Sc<Boolean> {
    Blank(String s) { }
    public Boolean value() { return false; }
}

class Two {
    Two(int a, int b) { }
}

class Flat<X, Y> {
    Flat(Fn<X, Sc<Y>> sclr) { }
}

class Main {
    void run() {
        Object ok = new Flat<>(Blank::new);
        Object bad = new Flat<>(Two::new);
        System.out.println(ok);
        System.out.println(bad);
    }
}
"#,
        );
        let mismatches: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::TypeMismatch)
            .collect();
        assert_eq!(mismatches.len(), 1, "{diags:?}");
        assert!(mismatches[0].1.contains("Two::new"), "{diags:?}");
    }

    /// A `this(...)` edge whose overload choice is a guess must not become a constructor
    /// cycle: when every argument is a value-compatible block lambda its result type is
    /// unknown at resolution time, so several constructors pass applicability (any
    /// functional-interface parameter "fits") and the pick falls back to declaration
    /// order — which is the enclosing constructor itself for a first-declared one, and
    /// that self-edge was reported as a false recursive constructor invocation (real
    /// shapes from cactoos: `LengthOf`, `CallableOf`, `InputOf`, `PropertiesOf`,
    /// `Synced`). javac resolves a different constructor there (`LengthLike` to the
    /// private `Scalar<Long>` one, `CallableLike` past `Runnable` to `Callable<T>`);
    /// a cycle over certainly-resolved edges still fires (`Genuine`, javac reports it
    /// on the last-declared constructor of the ring too).
    #[test]
    fn constructor_cycle_needs_a_certain_resolution() {
        let diags = check(
            r#"
//- /Main.java
import java.util.Iterator;

interface Scalar<T> {
    T value() throws Exception;
}

interface Func<T> {
    T call() throws Exception;
}

class LengthLike {
    private final Scalar<Long> number;
    LengthLike(Iterable<?> items) {
        this(() -> {
            long size = 0L;
            for (Iterator<?> it = items.iterator(); it.hasNext(); ) {
                it.next();
                ++size;
            }
            return size;
        });
    }
    private LengthLike(Scalar<Long> number) { this.number = number; }
}

class CallableLike<T> {
    private final Func<T> callable;
    CallableLike(Scalar<?> scalar) {
        this(() -> {
            scalar.toString();
        });
    }
    CallableLike(Runnable runnable) {
        this(() -> {
            runnable.run();
            return null;
        });
    }
    CallableLike(Func<T> clbl) { this.callable = clbl; }
}

/// `Synced`'s first constructor: the diamond-creation argument's standalone type
/// (`OfX<Entry<X, Y>>`) fits no candidate, resolution falls back to the first
/// arity-fitting one — the enclosing constructor itself. javac resolves the
/// `Iterable` constructor through capture.
class OfX<T> implements Iterable<T> {
    OfX(Iterable<T> src) { }
    @SafeVarargs
    OfX(T... items) { }
    public java.util.Iterator<T> iterator() { return java.util.List.<T>of().iterator(); }
}

class SyncedLike<X, Y> {
    @SafeVarargs
    SyncedLike(java.util.Map.Entry<X, Y>... list) {
        this(new OfX<>(list));
    }
    SyncedLike(java.util.Map<X, Y> map) { }
    SyncedLike(Iterable<java.util.Map.Entry<? extends X, ? extends Y>> entries) { }
}

class Genuine {
    Genuine() { this(1); }
    Genuine(int x) { this(); }
}

class Main {
    void run() {
        Object o = new Object[] { new LengthLike(java.util.List.of(1)),
            new CallableLike<String>(null), new Genuine(),
            new SyncedLike<Integer, String>(java.util.Map.entry(1, "a")) };
        System.out.println(o);
    }
}
"#,
        );
        let cycles: Vec<_> = diags
            .iter()
            .filter(|(code, _)| *code == DiagnosticCode::InfiniteRecursion)
            .collect();
        assert_eq!(cycles.len(), 1, "{diags:?}");
        assert_eq!(cycles[0].1, "this", "{diags:?}");
    }
}
