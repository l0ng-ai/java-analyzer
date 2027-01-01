//! Spring Bean 注入。
//!
//! Bean 定义：工作区里带 `@Component` / `@Service` / `@Repository` / `@Controller` /
//! `@RestController` / `@Configuration` 等注解（或带着被这些注解标注过的自定义注解）的类，
//! `@FeignClient` / `@Mapper` 接口和 Spring Data 仓库接口，以及 `@Bean` 方法。
//!
//! 注入点：带 `@Autowired` / `@Inject` / `@Resource` 的字段，带 `@Autowired` / `@Inject` 的方法
//! （setter 等）的形参，Bean 类的构造器形参（唯一的构造器，或带 `@Autowired` 的那个；没有写
//! 构造器时 Lombok `@RequiredArgsConstructor` / `@AllArgsConstructor` 生成的构造器对应的字段），
//! 以及 `@Bean` 方法的形参。
//!
//! 先按类型找（泛型实参也比较），再按 `@Qualifier` / `@Named`、`@Resource(name = ...)`、
//! `@Primary` 和字段 / 形参名收窄；`List<Foo>`、`Set<Foo>`、`Map<String, Foo>`、`Foo[]` 收到全部
//! 候选。只看工作区里的定义：依赖库里自动配置的 Bean 看不到，所以这里不产生诊断。

mod profiles;

use std::{collections::HashMap, sync::Arc};

use base_db::{workspace, Db, FileId, FileKind, ModuleId, Place, SourceFile, WindowGroup};
use hir::{
    class_data, lower_type, lower_type_ref, source_map, ClassId, Definition, MethodId, Semantics,
    Ty, TypeRef, TypeScope,
};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    endpoints::{annotations, attribute_strings, literal_concat},
    navigation::{to_nav, NavFile, NavigationTarget},
};

/// 让类成为 Bean 的注解（简单名）。工作区里被它们标注的注解也算（见 [`stereotypes`]）。
const STEREOTYPES: &[&str] = &[
    "Component",
    "Service",
    "Repository",
    "Controller",
    "RestController",
    "Configuration",
    "ControllerAdvice",
    "RestControllerAdvice",
    "SpringBootApplication",
    "SpringBootConfiguration",
    "TestConfiguration",
    "Named",
];

/// `value` 就是 Bean 名的注解。
const NAMING: &[&str] = &[
    "Component",
    "Service",
    "Repository",
    "Controller",
    "RestController",
    "Configuration",
    "Named",
];

/// 让接口成为 Bean 的注解（实现由框架生成）。
const INTERFACE_BEANS: &[&str] = &[
    "FeignClient",
    "Mapper",
    "Repository",
    "RepositoryDefinition",
];

/// 字段上表示注入的注解。
const FIELD_INJECT: &[&str] = &["Autowired", "Inject", "Resource"];

/// 构造器 / 方法上表示注入的注解。
const METHOD_INJECT: &[&str] = &["Autowired", "Inject"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Bean {
    /// 类或 `@Bean` 方法
    def: Definition,
    file_id: FileId,
    /// 类名或方法名的范围
    focus_range: TextRange,
    /// Bean 名和别名（第一个是 Bean 名）
    names: Vec<SmolStr>,
    /// `@Qualifier` 的值
    qualifiers: Vec<SmolStr>,
    custom_qualifiers: Vec<CustomQualifier>,
    primary: bool,
    /// 类本身，或 `@Bean` 方法的返回类型
    ty: Ty,
    module: Option<ModuleId>,
    test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InjectionPoint {
    file_id: FileId,
    /// 字段名或形参名的范围
    name_range: TextRange,
    name: SmolStr,
    /// 声明的类型
    ty: Ty,
    /// `@Qualifier("x")` / `@Named("x")`
    qualifier: Option<SmolStr>,
    custom_qualifiers: Vec<CustomQualifier>,
    /// `@Resource`：先按名字找
    by_name: bool,
    /// `@Resource(name = "x")`
    resource_name: Option<SmolStr>,
    /// 注入点所在的类
    owner: ClassId,
    /// 构造器把注入的形参赋给的字段（`this.repo = repo`）：跳转和悬停时当作注入点，
    /// 查找 Bean 的引用时只列形参
    derived: bool,
    module: Option<ModuleId>,
    test: bool,
}

/// 文件所在的模块，以及是不是测试代码。
pub(crate) fn location(db: &dyn Db, file_id: FileId) -> (Option<ModuleId>, bool) {
    match workspace(db).files(db).get(file_id).map(|entry| entry.kind) {
        Some(FileKind::Workspace { module, root }) => (module, root.is_test()),
        _ => (None, false),
    }
}

fn has_annotation_text(text: &str, names: &[SmolStr]) -> bool {
    text.match_indices('@').any(|(i, _)| {
        let rest = &text[i + 1..];
        names.iter().any(|name| rest.starts_with(name.as_str()))
    })
}

/// 类名对应的默认 Bean 名：首字母小写；前两个字母都是大写时不变（`URLParser`）。
fn decapitalize(name: &str) -> SmolStr {
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a.is_uppercase() && b.is_uppercase() => SmolStr::new(name),
        (Some(a), _) => SmolStr::new(format!("{}{}", a.to_lowercase(), &name[a.len_utf8()..])),
        _ => SmolStr::new(name),
    }
}

fn has_modifier(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|m| m.has(kind))
}

/// 注解里单个字符串属性（或不带名字的唯一实参）的值。值必须整个是字符串字面量或字面量
/// 拼接：拼上常量或数字的（`@Qualifier("async" + 1)`）只能拿到其中一部分字面量，按那一部
/// 分匹配会比真实值宽，这时当作没有这个属性。
fn first_string(annotation: &ast::Annotation, keys: &[&str]) -> Option<SmolStr> {
    let args: Vec<ast::AnnotationArg> = annotation.arg_list()?.args().collect();
    let mut expr = if args.iter().all(|arg| arg.name_ref().is_none()) {
        if !keys.contains(&"value") {
            return None;
        }
        let [arg] = args.as_slice() else {
            return None;
        };
        arg.value_expr()?
    } else {
        args.iter()
            .find(|arg| {
                arg.name_ref()
                    .is_some_and(|name| keys.contains(&name.text().as_str()))
            })?
            .value_expr()?
    };
    while let ast::Expr::ParenExpr(paren) = &expr {
        expr = paren.expr()?;
    }
    // 单个字面量仍按源码匹配转义；拼接时才需要排除可能跨片段的转义。
    if let ast::Expr::Literal(literal) = &expr {
        let token = literal.token()?;
        let inner = token.text().strip_prefix('"')?.strip_suffix('"')?;
        return (!inner.is_empty()).then(|| SmolStr::from(inner));
    }
    literal_concat(&expr)
        .filter(|s| !s.is_empty())
        .map(SmolStr::from)
}

fn find<'a>(list: &'a [(String, ast::Annotation)], names: &[&str]) -> Option<&'a ast::Annotation> {
    list.iter()
        .find(|(name, _)| names.contains(&name.as_str()))
        .map(|(_, a)| a)
}

/// 文件里的注解类型：名字和它身上注解的简单名。
#[salsa::tracked(returns(clone))]
fn file_annotation_types(db: &dyn Db, file: SourceFile) -> Arc<Vec<(SmolStr, Vec<SmolStr>)>> {
    let text: &str = file.declared(db);
    if !text.contains("@interface") {
        return Arc::new(Vec::new());
    }
    let root = base_db::parse_declared(db, file).syntax_node();
    Arc::new(
        root.descendants()
            .filter(|n| n.kind() == SyntaxKind::ANNOTATION_TYPE_DECL)
            .filter_map(ast::TypeDecl::cast)
            .filter_map(|decl| {
                let names = annotations(decl.syntax())
                    .into_iter()
                    .map(|(name, _)| SmolStr::new(name))
                    .collect();
                Some((decl.name()?.text(), names))
            })
            .collect(),
    )
}

/// `seeds`，加上 `group` 里（直接或间接）被它们标注的注解（都是简单名）。
pub(crate) fn composed_annotations(
    db: &dyn Db,
    group: WindowGroup,
    seeds: &[&str],
) -> Vec<SmolStr> {
    let mut res: Vec<SmolStr> = seeds.iter().map(SmolStr::new).collect();
    let mut decls = Vec::new();
    for (_, found) in crate::chunks::by_chunk(db, group, annotation_types_chunk) {
        decls.extend(found.iter().cloned());
    }
    loop {
        let before = res.len();
        for (name, marks) in &decls {
            if !res.contains(name) && marks.iter().any(|m| res.contains(m)) {
                res.push(name.clone());
            }
        }
        if res.len() == before {
            break;
        }
    }
    res
}

/// Source annotation names that may be qualifiers. This is only a cheap
/// syntax prefilter; exact Java identity and runtime meta-annotations are
/// checked in the semantic stage, never by simple name alone.
#[salsa::tracked(returns(clone))]
fn custom_qualifier_names(db: &dyn Db, _ws: base_db::Workspace, place: Place) -> Arc<Vec<SmolStr>> {
    // As in [`stereotypes`]
    base_db::rely_on_edited_sources(db);
    custom_qualifier_names_in(db, workspace(db), WindowGroup::of(db, &place))
}

#[salsa::tracked(returns(clone))]
fn custom_qualifier_names_in(
    db: &dyn Db,
    _ws: base_db::Workspace,
    group: WindowGroup,
) -> Arc<Vec<SmolStr>> {
    base_db::rely_on_edited_sources(db);
    let mut names = composed_annotations(db, group, &["Qualifier"]);
    names.retain(|name| name != "Qualifier");
    Arc::new(names)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QualifierValue {
    String(SmolStr),
    Boolean(bool),
    Int(i32),
    Enum(hir::FieldId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualifierValueKind {
    String,
    Boolean,
    Int,
    Enum(ClassId),
}

impl QualifierValue {
    fn kind(&self) -> QualifierValueKind {
        match self {
            Self::String(_) => QualifierValueKind::String,
            Self::Boolean(_) => QualifierValueKind::Boolean,
            Self::Int(_) => QualifierValueKind::Int,
            Self::Enum(field) => QualifierValueKind::Enum(field.class),
        }
    }
}

/// Unresolved or unsupported attributes remain unknown rather than matching
/// a partial spelling. This keeps custom constraints conservative.
fn qualifier_value(expr: &ast::Expr) -> Option<QualifierValue> {
    if let Some(value) = literal_concat(expr) {
        return Some(QualifierValue::String(value.into()));
    }
    match expr {
        ast::Expr::ParenExpr(paren) => qualifier_value(&paren.expr()?),
        ast::Expr::Literal(literal) => {
            let token = literal.token()?;
            match token.kind() {
                SyntaxKind::TRUE_KW => Some(QualifierValue::Boolean(true)),
                SyntaxKind::FALSE_KW => Some(QualifierValue::Boolean(false)),
                SyntaxKind::INT_LITERAL => {
                    let text = token.text();
                    // Only canonical decimal int literals: octal, hexadecimal,
                    // unary operators and constants are not guessed.
                    let value = text.parse::<i32>().ok()?;
                    (value.to_string() == text).then_some(QualifierValue::Int(value))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Preserve enum candidate ranges in the syntax-only cache. Only the
/// semantic pass can establish that a reference denotes an enum constant of
/// the annotation element's declared enum type.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QualifierSyntaxValue {
    Literal(QualifierValue),
    EnumReference(TextRange),
}

fn qualifier_syntax_value(expr: &ast::Expr) -> Option<QualifierSyntaxValue> {
    if let Some(value) = qualifier_value(expr) {
        return Some(QualifierSyntaxValue::Literal(value));
    }
    matches!(expr, ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_))
        .then(|| QualifierSyntaxValue::EnumReference(expr.syntax().text_range()))
}

/// A wildcard import's missing field is meaningful only with complete member
/// metadata. Keep this proof local to the new Spring path: uncertain source
/// Lombok members, unresolved supertypes, cycles, duplicate declarations and
/// excessive hierarchies are not reasons to narrow a bean candidate.
fn known_qualifier_field_hierarchy(
    db: &dyn Db,
    class: ClassId,
    name: &str,
    visiting: &mut Vec<ClassId>,
    known: &mut Vec<ClassId>,
) -> Option<()> {
    if known.contains(&class) {
        return Some(());
    }
    if visiting.len() >= 64 || known.len() >= 256 || visiting.contains(&class) {
        return None;
    }
    let data = hir::class_header(db, class)?;
    if data.is_source && hir::class_decl_file(db, class)?.text(db).contains("lombok") {
        return None;
    }
    if data
        .fields
        .iter()
        .filter(|field| field.name == name)
        .count()
        > 1
    {
        return None;
    }
    let supers = hir::class_supertypes(db, class);
    if supers.len() != data.superclass.iter().count() + data.interfaces.len() {
        return None;
    }
    visiting.push(class);
    for ty in supers.iter() {
        let Ty::Class(parent, _) = ty else {
            return None;
        };
        known_qualifier_field_hierarchy(db, *parent, name, visiting, known)?;
    }
    visiting.pop();
    known.push(class);
    Some(())
}

/// Import declarations are outside any class body: protected members only
/// participate within their package, and private members are not imported.
fn qualifier_import_accessible(
    db: &dyn Db,
    flags: hir::Modifiers,
    declaring: ClassId,
    from: ClassId,
) -> Option<bool> {
    let declaring = declaring.binary_name(db);
    let from = from.binary_name(db);
    if declaring.contains('\\') || from.contains('\\') {
        return None;
    }
    let same_package =
        declaring.rsplit_once('/').map(|(pkg, _)| pkg) == from.rsplit_once('/').map(|(pkg, _)| pkg);
    Some(match flags.visibility() {
        hir::Visibility::Public => true,
        hir::Visibility::Private => false,
        hir::Visibility::Protected | hir::Visibility::Package => same_package,
    })
}

fn qualifier_import_type_accessible(db: &dyn Db, mut owner: ClassId, from: ClassId) -> Option<()> {
    let mut seen = Vec::new();
    loop {
        if seen.len() >= 64 || seen.contains(&owner) {
            return None;
        }
        seen.push(owner);
        let data = hir::class_header(db, owner)?;
        if !qualifier_import_accessible(db, data.flags, owner, from)? {
            return None;
        }
        if data.outer.is_none() {
            return Some(());
        }
        owner = hir::outer_class(db, owner)?;
    }
}

/// Spring marker inference does not establish the complete JPMS export/read
/// graph. Keep wildcard qualifiers conservative in modules with a descriptor,
/// even while it is being edited. Match known module ownership, or (when
/// either file is unowned) a descriptor on the file's ancestor source path.
/// Neither an unrelated module nor another window's loose descriptor counts.
fn qualifier_wildcard_needs_module_visibility(db: &dyn Db, file: SourceFile) -> bool {
    if !hir::has_module_info_file(db, file) {
        return false;
    }
    let module = location(db, file.file_id(db)).0;
    let dir = file.dir(db);
    workspace(db).files(db).iter().any(|(_, entry)| {
        let FileKind::Workspace {
            module: descriptor_module,
            ..
        } = entry.kind
        else {
            return false;
        };
        if entry.source.name(db) != "module-info" {
            return false;
        }
        match (module, descriptor_module) {
            (Some(module), Some(descriptor_module)) => module == descriptor_module,
            _ => base_db::dir_is_within(dir, entry.source.dir(db)),
        }
    })
}

/// Resolve a simple-name wildcard reference only from proved declarations.
/// The ordinary expression resolver may choose a tentative first match or
/// include a package/protected field inaccessible to an import declaration.
fn unique_qualifier_wildcard_import(
    db: &dyn Db,
    file: SourceFile,
    class: ClassId,
    name: &str,
) -> Option<hir::FieldId> {
    if qualifier_wildcard_needs_module_visibility(db, file) {
        return None;
    }
    let platform = hir::Platform::of_file(db, file);
    let mut visiting = Vec::new();
    let mut known = Vec::new();
    let mut lexical = Some(class);
    let mut owners = Vec::new();
    while let Some(owner) = lexical {
        if owners.len() >= 64 || owners.contains(&owner) {
            return None;
        }
        owners.push(owner);
        known_qualifier_field_hierarchy(db, owner, name, &mut visiting, &mut known)?;
        // A lexical declaration (including an inherited field) shadows
        // wildcard imports. Never assume an absent or different field is a
        // valid qualifier when the resolver could have seen a partial graph.
        match hir::inherited_field(db, platform, &Ty::class(owner), name) {
            hir::InheritedField::None => {}
            _ => return None,
        }
        lexical = if hir::class_header(db, owner)?.outer.is_some() {
            Some(hir::outer_class(db, owner)?)
        } else {
            None
        };
    }
    let imports = hir::file_scope(db, file);
    let mut matched = None;
    for import in imports
        .static_imports()
        .filter(|import| import.is_on_demand)
    {
        let owner = hir::resolve_import_class_visible(db, file, &import.segments)?;
        qualifier_import_type_accessible(db, owner, class)?;
        known_qualifier_field_hierarchy(db, owner, name, &mut visiting, &mut known)?;
        match hir::inherited_field(db, platform, &Ty::class(owner), name) {
            hir::InheritedField::None => {}
            hir::InheritedField::Ambiguous => return None,
            hir::InheritedField::One(candidate) => {
                let flags = hir::field_flags(db, candidate.id)?;
                if flags.is_static()
                    && qualifier_import_accessible(db, flags, candidate.id.class, class)?
                {
                    if matched.is_some_and(|field| field != candidate.id) {
                        return None;
                    }
                    // Another import of the same declaration is harmless.
                    matched = Some(candidate.id);
                }
            }
        }
    }
    matched
}

fn qualifier_enum_field(db: &dyn Db, field: hir::FieldId) -> Option<QualifierValue> {
    if !hir::field_data(db, field)?.is_enum_constant()
        || class_data(db, field.class)?.kind != hir::ClassKind::Enum
    {
        return None;
    }
    Some(QualifierValue::Enum(field))
}

/// A direct enum constant reference must resolve to the actual enum field.
/// A static final field of enum type (an alias), an unresolved or ambiguous
/// name, and an enum constant from the wrong enum never prove a match.
fn qualifier_enum_value(
    db: &dyn Db,
    file: SourceFile,
    class: ClassId,
    expr: &ast::Expr,
) -> Option<QualifierValue> {
    let name = match expr {
        ast::Expr::NameExpr(name) => name.name_ref()?,
        ast::Expr::FieldAccess(access) => access.name_ref()?,
        _ => return None,
    };
    // An explicit single static import shadows on-demand imports. In
    // its absence, use our bounded proof instead of the general resolver,
    // which also considers inaccessible package/protected static fields.
    if matches!(expr, ast::Expr::NameExpr(_))
        && !hir::file_scope(db, file).static_imports().any(|import| {
            !import.is_on_demand
                && import
                    .segments
                    .last()
                    .is_some_and(|last| *last == name.text())
        })
    {
        let field = unique_qualifier_wildcard_import(db, file, class, name.text().as_str())?;
        return qualifier_enum_field(db, field);
    }
    let inference = hir::infer_annotation_value(db, file, class, expr);
    if inference.diagnostics().next().is_some() {
        return None;
    }
    let &hir::Resolution::Field(field) = inference.resolution(name.syntax().text_range())? else {
        return None;
    };
    if !hir::field_data(db, field)?.is_enum_constant()
        || class_data(db, field.class)?.kind != hir::ClassKind::Enum
    {
        return None;
    }
    match expr {
        ast::Expr::FieldAccess(access) => {
            // Java permits an enum type name here, not a value expression
            // accessing the same static field (e.g. instance.EAST).
            let receiver = match access.receiver()? {
                ast::Expr::NameExpr(receiver) => receiver.name_ref()?,
                ast::Expr::FieldAccess(receiver) => receiver.name_ref()?,
                _ => return None,
            };
            if inference.resolution(receiver.syntax().text_range())
                != Some(&hir::Resolution::Class(field.class))
            {
                return None;
            }
        }
        ast::Expr::NameExpr(_) => {
            // Explicit single imports shadow on-demand imports. For an
            // on-demand reference, separately prove unique, accessible field
            // identity through complete lexical and imported hierarchies.
            let imports = hir::file_scope(db, file);
            let mut matched = false;
            for import in imports
                .static_imports()
                .filter(|import| !import.is_on_demand)
            {
                let Some((last, owner)) = import.segments.split_last() else {
                    continue;
                };
                if *last != name.text() {
                    continue;
                }
                if hir::resolve_import_class_visible(db, file, owner) != Some(field.class) {
                    return None;
                }
                matched = true;
            }
            if !matched {
                return None;
            }
        }
        _ => return None,
    }
    Some(QualifierValue::Enum(field))
}

fn resolve_qualifier_syntax_value(
    db: &dyn Db,
    scope: TypeScope,
    value: &QualifierSyntaxValue,
    expected: QualifierValueKind,
) -> Option<QualifierValue> {
    match value {
        QualifierSyntaxValue::Literal(value) => Some(value.clone()),
        QualifierSyntaxValue::EnumReference(range)
            if matches!(expected, QualifierValueKind::Enum(_)) =>
        {
            let file = scope.file?;
            let root = base_db::parse(db, file).syntax_node();
            let expr = root
                .covering_element(*range)
                .ancestors()
                .filter(|node| node.text_range() == *range)
                .find_map(ast::Expr::cast)?;
            qualifier_enum_value(db, file, scope.class?, &expr)
        }
        _ => None,
    }
}

type QualifierAttributes = Vec<(SmolStr, QualifierValue)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct QualifierSyntax {
    path: Vec<SmolStr>,
    attributes: Option<Vec<(SmolStr, QualifierSyntaxValue)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CustomQualifier {
    annotation: Option<ClassId>,
    attributes: Option<QualifierAttributes>,
}

fn custom_qualifier_syntax(
    list: &[(String, ast::Annotation)],
    names: &[SmolStr],
) -> Vec<QualifierSyntax> {
    list.iter()
        .filter(|(name, _)| names.iter().any(|candidate| candidate == name))
        .filter_map(|(_, annotation)| {
            let path = annotation.name()?.segments();
            let attributes = (|| {
                let mut values = Vec::new();
                for arg in annotation.arg_list().iter().flat_map(|list| list.args()) {
                    let name = arg
                        .name_ref()
                        .map_or_else(|| SmolStr::new("value"), |name| name.text());
                    if values.iter().any(|(existing, _)| *existing == name) {
                        return None;
                    }
                    values.push((name, qualifier_syntax_value(&arg.value_expr()?)?));
                }
                Some(values)
            })();
            Some(QualifierSyntax { path, attributes })
        })
        .collect()
}

const SPRING_QUALIFIER: &str = "org/springframework/beans/factory/annotation/Qualifier";

fn source_type_decl(db: &dyn Db, class: ClassId) -> Option<(SourceFile, ast::TypeDecl)> {
    let source = Definition::Class(class).source(db)?;
    if !matches!(
        workspace(db).files(db).get(source.file.file_id(db))?.kind,
        FileKind::Workspace { .. }
    ) {
        return None;
    }
    let root = base_db::parse(db, source.file).syntax_node();
    let decl = root
        .covering_element(source.full_range)
        .ancestors()
        .find(|node| {
            ast::TypeDecl::can_cast(node.kind()) && node.text_range() == source.full_range
        })?;
    Some((source.file, ast::TypeDecl::cast(decl)?))
}

fn source_annotation_decl(db: &dyn Db, class: ClassId) -> Option<(SourceFile, ast::TypeDecl)> {
    let (file, decl) = source_type_decl(db, class)?;
    (decl.syntax().kind() == SyntaxKind::ANNOTATION_TYPE_DECL).then_some((file, decl))
}

fn has_meta_qualifier(db: &dyn Db, class: ClassId, depth: u8, seen: &mut Vec<ClassId>) -> bool {
    if class.binary_name(db) == SPRING_QUALIFIER {
        return true;
    }
    if depth == 0 || seen.contains(&class) {
        return false;
    }
    let Some((file, decl)) = source_annotation_decl(db, class) else {
        return false;
    };
    seen.push(class);
    let found =
        crate::aop_markers::resolved_annotations(db, &Semantics::new(db), file, decl.syntax())
            .iter()
            .any(|(meta, _)| has_meta_qualifier(db, *meta, depth - 1, seen));
    seen.pop();
    found
}

#[derive(Debug)]
struct QualifierAttribute {
    name: SmolStr,
    kind: QualifierValueKind,
    default: Option<QualifierValue>,
}

enum QualifierDefinition {
    Ignored,
    Unsupported,
    Attributes(Vec<QualifierAttribute>),
}

fn runtime_retention(
    db: &dyn Db,
    file: SourceFile,
    class: ClassId,
    retention: &ast::Annotation,
) -> Option<bool> {
    let expr = retention.arg_list()?.args().next()?.value_expr()?;
    let name = match &expr {
        ast::Expr::NameExpr(name) => name.name_ref()?,
        ast::Expr::FieldAccess(access) => access.name_ref()?,
        _ => return None,
    };
    let resolution = hir::infer_annotation_value(db, file, class, &expr);
    let hir::Resolution::Field(field) = resolution.resolution(name.syntax().text_range())? else {
        return None;
    };
    (field.class.binary_name(db) == "java/lang/annotation/RetentionPolicy")
        .then(|| name.text() == "RUNTIME")
}

fn qualifier_definition(db: &dyn Db, class: ClassId) -> QualifierDefinition {
    let Some((file, decl)) = source_annotation_decl(db, class) else {
        return QualifierDefinition::Ignored;
    };
    let sema = Semantics::new(db);
    let metas = crate::aop_markers::resolved_annotations(db, &sema, file, decl.syntax());
    let Some((_, qualifier)) = metas
        .iter()
        .find(|(meta, _)| meta.binary_name(db) == SPRING_QUALIFIER)
    else {
        // An indirect composed qualifier has different Spring semantics. A
        // same-simple-name unrelated annotation is not a qualifier at all.
        return if metas
            .iter()
            .any(|(meta, _)| has_meta_qualifier(db, *meta, 4, &mut vec![class]))
        {
            QualifierDefinition::Unsupported
        } else {
            QualifierDefinition::Ignored
        };
    };
    let retention = metas
        .iter()
        .find(|(meta, _)| meta.binary_name(db) == "java/lang/annotation/Retention");
    match retention.map(|(_, retention)| runtime_retention(db, file, class, retention)) {
        Some(Some(true)) => {}
        Some(Some(false)) => return QualifierDefinition::Ignored,
        Some(None) => return QualifierDefinition::Unsupported,
        None if find(&annotations(decl.syntax()), &["Retention"]).is_some() => {
            return QualifierDefinition::Unsupported
        }
        None => return QualifierDefinition::Ignored,
    }
    // Fixed meta-qualifier values and inherited custom annotations need
    // separate metadata resolution. Do not falsely narrow these points.
    let meta_args: Vec<_> = qualifier
        .arg_list()
        .iter()
        .flat_map(|args| args.args())
        .collect();
    let empty_meta_value = meta_args.is_empty()
        || matches!(meta_args.as_slice(), [arg] if arg.name_ref().is_none_or(|name| name.text() == "value") && arg.value_expr().and_then(|expr| literal_concat(&expr)).is_some_and(|value| value.is_empty()));
    if !empty_meta_value
        || metas
            .iter()
            .any(|(meta, _)| meta.binary_name(db) == "java/lang/annotation/Inherited")
    {
        return QualifierDefinition::Unsupported;
    }
    let Some(body) = decl.body() else {
        return QualifierDefinition::Unsupported;
    };
    let mut attributes = Vec::new();
    for element in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        if find(&annotations(element.syntax()), &["AliasFor"]).is_some() {
            return QualifierDefinition::Unsupported;
        }
        let (Some(name), Some(ty)) = (element.name(), element.return_type()) else {
            return QualifierDefinition::Unsupported;
        };
        let kind = match sema.resolve_type(file, &ty) {
            Ty::Class(class, _) if class.binary_name(db) == "java/lang/String" => {
                QualifierValueKind::String
            }
            Ty::Primitive(hir::PrimitiveType::Boolean) => QualifierValueKind::Boolean,
            Ty::Primitive(hir::PrimitiveType::Int) => QualifierValueKind::Int,
            Ty::Class(class, _)
                if class_data(db, class).is_some_and(|data| data.kind == hir::ClassKind::Enum) =>
            {
                QualifierValueKind::Enum(class)
            }
            _ => return QualifierDefinition::Unsupported,
        };
        let default = match element.default_value() {
            Some(default) => match default.expr().and_then(|expr| {
                if matches!(kind, QualifierValueKind::Enum(_)) {
                    qualifier_enum_value(db, file, class, &expr)
                } else {
                    qualifier_value(&expr)
                }
            }) {
                Some(value) if value.kind() == kind => Some(value),
                _ => return QualifierDefinition::Unsupported,
            },
            None => None,
        };
        attributes.push(QualifierAttribute {
            name: name.text(),
            kind,
            default,
        });
    }
    QualifierDefinition::Attributes(attributes)
}

fn resolve_custom_qualifiers(
    db: &dyn Db,
    scope: TypeScope,
    uses: &[QualifierSyntax],
) -> Vec<CustomQualifier> {
    let scope = TypeScope {
        annotation_name: true,
        ..scope
    };
    uses.iter()
        .filter_map(|usage| {
            let class = match hir::resolve_type_path(db, &scope, &usage.path) {
                Some(hir::TypeNs::Class(class)) => class,
                _ => {
                    return Some(CustomQualifier {
                        annotation: None,
                        attributes: None,
                    })
                }
            };
            let attributes = match qualifier_definition(db, class) {
                QualifierDefinition::Ignored => return None,
                QualifierDefinition::Unsupported => None,
                QualifierDefinition::Attributes(definitions) => (|| {
                    let written = usage.attributes.as_ref()?;
                    if written
                        .iter()
                        .any(|(name, _)| !definitions.iter().any(|def| def.name == *name))
                    {
                        return None;
                    }
                    definitions
                        .into_iter()
                        .map(|def| {
                            let value = match written.iter().find(|(name, _)| *name == def.name) {
                                Some((_, value)) => {
                                    resolve_qualifier_syntax_value(db, scope, value, def.kind)?
                                }
                                None => def.default?,
                            };
                            (value.kind() == def.kind).then_some((def.name, value))
                        })
                        .collect::<Option<QualifierAttributes>>()
                })(),
            };
            Some(CustomQualifier {
                annotation: Some(class),
                attributes,
            })
        })
        .collect()
}

/// Spring finds direct qualifiers on a declared bean return type when the
/// factory method does not declare the same qualifier annotation itself.
fn bean_type_qualifiers(db: &dyn Db, class: ClassId, names: &[SmolStr]) -> Vec<CustomQualifier> {
    if names.is_empty()
        || !class_data(db, class)
            .is_some_and(|data| names.iter().any(|name| data.has_annotation(name)))
    {
        return Vec::new();
    }
    let Some((_, decl)) = source_type_decl(db, class) else {
        return Vec::new();
    };
    let uses = custom_qualifier_syntax(&annotations(decl.syntax()), names);
    resolve_custom_qualifiers(db, TypeScope::class_header(db, class), &uses)
}

/// 让类成为 Bean 的注解：[`STEREOTYPES`]，加上工作区里（直接或间接）被它们标注的注解。
#[salsa::tracked(returns(clone))]
fn stereotypes(db: &dyn Db, _ws: base_db::Workspace, place: Place) -> Arc<Vec<SmolStr>> {
    // Otherwise opening the first file of a large workspace outdates the syntax of every bean
    base_db::rely_on_edited_sources(db);
    stereotypes_in(db, workspace(db), WindowGroup::of(db, &place))
}

#[salsa::tracked(returns(clone))]
fn stereotypes_in(db: &dyn Db, _ws: base_db::Workspace, group: WindowGroup) -> Arc<Vec<SmolStr>> {
    base_db::rely_on_edited_sources(db);
    Arc::new(composed_annotations(db, group, STEREOTYPES))
}

fn is_stereotyped(list: &[(String, ast::Annotation)], stereotypes: &[SmolStr]) -> bool {
    list.iter()
        .any(|(name, _)| stereotypes.iter().any(|s| s == name))
}

/// 继承了 Spring Data 的 `Repository` 的接口。
fn is_spring_data(db: &dyn Db, class: ClassId) -> bool {
    hir::all_supers(db, class)
        .iter()
        .any(|sup| sup.binary_name(db) == "org/springframework/data/repository/Repository")
}

/// `@Qualifier` 按 Java 的 `@Inherited` 规则只沿父类链找，最近的声明优先。`class` 自己没有写。
fn inherited_qualifier(db: &dyn Db, class: ClassId) -> Option<SmolStr> {
    let mut current = class;
    let mut seen = vec![class];
    loop {
        let (parent, data) = hir::direct_supers(db, current).iter().find_map(|&sup| {
            let data = class_data(db, sup)?;
            (!data.is_interface()).then_some((sup, data))
        })?;
        if seen.contains(&parent) {
            return None;
        }
        if data.has_annotation("Qualifier") {
            let source = Definition::Class(parent).source(db)?;
            let root = base_db::parse(db, source.file).syntax_node();
            let decl = root
                .covering_element(source.full_range)
                .ancestors()
                .find_map(ast::TypeDecl::cast)?;
            return first_string(
                find(&annotations(decl.syntax()), &["Qualifier"])?,
                &["value"],
            );
        }
        seen.push(parent);
        current = parent;
    }
}

/// 一个类型声明里和 Bean 有关的写法，还没有解析名字。
///
/// 解析名字要读整个工作区的类名，别处增减一个类就得重来；从语法里取的这部分只依赖本文件和
/// [`stereotypes`]，不必跟着重新解析文件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct BeanSyntax {
    binary_name: SmolStr,
    class: Option<ClassSyntax>,
    methods: Vec<MethodSyntax>,
}

/// 本身可能是 Bean 的类。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassSyntax {
    focus_range: TextRange,
    names: Vec<SmolStr>,
    /// `None` 表示自己没有写 `@Qualifier`，要看父类
    qualifiers: Option<Vec<SmolStr>>,
    custom_qualifiers: Vec<QualifierSyntax>,
    primary: bool,
    /// 没有注解的接口：继承了 Spring Data 的 `Repository` 才是 Bean
    only_spring_data: bool,
}

/// `@Bean` 方法。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MethodSyntax {
    focus_range: TextRange,
    names: Vec<SmolStr>,
    qualifiers: Vec<SmolStr>,
    custom_qualifiers: Vec<QualifierSyntax>,
    primary: bool,
    ty: TypeSyntax,
}

/// 可能的注入点。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PointSyntax {
    name_range: TextRange,
    name: SmolStr,
    ty: TypeSyntax,
    qualifier: Option<SmolStr>,
    custom_qualifiers: Vec<QualifierSyntax>,
    by_name: bool,
    resource_name: Option<SmolStr>,
    derived: bool,
    /// Lombok 生成的构造器收不收这个字段，还要看它是不是 `final`
    if_final: Option<bool>,
}

/// 声明里写的类型和它所在的位置，足够还原 [`Semantics::type_scope`]。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TypeSyntax {
    ty: TypeRef,
    owner: TypeOwner,
    decl_limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeOwner {
    /// 记录的组件
    Header,
    Field,
    /// 方法或构造器的声明下标
    Method(Option<u32>),
}

impl TypeSyntax {
    fn new(db: &dyn Db, file: SourceFile, ty: &ast::Type) -> TypeSyntax {
        let map = source_map(db, file);
        let owner = ty
            .syntax()
            .ancestors()
            .find_map(|node| match node.kind() {
                SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL => {
                    Some(TypeOwner::Method(map.find(&node)))
                }
                SyntaxKind::CLASS_BODY => Some(TypeOwner::Field),
                kind if ast::TypeDecl::can_cast(kind) => Some(TypeOwner::Header),
                _ => None,
            })
            .unwrap_or(TypeOwner::Header);
        TypeSyntax {
            ty: lower_type(ty),
            owner,
            decl_limit: map.decl_limit(ty.syntax().text_range().start()),
        }
    }

    fn method(&self, db: &dyn Db, class: ClassId) -> Option<MethodId> {
        let TypeOwner::Method(Some(decl)) = self.owner else {
            return None;
        };
        let idx = class_data(db, class)?
            .methods
            .iter()
            .position(|m| m.decl == Some(decl))?;
        Some(MethodId {
            class,
            idx: idx as u32,
        })
    }

    fn scope(&self, db: &dyn Db, file: SourceFile, class: ClassId) -> TypeScope {
        TypeScope {
            class: Some(class),
            method: self.method(db, class),
            in_class_header: self.owner == TypeOwner::Header,
            decl_limit: Some(self.decl_limit),
            ..TypeScope::file(file)
        }
    }

    fn resolve(&self, db: &dyn Db, file: SourceFile, class: ClassId) -> Ty {
        lower_type_ref(db, &self.scope(db, file, class), &self.ty)
    }
}

/// 类本身是不是 Bean（不含 `@Bean` 方法）。
fn class_syntax(
    decl: &ast::TypeDecl,
    list: &[(String, ast::Annotation)],
    stereotypes: &[SmolStr],
    qualifier_names: &[SmolStr],
) -> Option<ClassSyntax> {
    let mut only_spring_data = false;
    match decl.syntax().kind() {
        SyntaxKind::CLASS_DECL | SyntaxKind::RECORD_DECL => {
            if has_modifier(decl.syntax(), SyntaxKind::ABSTRACT_KW)
                || !is_stereotyped(list, stereotypes)
            {
                return None;
            }
        }
        SyntaxKind::INTERFACE_DECL => only_spring_data = find(list, INTERFACE_BEANS).is_none(),
        _ => return None,
    }
    let explicit = list
        .iter()
        .filter(|(name, _)| NAMING.contains(&name.as_str()))
        .find_map(|(_, a)| first_string(a, &["value"]));
    let name = decl.name()?;
    Some(ClassSyntax {
        focus_range: name.syntax().text_range(),
        names: vec![explicit.unwrap_or_else(|| decapitalize(&name.text()))],
        qualifiers: find(list, &["Qualifier"])
            .map(|a| first_string(a, &["value"]).into_iter().collect()),
        custom_qualifiers: custom_qualifier_syntax(list, qualifier_names),
        primary: find(list, &["Primary"]).is_some(),
        only_spring_data,
    })
}

fn bean_methods(
    db: &dyn Db,
    file: SourceFile,
    decl: &ast::TypeDecl,
    qualifier_names: &[SmolStr],
) -> Vec<MethodSyntax> {
    let mut res = Vec::new();
    let Some(body) = decl.body() else { return res };
    for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        let method_annotations = annotations(method.syntax());
        let Some(bean) = find(&method_annotations, &["Bean"]) else {
            continue;
        };
        let (Some(name), Some(ret)) = (method.name(), method.return_type()) else {
            continue;
        };
        let mut names: Vec<SmolStr> = attribute_strings(bean, &["value", "name"])
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(SmolStr::from)
            .collect();
        if names.is_empty() {
            names.push(name.text());
        }
        let qualifiers = find(&method_annotations, &["Qualifier"])
            .and_then(|a| first_string(a, &["value"]))
            .into_iter()
            .collect();
        res.push(MethodSyntax {
            focus_range: name.syntax().text_range(),
            names,
            qualifiers,
            custom_qualifiers: custom_qualifier_syntax(&method_annotations, qualifier_names),
            primary: find(&method_annotations, &["Primary"]).is_some(),
            ty: TypeSyntax::new(db, file, &ret),
        });
    }
    res
}

/// The top-level types below `root` and their member types, in source order: the declarations that
/// [`Semantics::binary_name_of_decl`] can name. Does not walk through method bodies.
fn member_type_decls(root: &SyntaxNode) -> Vec<ast::TypeDecl> {
    fn collect(parent: &SyntaxNode, res: &mut Vec<ast::TypeDecl>) {
        for decl in parent.children().filter_map(ast::TypeDecl::cast) {
            res.push(decl.clone());
            for body in decl.syntax().children() {
                if body.kind() == SyntaxKind::CLASS_BODY {
                    collect(&body, res);
                }
            }
        }
    }
    let mut res = Vec::new();
    collect(root, &mut res);
    res
}

/// Whether to call [`warm_bean_syntax`] for the workspace. Asks the sources, not the class path, which
/// may still lack the libraries when the index is built.
pub(crate) fn uses_spring(db: &dyn Db, files: &[(FileId, SourceFile)]) -> bool {
    files.iter().any(|(_, file)| {
        db.unwind_if_revision_cancelled();
        file.text(db).contains("org.springframework")
    })
}

/// Computes what [`workspace_beans`] and [`workspace_injection_points`] take from the syntax of `file`.
/// The index calls this while it has the tree, so that the first request does not parse again.
pub(crate) fn warm_bean_syntax(db: &dyn Db, file: SourceFile) {
    file_bean_syntax(db, file);
    file_point_syntax(db, file);
}

/// 文件里声明 Bean 的类型（含 `@Bean` 方法所在的类型）。
#[salsa::tracked(returns(clone))]
fn file_bean_syntax(db: &dyn Db, file: SourceFile) -> Arc<Vec<BeanSyntax>> {
    let text: &str = file.text(db);
    let stereotypes = stereotypes(db, workspace(db), hir::place_of(db, file));
    let maybe = text.contains("@Bean")
        || text.contains("@FeignClient")
        || text.contains("@Mapper")
        || (text.contains("interface") && text.contains("Repository"))
        || has_annotation_text(text, &stereotypes);
    if !maybe {
        return Arc::default();
    }
    let qualifier_names = custom_qualifier_names(db, workspace(db), hir::place_of(db, file));
    let sema = Semantics::new(db);
    let root = base_db::parse_shared(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in member_type_decls(&root) {
        let Some(binary_name) = sema.binary_name_of_decl(file, &decl) else {
            continue;
        };
        let class = class_syntax(
            &decl,
            &annotations(decl.syntax()),
            &stereotypes,
            &qualifier_names,
        );
        let methods = bean_methods(db, file, &decl, &qualifier_names);
        if class.is_some() || !methods.is_empty() {
            res.push(BeanSyntax {
                binary_name: binary_name.into(),
                class,
                methods,
            });
        }
    }
    Arc::new(res)
}

/// 文件里的 Bean 定义（`module` / `test` 还没有填）。
#[salsa::tracked(returns(clone))]
fn file_beans(db: &dyn Db, file: SourceFile) -> Arc<Vec<Bean>> {
    let file_id = file.file_id(db);
    let mut res = Vec::new();
    for decl in file_bean_syntax(db, file).iter() {
        let class = hir::class_in_file(db, file, &decl.binary_name);
        if let Some(syntax) = &decl.class {
            if !syntax.only_spring_data || is_spring_data(db, class) {
                res.push(Bean {
                    def: Definition::Class(class),
                    file_id,
                    focus_range: syntax.focus_range,
                    names: syntax.names.clone(),
                    qualifiers: match &syntax.qualifiers {
                        Some(own) => own.clone(),
                        None => inherited_qualifier(db, class).into_iter().collect(),
                    },
                    custom_qualifiers: resolve_custom_qualifiers(
                        db,
                        TypeScope::class_header(db, class),
                        &syntax.custom_qualifiers,
                    ),
                    primary: syntax.primary,
                    ty: Ty::class(class),
                    module: None,
                    test: false,
                });
            }
        }
        for method in &decl.methods {
            let ty = method.ty.resolve(db, file, class);
            if !matches!(ty, Ty::Class(..)) || hir::class_decl_file(db, class) != Some(file) {
                continue;
            }
            let Some(method_id) = method.ty.method(db, class) else {
                continue;
            };
            let mut custom_qualifiers = resolve_custom_qualifiers(
                db,
                method.ty.scope(db, file, class),
                &method.custom_qualifiers,
            );
            if let Some(return_class) = ty.as_class() {
                let inherited = bean_type_qualifiers(
                    db,
                    return_class,
                    &custom_qualifier_names(db, workspace(db), hir::place_of(db, file)),
                );
                for qualifier in inherited {
                    if !custom_qualifiers
                        .iter()
                        .any(|own| own.annotation == qualifier.annotation)
                    {
                        custom_qualifiers.push(qualifier);
                    }
                }
            }
            res.push(Bean {
                def: Definition::Method(method_id),
                file_id,
                focus_range: method.focus_range,
                names: method.names.clone(),
                qualifiers: method.qualifiers.clone(),
                custom_qualifiers,
                primary: method.primary,
                ty,
                module: None,
                test: false,
            });
        }
    }
    Arc::new(res)
}

/// `group` 里的全部 Bean 定义。
#[salsa::tracked(returns(clone))]
fn workspace_beans(db: &dyn Db, _ws: base_db::Workspace, group: WindowGroup) -> Arc<Vec<Bean>> {
    let mut res = Vec::new();
    for (file_id, found) in crate::chunks::by_chunk(db, group, beans_chunk) {
        let (module, test) = location(db, file_id);
        res.extend(found.iter().cloned().map(|mut bean| {
            bean.module = module;
            bean.test = test;
            bean
        }));
    }
    Arc::new(res)
}

/// 作为 Bean 实例化的类：带 stereotype 的类，以及 `@Bean` 方法声明的返回类型正好是的类。
/// `@Bean` 方法返回接口时不知道实际的实现类，实现类不算。
#[salsa::tracked(returns(clone))]
pub(crate) fn bean_classes(
    db: &dyn Db,
    _ws: base_db::Workspace,
    group: WindowGroup,
) -> Arc<Vec<ClassId>> {
    let mut classes: Vec<ClassId> = workspace_beans(db, workspace(db), group)
        .iter()
        .filter_map(|bean| match &bean.ty {
            Ty::Class(class, _) => Some(*class),
            _ => None,
        })
        .collect();
    classes.dedup();
    Arc::new(classes)
}

/// 生成构造器的 Lombok 注解。
#[derive(Clone, Copy, PartialEq, Eq)]
enum LombokConstructor {
    /// `@RequiredArgsConstructor`（`@Data` 也有）：未初始化的 `final` 字段和 `@NonNull` 字段
    Required,
    /// `@AllArgsConstructor`：全部实例字段（已初始化的 `final` 字段除外）
    All,
}

struct PointCollector<'a> {
    db: &'a dyn Db,
    file: SourceFile,
    qualifier_names: &'a [SmolStr],
    out: Vec<PointSyntax>,
}

impl PointCollector<'_> {
    fn push(
        &mut self,
        name: &ast::Name,
        ty: &ast::Type,
        list: &[(String, ast::Annotation)],
        derived: bool,
        if_final: Option<bool>,
    ) {
        let resource = find(list, &["Resource"]);
        self.out.push(PointSyntax {
            name_range: name.syntax().text_range(),
            name: name.text(),
            ty: TypeSyntax::new(self.db, self.file, ty),
            qualifier: find(list, &["Qualifier", "Named"])
                .and_then(|a| first_string(a, &["value"])),
            custom_qualifiers: custom_qualifier_syntax(list, self.qualifier_names),
            by_name: resource.is_some(),
            resource_name: resource.and_then(|a| first_string(a, &["name"])),
            derived,
            if_final,
        });
    }

    fn params(&mut self, params: Option<ast::ParamList>) {
        for param in params.iter().flat_map(|l| l.params()) {
            let list = annotations(param.syntax());
            // `@Value("${...}")` 注入的是配置值
            if param.is_varargs() || find(&list, &["Value"]).is_some() {
                continue;
            }
            if let (Some(name), Some(ty)) = (param.name(), param.ty()) {
                self.push(&name, &ty, &list, false, None);
            }
        }
    }

    /// 构造器里 `this.field = param` / `field = param` 赋值的字段：和形参收到同样的 Bean。
    fn assigned_fields(&mut self, body: &ast::ClassBody, ctor: &ast::ConstructorDecl) {
        let params: Vec<(SmolStr, Vec<(String, ast::Annotation)>)> = ctor
            .param_list()
            .iter()
            .flat_map(|l| l.params())
            .filter_map(|p| Some((p.name()?.text(), annotations(p.syntax()))))
            .collect();
        let Some(block) = ctor.body() else { return };
        let name_of = |expr: Option<ast::Expr>| -> Option<(SmolStr, bool)> {
            match expr? {
                ast::Expr::NameExpr(e) => Some((e.name_ref()?.text(), false)),
                ast::Expr::FieldAccess(e) => match e.receiver()? {
                    ast::Expr::ThisExpr(this) if this.qualifier().is_none() => {
                        Some((e.name_ref()?.text(), true))
                    }
                    _ => None,
                },
                _ => None,
            }
        };
        for assign in block
            .syntax()
            .descendants()
            .filter_map(ast::AssignExpr::cast)
        {
            if assign.op_token().is_none_or(|t| t.text() != "=") {
                continue;
            }
            let (Some((field, qualified)), Some((value, false))) =
                (name_of(assign.lhs()), name_of(assign.rhs()))
            else {
                continue;
            };
            // 没有 `this.` 时，和形参同名的名字指的是形参
            if !qualified && params.iter().any(|(name, _)| *name == field) {
                continue;
            }
            let Some((_, list)) = params.iter().find(|(name, _)| *name == value) else {
                continue;
            };
            if find(list, &["Value"]).is_some() {
                continue;
            }
            for decl in body.syntax().children().filter_map(ast::FieldDecl::cast) {
                if has_modifier(decl.syntax(), SyntaxKind::STATIC_KW) {
                    continue;
                }
                let Some(ty) = decl.ty() else { continue };
                for declarator in decl.declarators() {
                    if let Some(name) = declarator.name().filter(|n| n.text() == field) {
                        self.push(&name, &ty, list, true, None);
                    }
                }
            }
        }
    }

    fn type_decl(&mut self, decl: &ast::TypeDecl, stereotypes: &[SmolStr]) {
        let class_annotations = annotations(decl.syntax());
        let is_bean_class = matches!(
            decl.syntax().kind(),
            SyntaxKind::CLASS_DECL | SyntaxKind::RECORD_DECL
        ) && is_stereotyped(&class_annotations, stereotypes);
        let Some(body) = decl.body() else { return };
        let ctors: Vec<ast::ConstructorDecl> = body
            .syntax()
            .children()
            .filter_map(ast::ConstructorDecl::cast)
            .collect();
        let lombok = if !is_bean_class
            || !ctors.is_empty()
            || find(&class_annotations, &["NoArgsConstructor"]).is_some()
        {
            None
        } else if find(&class_annotations, &["AllArgsConstructor"]).is_some() {
            Some(LombokConstructor::All)
        } else if find(&class_annotations, &["RequiredArgsConstructor", "Data"]).is_some() {
            Some(LombokConstructor::Required)
        } else {
            None
        };
        for field in body.syntax().children().filter_map(ast::FieldDecl::cast) {
            if has_modifier(field.syntax(), SyntaxKind::STATIC_KW) {
                continue;
            }
            let list = annotations(field.syntax());
            let injected = find(&list, FIELD_INJECT).is_some();
            let non_null = find(&list, &["NonNull"]).is_some();
            let Some(ty) = field.ty() else { continue };
            for declarator in field.declarators() {
                let initialized = declarator.initializer().is_some();
                // 不只看写出来的 `final`：`@FieldDefaults` 和 `lombok.config` 也能让字段变成 final
                let if_final = match lombok {
                    _ if injected => None,
                    Some(LombokConstructor::All) if initialized => Some(false),
                    Some(LombokConstructor::All) => None,
                    Some(LombokConstructor::Required) if initialized => continue,
                    Some(LombokConstructor::Required) if non_null => None,
                    Some(LombokConstructor::Required) => Some(true),
                    None => continue,
                };
                if let Some(name) = declarator.name() {
                    self.push(&name, &ty, &list, false, if_final);
                }
            }
        }
        if is_bean_class {
            if decl.syntax().kind() == SyntaxKind::RECORD_DECL && ctors.is_empty() {
                self.params(decl.record_components());
            }
            let marked: Vec<&ast::ConstructorDecl> = ctors
                .iter()
                .filter(|c| find(&annotations(c.syntax()), METHOD_INJECT).is_some())
                .collect();
            let chosen = if marked.is_empty() && ctors.len() == 1 {
                vec![&ctors[0]]
            } else {
                marked
            };
            for ctor in chosen {
                self.params(ctor.param_list());
                self.assigned_fields(&body, ctor);
            }
        }
        for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
            let list = annotations(method.syntax());
            if find(&list, METHOD_INJECT).is_some() || find(&list, &["Bean"]).is_some() {
                self.params(method.param_list());
            }
        }
    }
}

/// 文件里可能的注入点，按所在类型的二进制名分组。和 [`file_bean_syntax`] 分开：只要 Bean 时不必解析
/// 只有注入点的文件。
#[salsa::tracked(returns(clone))]
fn file_point_syntax(db: &dyn Db, file: SourceFile) -> Arc<Vec<(SmolStr, Vec<PointSyntax>)>> {
    let text: &str = file.text(db);
    let stereotypes = stereotypes(db, workspace(db), hir::place_of(db, file));
    let maybe = ["@Autowired", "@Inject", "@Resource", "@Bean"]
        .iter()
        .any(|a| text.contains(a))
        || has_annotation_text(text, &stereotypes);
    if !maybe {
        return Arc::default();
    }
    let qualifier_names = custom_qualifier_names(db, workspace(db), hir::place_of(db, file));
    let sema = Semantics::new(db);
    let root = base_db::parse_shared(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in member_type_decls(&root) {
        let Some(binary_name) = sema.binary_name_of_decl(file, &decl) else {
            continue;
        };
        let mut collector = PointCollector {
            db,
            file,
            qualifier_names: &qualifier_names,
            out: Vec::new(),
        };
        collector.type_decl(&decl, &stereotypes);
        if !collector.out.is_empty() {
            res.push((binary_name.into(), collector.out));
        }
    }
    Arc::new(res)
}

/// 文件里的注入点（`module` / `test` 还没有填）。
#[salsa::tracked(returns(clone))]
fn file_injection_points(db: &dyn Db, file: SourceFile) -> Arc<Vec<InjectionPoint>> {
    let syntax = file_point_syntax(db, file);
    if syntax.is_empty() {
        return Arc::default();
    }
    let file_id = file.file_id(db);
    let platform = hir::Platform::of_file(db, file);
    let mut res: Vec<InjectionPoint> = Vec::new();
    for (binary_name, points) in syntax.iter() {
        let owner = hir::class_in_file(db, file, binary_name);
        let data = class_data(db, owner);
        for point in points {
            let is_final = || {
                data.as_ref()
                    .and_then(|data| data.field_named(&point.name))
                    .is_some_and(|(_, field)| field.flags.is_final())
            };
            if point.if_final.is_some_and(|wanted| wanted != is_final())
                || res.iter().any(|p| p.name_range == point.name_range)
            {
                continue;
            }
            let ty = point.ty.resolve(db, file, owner);
            if target_of(db, platform, &ty).is_none() {
                continue;
            }
            res.push(InjectionPoint {
                file_id,
                name_range: point.name_range,
                name: point.name.clone(),
                ty,
                qualifier: point.qualifier.clone(),
                custom_qualifiers: resolve_custom_qualifiers(
                    db,
                    point.ty.scope(db, file, owner),
                    &point.custom_qualifiers,
                ),
                by_name: point.by_name,
                resource_name: point.resource_name.clone(),
                owner,
                derived: point.derived,
                module: None,
                test: false,
            });
        }
    }
    Arc::new(res)
}

/// 打开文件 `file_id` 的那些窗口。
pub(crate) fn group_of_id(db: &dyn Db, file_id: FileId) -> WindowGroup {
    base_db::source_file(db, file_id).map_or(WindowGroup::ALL, |file| hir::window_group(db, file))
}

/// `group` 里的全部注入点。
#[salsa::tracked(returns(clone))]
fn workspace_injection_points(
    db: &dyn Db,
    _ws: base_db::Workspace,
    group: WindowGroup,
) -> Arc<Vec<InjectionPoint>> {
    let mut res = Vec::new();
    for (file_id, found) in crate::chunks::by_chunk(db, group, injection_points_chunk) {
        let (module, test) = location(db, file_id);
        res.extend(found.iter().cloned().map(|mut point| {
            point.module = module;
            point.test = test;
            point
        }));
    }
    Arc::new(res)
}

/// 每个模块（按编号）能看到的模块：自己和（间接）依赖的模块。
#[salsa::tracked(returns(clone))]
pub(crate) fn module_visibility(db: &dyn Db) -> Arc<Vec<Vec<ModuleId>>> {
    let project = workspace(db).project(db);
    let mut res = Vec::new();
    for idx in 0..project.modules.len() {
        let mut seen = vec![ModuleId(idx as u32)];
        let mut i = 0;
        while let Some(module) = seen.get(i).copied() {
            i += 1;
            let Some(data) = project.modules.get(module.0 as usize) else {
                continue;
            };
            for dependency in &data.dependencies {
                if let base_db::DependencyTarget::Module(dep)
                | base_db::DependencyTarget::ModuleTests(dep) = dependency.target
                {
                    if !seen.contains(&dep) {
                        seen.push(dep);
                    }
                }
            }
        }
        res.push(seen);
    }
    Arc::new(res)
}

fn visible(visibility: &[Vec<ModuleId>], point: &InjectionPoint, bean: &Bean) -> bool {
    if bean.test && !point.test {
        return false;
    }
    match (point.module, bean.module) {
        (Some(from), Some(to)) => visibility
            .get(from.0 as usize)
            .is_none_or(|seen| seen.contains(&to)),
        _ => true,
    }
}

/// 注入点要找的 Bean 类型，以及是不是收集全部候选（集合、数组、`Map<String, T>`）。
fn target_of(db: &dyn Db, platform: hir::Platform, ty: &Ty) -> Option<(Ty, bool)> {
    let (inner, multiple) = match ty {
        Ty::Array(element) => ((**element).clone(), true),
        Ty::Class(class, args) => match class.binary_name(db).as_str() {
            "java/util/List" | "java/util/Collection" | "java/util/Set" | "java/util/SortedSet" => {
                (args.first()?.clone(), true)
            }
            "java/util/Map" => {
                let [key, value] = &args[..] else {
                    return None;
                };
                if key.as_class()?.binary_name(db) != "java/lang/String" {
                    return None;
                }
                (value.clone(), true)
            }
            "java/util/Optional"
            | "org/springframework/beans/factory/ObjectProvider"
            | "org/springframework/beans/factory/ObjectFactory"
            | "javax/inject/Provider"
            | "jakarta/inject/Provider" => (args.first()?.clone(), false),
            _ => (ty.clone(), false),
        },
        _ => return None,
    };
    let inner = inner.upper_bound(db, platform);
    let class = inner.as_class()?;
    let excluded = matches!(
        class.binary_name(db).as_str(),
        "java/lang/Object" | "java/lang/String"
    );
    (!excluded && !inner.contains_unknown()).then_some((inner, multiple))
}

/// 注入点和 Bean 配对时用的平台：注入点的声明类（跨根配对的规则在 #764 的下一步定）。
fn point_platform(db: &dyn Db, point: &InjectionPoint) -> hir::Platform {
    hir::Platform::of_class(db, point.owner)
}

/// Spring compares all effective annotation attributes. A single String
/// `value` additionally matches the bean name or alias, even when a candidate
/// declares a different qualifier value. Other attributes disable that fallback.
fn custom_qualifier_matches(bean: &Bean, required: &CustomQualifier) -> Option<bool> {
    let annotation = required.annotation?;
    let attrs = required.attributes.as_ref()?;
    if let [(key, QualifierValue::String(value))] = attrs.as_slice() {
        if key == "value" && bean.names.contains(value) {
            return Some(true);
        }
    }
    let mut uncertain = false;
    for candidate in &bean.custom_qualifiers {
        match candidate.annotation {
            Some(id) if id == annotation => match &candidate.attributes {
                Some(candidate_attrs) if candidate_attrs == attrs => return Some(true),
                Some(_) => {}
                None => uncertain = true,
            },
            None => uncertain = true,
            _ => {}
        }
    }
    (!uncertain).then_some(false)
}

/// 注入点收到的 Bean。
fn candidates<'a>(db: &dyn Db, point: &InjectionPoint, beans: &'a [Bean]) -> Vec<&'a Bean> {
    let platform = point_platform(db, point);
    let Some((target, multiple)) = target_of(db, platform, &point.ty) else {
        return Vec::new();
    };
    let visibility = module_visibility(db);
    let mut found: Vec<&Bean> = beans
        .iter()
        .filter(|bean| {
            visible(&visibility, point, bean) && hir::is_subtype(db, platform, &bean.ty, &target)
        })
        .collect();
    if let Some(active) = profiles::application_profiles(db, point.file_id, point.module) {
        found.retain(|bean| !profiles::definitely_inactive(db, &bean.def, &active));
    }
    if point.by_name {
        let name = point.resource_name.as_ref().unwrap_or(&point.name);
        let named: Vec<&Bean> = found
            .iter()
            .copied()
            .filter(|bean| bean.names.contains(name))
            .collect();
        if !named.is_empty() || point.resource_name.is_some() {
            return named;
        }
    }
    if let Some(qualifier) = &point.qualifier {
        found.retain(|bean| bean.qualifiers.contains(qualifier) || bean.names.contains(qualifier));
        if point.custom_qualifiers.is_empty() {
            return found;
        }
    }
    if !point.custom_qualifiers.is_empty() {
        if point
            .custom_qualifiers
            .iter()
            .any(|q| q.annotation.is_none() || q.attributes.is_none())
        {
            return Vec::new();
        }
        let mut uncertain = false;
        found.retain(|bean| {
            let mut unknown = false;
            for qualifier in &point.custom_qualifiers {
                match custom_qualifier_matches(bean, qualifier) {
                    Some(false) => return false,
                    Some(true) => {}
                    None => unknown = true,
                }
            }
            uncertain |= unknown;
            !unknown
        });
        if uncertain {
            return Vec::new();
        }
    }
    if multiple || found.len() <= 1 {
        return found;
    }
    // 注入到同类型的 Bean 自己里（装饰器）：有别的候选时不算自己
    let own = Definition::Class(point.owner);
    if found.iter().any(|bean| bean.def != own) {
        found.retain(|bean| bean.def != own);
    }
    let primary: Vec<&Bean> = found.iter().copied().filter(|bean| bean.primary).collect();
    if primary.len() == 1 {
        return primary;
    }
    let named: Vec<&Bean> = found
        .iter()
        .copied()
        .filter(|bean| bean.names.contains(&point.name))
        .collect();
    if named.len() == 1 {
        return named;
    }
    found
}

/// 字段或形参的定义对应的注入点。
fn point_of(db: &dyn Db, def: &Definition) -> Option<InjectionPoint> {
    if !matches!(def, Definition::Field(_) | Definition::Local(_)) {
        return None;
    }
    let source = def.source(db)?;
    let mut point = file_injection_points(db, source.file)
        .iter()
        .find(|p| p.name_range == source.focus_range)
        .cloned()?;
    (point.module, point.test) = location(db, point.file_id);
    Some(point)
}

/// 类或方法的定义对应的 Bean。
fn bean_of(db: &dyn Db, def: &Definition) -> Option<Bean> {
    if !matches!(def, Definition::Class(_) | Definition::Method(_)) {
        return None;
    }
    let source = def.source(db)?;
    file_beans(db, source.file)
        .iter()
        .find(|b| b.focus_range == source.focus_range && b.def == *def)
        .cloned()
}

/// 注入点收到的 Bean 定义（跳转到实现时用）。不是注入点时返回 `None`。
pub(crate) fn injected_beans(db: &dyn Db, def: &Definition) -> Option<Vec<NavigationTarget>> {
    let point = point_of(db, def)?;
    let beans = workspace_beans(db, workspace(db), group_of_id(db, point.file_id));
    Some(
        candidates(db, &point, &beans)
            .into_iter()
            .filter_map(|bean| to_nav(db, &bean.def))
            .collect(),
    )
}

/// 收到这个 Bean（类或 `@Bean` 方法）的注入点：`(文件, 字段名或形参名的范围)`。
pub(crate) fn injection_points_of(db: &dyn Db, def: &Definition) -> Vec<(FileId, TextRange)> {
    let Some(bean) = bean_of(db, def) else {
        return Vec::new();
    };
    let group = group_of_id(db, bean.file_id);
    let beans = workspace_beans(db, workspace(db), group);
    workspace_injection_points(db, workspace(db), group)
        .iter()
        .filter(|point| {
            let platform = point_platform(db, point);
            !point.derived
                && target_of(db, platform, &point.ty)
                    .is_some_and(|(target, _)| hir::is_subtype(db, platform, &bean.ty, &target))
                && candidates(db, point, &beans)
                    .iter()
                    .any(|candidate| candidate.def == bean.def)
        })
        .map(|point| (point.file_id, point.name_range))
        .collect()
}

/// 编辑器行侧图标的方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BeanMarkerDirection {
    /// 注入点 → 它收到的 Bean
    ToBean,
    /// Bean 定义 → 收到它的注入点
    ToInjectionPoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeanMarkerTarget {
    pub file_id: FileId,
    /// Bean 的类名 / 方法名，或注入点的字段名 / 形参名
    pub range: TextRange,
    pub label: String,
    /// 单值注入点按 Spring 规则唯一确定了 Bean（集合注入的每个成员也算）；否则只是候选
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeanMarker {
    /// 本文件里的名字范围
    pub range: TextRange,
    pub name: SmolStr,
    pub direction: BeanMarkerDirection,
    pub targets: Vec<BeanMarkerTarget>,
}

/// 注入点的候选 Bean，以及这些边是否确定（与 [`candidates`] 同一套规则）。
fn matched<'a>(db: &dyn Db, point: &InjectionPoint, beans: &'a [Bean]) -> (Vec<&'a Bean>, bool) {
    let platform = point_platform(db, point);
    let found = candidates(db, point, beans);
    let multiple = target_of(db, platform, &point.ty).is_some_and(|(_, multiple)| multiple);
    let resolved = multiple || found.len() == 1;
    (found, resolved)
}

/// 一个文件里的全部注入关系，两个方向一次给出（编辑器画行侧图标用）。
pub(crate) fn bean_markers(db: &dyn Db, file: SourceFile) -> Vec<BeanMarker> {
    let file_id = file.file_id(db);
    let points = file_injection_points(db, file);
    let own_beans = file_beans(db, file);
    if points.is_empty() && own_beans.is_empty() {
        return Vec::new();
    }
    let (module, test) = location(db, file_id);
    let group = hir::window_group(db, file);
    let beans = workspace_beans(db, workspace(db), group);
    let mut res = Vec::new();
    for point in points.iter() {
        let point = InjectionPoint {
            module,
            test,
            ..point.clone()
        };
        let (found, resolved) = matched(db, &point, &beans);
        // 落点和 `injected_beans`（跳转到实现）一样取自定义本身
        let targets: Vec<BeanMarkerTarget> = found
            .into_iter()
            .filter_map(|bean| {
                let nav = to_nav(db, &bean.def)?;
                let NavFile::Source(file_id) = nav.file else {
                    return None;
                };
                Some(BeanMarkerTarget {
                    file_id,
                    range: nav.focus_range,
                    label: format!("{} · {}", bean.names[0], label(db, bean)),
                    resolved,
                })
            })
            .collect();
        if !targets.is_empty() {
            res.push(BeanMarker {
                range: point.name_range,
                name: point.name.clone(),
                direction: BeanMarkerDirection::ToBean,
                targets,
            });
        }
    }
    // 和 `bean_of` 一样只认定义所在位置上的那个（同一文件里重复声明的类不算）
    let own_beans: Vec<&Bean> = own_beans
        .iter()
        .filter(|bean| {
            bean.def
                .source(db)
                .is_some_and(|source| source.focus_range == bean.focus_range)
        })
        .collect();
    if !own_beans.is_empty() {
        // 和 `injection_points_of` 同样的条件，但每个注入点只配对一次
        let index: HashMap<&Definition, usize> = own_beans
            .iter()
            .enumerate()
            .map(|(i, bean)| (&bean.def, i))
            .collect();
        let mut reverse: Vec<Vec<BeanMarkerTarget>> = vec![Vec::new(); own_beans.len()];
        for point in workspace_injection_points(db, workspace(db), group).iter() {
            db.unwind_if_revision_cancelled();
            if point.derived {
                continue;
            }
            let platform = point_platform(db, point);
            let Some((target, _)) = target_of(db, platform, &point.ty) else {
                continue;
            };
            if !own_beans
                .iter()
                .any(|bean| hir::is_subtype(db, platform, &bean.ty, &target))
            {
                continue;
            }
            let (found, resolved) = matched(db, point, &beans);
            for candidate in found {
                if let Some(&i) = index.get(&candidate.def) {
                    let owner = class_data(db, point.owner).map(|d| d.name.to_string());
                    reverse[i].push(BeanMarkerTarget {
                        file_id: point.file_id,
                        range: point.name_range,
                        label: format!("{}.{}", owner.unwrap_or_default(), point.name),
                        resolved,
                    });
                }
            }
        }
        for (bean, targets) in own_beans.iter().zip(reverse) {
            if !targets.is_empty() {
                res.push(BeanMarker {
                    range: bean.focus_range,
                    name: bean.names[0].clone(),
                    direction: BeanMarkerDirection::ToInjectionPoint,
                    targets,
                });
            }
        }
    }
    res.sort_by_key(|marker| (marker.range.start(), marker.range.end(), marker.direction));
    res
}

/// `OwnerService`、`AppConfig.restTemplate()`
fn label(db: &dyn Db, bean: &Bean) -> String {
    let class_name = |class: ClassId| class_data(db, class).map(|d| d.name.to_string());
    match &bean.def {
        Definition::Method(method) => {
            let name = bean.def.name(db).unwrap_or_default();
            match class_name(method.class) {
                Some(class) => format!("{class}.{name}()"),
                None => format!("{name}()"),
            }
        }
        Definition::Class(class) => class_name(*class).unwrap_or_default(),
        _ => String::new(),
    }
}

/// 悬停时附加的信息：注入点列出收到的 Bean，Bean 定义显示 Bean 名。
pub(crate) fn hover_lines(db: &dyn Db, def: &Definition) -> Option<String> {
    if let Some(point) = point_of(db, def) {
        let beans = workspace_beans(db, workspace(db), group_of_id(db, point.file_id));
        let found = candidates(db, &point, &beans);
        if found.is_empty() {
            return None;
        }
        let mut lines = vec![base_db::tr!("注入的 Bean：", "Injected beans:")];
        for bean in found {
            lines.push(format!("`{}` → `{}`", bean.names[0], label(db, bean)));
        }
        return Some(lines.join("  \n"));
    }
    let bean = bean_of(db, def)?;
    let names = bean.names.join("`, `");
    Some(base_db::tr!(
        "Spring Bean `{names}`",
        "Spring bean `{names}`"
    ))
}

#[cfg(test)]
mod tests {
    use super::decapitalize;

    /// 编辑中途同一文件里出现两个同名类：标记和跳转到实现、查找引用落在同一个声明上。
    #[test]
    fn markers_agree_with_navigation_on_duplicate_classes() {
        use crate::{navigation, references, FilePosition};
        let fx = test_fixture::fixture(
            r#"
@interface Component {}
@interface Autowired {}
class Service {}
@Component class Service {}
class Consumer { @Autowired Service serv$0ice; }
"#,
        );
        let (_, file_id, offset) = fx.position();
        let file = base_db::source_file(&fx.db, file_id).unwrap();
        let markers = super::bean_markers(&fx.db, file);
        let implementation = navigation::goto_implementation(
            &fx.db,
            crate::WindowScope::All,
            FilePosition { file_id, offset },
        )
        .unwrap();
        let to_bean: Vec<_> = markers
            .iter()
            .filter(|m| m.direction == super::BeanMarkerDirection::ToBean)
            .flat_map(|m| m.targets.iter().map(|t| t.range))
            .collect();
        let expected: Vec<_> = implementation.info.iter().map(|n| n.focus_range).collect();
        assert_eq!(to_bean, expected);
        for marker in markers
            .iter()
            .filter(|m| m.direction == super::BeanMarkerDirection::ToInjectionPoint)
        {
            let position = FilePosition {
                file_id,
                offset: marker.range.start(),
            };
            let refs: Vec<_> =
                references::find_all_refs(&fx.db, crate::WindowScope::All, position, false)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| r.range)
                    .collect();
            for target in &marker.targets {
                assert!(refs.contains(&target.range), "{marker:?} {refs:?}");
            }
        }
    }

    /// 父类上的 `@Qualifier` 应让子类 Bean 能被按限定符注入；子类自己写了的优先，
    /// 拼了非字符串字面量的限定符不取其中任何一片段。
    #[test]
    fn marker_resolves_inherited_qualifier_from_parent_class() {
        let fx = test_fixture::fixture(
            r#"
@interface Component { String value() default ""; }
@interface Autowired {}
@interface Qualifier { String value() default ""; }
class ThreadPoolTaskExecutor {}
@Qualifier("asyncPool")
abstract class BasePool extends ThreadPoolTaskExecutor {}
@Component
class FastAsyncPool extends BasePool {}
@Qualifier("queued")
abstract class QueuedPool extends BasePool {}
abstract class MiddlePool extends QueuedPool {}
@Component
class SlowAsyncPool extends MiddlePool {}
@Qualifier("special")
@Component
class OwnPool extends BasePool {}
@Qualifier("frag" + 1)
abstract class FragBase extends ThreadPoolTaskExecutor {}
@Component
class FragLeaf extends FragBase {}
@Qualifier("fromInterface")
interface TaggedPool {}
@Component
class InterfacePool extends ThreadPoolTaskExecutor implements TaggedPool {}
@interface Primary {}
interface Pool {}
@Component @Qualifier("pool\\east")
class East implements Pool {}
@Component @Primary
class West implements Pool {}
class Consumer {
    @Autowired @Qualifier("asyncPool") ThreadPoolTaskExecutor asyncPool;
    @Autowired @Qualifier("special") ThreadPoolTaskExecutor special;
    @Autowired @Qualifier("queued") ThreadPoolTaskExecutor queued;
    @Autowired @Qualifier("frag") ThreadPoolTaskExecutor frag;
    @Autowired @Qualifier("fromInterface") ThreadPoolTaskExecutor invalid;
    @Autowired @Qualifier("pool\\east") Pool escaped;
}
"#,
        );
        let file = fx.file();
        let markers = super::bean_markers(&fx.db, file.source);
        let text = file.source.text(&fx.db);
        let resolved: Vec<(String, String)> = markers
            .iter()
            .filter(|m| m.direction == super::BeanMarkerDirection::ToBean)
            .flat_map(|m| {
                m.targets.iter().map(move |t| {
                    (
                        m.name.to_string(),
                        text[usize::from(t.range.start())..usize::from(t.range.end())].to_owned(),
                    )
                })
            })
            .collect();
        assert_eq!(
            resolved,
            [
                ("asyncPool".to_owned(), "FastAsyncPool".to_owned()),
                ("special".to_owned(), "OwnPool".to_owned()),
                ("queued".to_owned(), "SlowAsyncPool".to_owned()),
                ("escaped".to_owned(), "East".to_owned()),
            ]
        );
    }

    #[test]
    fn source_custom_qualifiers_filter_before_primary_and_include_defaults() {
        let fx = test_fixture::fixture(
            r#"
//- /java/lang/annotation/Retention.java
package java.lang.annotation; public @interface Retention { RetentionPolicy value(); }
//- /java/lang/annotation/RetentionPolicy.java
package java.lang.annotation; public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
//- /java/lang/annotation/Target.java
package java.lang.annotation; public @interface Target { ElementType[] value(); }
//- /java/lang/annotation/ElementType.java
package java.lang.annotation; public enum ElementType { TYPE, FIELD, PARAMETER, METHOD }
//- /org/springframework/stereotype/Component.java
package org.springframework.stereotype;
public @interface Component { String value() default ""; }
//- /org/springframework/stereotype/Service.java
package org.springframework.stereotype;
@Component
public @interface Service { String value() default ""; }
//- /org/springframework/stereotype/Controller.java
package org.springframework.stereotype;
@Component
public @interface Controller { String value() default ""; }
//- /org/springframework/context/annotation/Configuration.java
package org.springframework.context.annotation;
public @interface Configuration { String value() default ""; }
//- /org/springframework/context/annotation/Bean.java
package org.springframework.context.annotation;
public @interface Bean { String[] value() default {}; String[] name() default {}; }
//- /org/springframework/context/annotation/Primary.java
package org.springframework.context.annotation;
public @interface Primary {}
//- /org/springframework/beans/factory/annotation/Autowired.java
package org.springframework.beans.factory.annotation;
public @interface Autowired { boolean required() default true; }
//- /org/springframework/beans/factory/annotation/Qualifier.java
package org.springframework.beans.factory.annotation;
public @interface Qualifier { String value() default ""; }
//- /q/Fast.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME) @Target({ElementType.TYPE,ElementType.FIELD,ElementType.PARAMETER,ElementType.METHOD}) public @interface Fast {}
//- /q/Region.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME) @Target({ElementType.TYPE,ElementType.FIELD,ElementType.PARAMETER,ElementType.METHOD}) public @interface Region { String value(); String tier() default "std"; }
//- /q/Zone.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME) @Target({ElementType.TYPE,ElementType.FIELD,ElementType.PARAMETER,ElementType.METHOD}) public @interface Zone { String value(); }
//- /fake/Fast.java
package fake;
import java.lang.annotation.*;
@Retention(RetentionPolicy.RUNTIME) @Target({ElementType.TYPE,ElementType.FIELD,ElementType.PARAMETER,ElementType.METHOD}) public @interface Fast {}
//- /p/Beans.java
package p;
import q.*;
import org.springframework.stereotype.Component;
import org.springframework.context.annotation.*;
interface Service { String id(); }
@Component @Fast @Region("east") class /*@eastBean*/East implements Service { public String id(){return "east";} }
@Component @Fast @Region(value="east",tier="premium") class /*@premiumBean*/Premium implements Service { public String id(){return "premium";} }
@Component @Region("west") @fake.Fast class /*@westBean*/West implements Service { public String id(){return "west";} }
@Component @Fast @Region("south") @Primary class /*@southBean*/South implements Service { public String id(){return "south";} }
@Configuration class Config {
 @Bean @Fast @Region("north") Service /*@northBean*/northFactory(){return ()->"north";}
 @Bean("nameOnly") Service /*@nameBean*/unmarked(){return ()->"nameOnly";}
 @Bean @Zone("explicit") Service /*@zoneBean*/zoneFactory(){return ()->"zone";}
}
//- /p/Consumer.java
package p;
import q.*;
import java.util.*;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.stereotype.Component;
@Component class Consumer {
 @Autowired @Fast Service /*@fastPoint*/fast;
 @Autowired @Region("east") Service /*@eastPoint*/east;
 @Autowired @Region(value="east",tier="premium") Service /*@premiumPoint*/premium;
 @Autowired @Region("north") Service /*@factoryPoint*/fromFactory;
 @Autowired @Fast Service[] /*@listPoint*/fastList;
 @Autowired @Fast @Region("east") Service /*@andPoint*/multipleQualifiers;
 @Autowired @Zone("nameOnly") Service /*@namePoint*/nameFallback;
 @Autowired @Zone("explicit") Service /*@zonePoint*/explicitZone;
 @Autowired @fake.Fast Service /*@fakePoint*/fakeIgnored;
 final Service constructor;
 Consumer(@Region("west") Service /*@ctorPoint*/constructor){this.constructor=constructor;}
 @Autowired @Region("nameOnly") Service noMatch;
 @Autowired @Fast @Region("missing") Service missing;
}
"#,
        );
        let consumer = fx.file_by_path("/p/Consumer.java");
        let markers = super::bean_markers(&fx.db, consumer.source);
        let expected: &[(&str, &[&str])] = &[
            ("fast", &["south"]),
            ("east", &["east"]),
            ("premium", &["premium"]),
            ("fromFactory", &["northFactory"]),
            ("fastList", &["east", "northFactory", "premium", "south"]),
            ("multipleQualifiers", &["east"]),
            ("nameFallback", &["nameOnly"]),
            ("explicitZone", &["zoneFactory"]),
            ("fakeIgnored", &["south"]),
            ("constructor", &["west"]),
        ];
        for (name, wanted) in expected {
            let rows: Vec<_> = markers
                .iter()
                .filter(|m| {
                    m.direction == super::BeanMarkerDirection::ToBean && m.name.as_str() == *name
                })
                .collect();
            assert!(!rows.is_empty(), "{name}: {markers:?}");
            for row in rows {
                let mut actual: Vec<_> = row
                    .targets
                    .iter()
                    .map(|t| t.label.split(" · ").next().unwrap())
                    .collect();
                actual.sort_unstable();
                assert_eq!(&actual, wanted, "{name}: {row:?}");
                assert!(row.targets.iter().all(|t| t.resolved), "{row:?}");
            }
        }
        assert!(
            !markers
                .iter()
                .any(|m| m.name.as_str() == "noMatch" || m.name.as_str() == "missing"),
            "{markers:?}"
        );
    }

    #[test]
    fn custom_qualifier_literal_attributes_and_factory_type_precedence_are_conservative() {
        let fx = test_fixture::fixture(
            r#"
//- /java/lang/annotation/Retention.java
package java.lang.annotation; public @interface Retention { RetentionPolicy value(); }
//- /java/lang/annotation/RetentionPolicy.java
package java.lang.annotation; public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
//- /org/springframework/beans/factory/annotation/Qualifier.java
package org.springframework.beans.factory.annotation; public @interface Qualifier { String value() default ""; }
//- /p/Fixture.java
package p;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@interface Bean { String value() default ""; }
@interface Autowired { boolean required() default true; }
@interface Primary {}
@Qualifier @Retention(RetentionPolicy.RUNTIME) @interface Mode { boolean enabled() default true; int limit() default 1; }
@Qualifier @Retention(RetentionPolicy.RUNTIME) @interface Zone { String value(); }
@Qualifier @Retention(RetentionPolicy.CLASS) @interface CompileOnly {}
@Qualifier("fixed") @Retention(RetentionPolicy.RUNTIME) @interface Fixed {}
@Qualifier @Retention(RetentionPolicy.RUNTIME) @interface Opaque { Class<?> value(); }
interface PrimitiveService {}
interface FactoryService {}
@Zone("type") class Impl implements FactoryService {}
class Config {
 @Bean @Mode PrimitiveService defaults(){return null;}
 @Bean @Primary @Mode(enabled=false,limit=3) PrimitiveService other(){return null;}
 @Bean Impl typeBean(){return null;}
 @Bean @Zone("method") Impl methodBean(){return null;}
}
class Consumer {
 @Autowired @Mode PrimitiveService defaults;
 @Autowired @Mode(enabled=false,limit=3) PrimitiveService explicit;
 @Autowired(required=false) @Mode(limit=9) PrimitiveService absent;
 @Autowired @Zone("type") FactoryService type;
 @Autowired @Zone("method") FactoryService method;
 @Autowired @CompileOnly PrimitiveService compileOnly;
 @Autowired @Fixed PrimitiveService fixed;
 @Autowired @Opaque(Impl.class) PrimitiveService unsupported;
}
"#,
        );
        let file = fx.file_by_path("/p/Fixture.java");
        let markers = super::bean_markers(&fx.db, file.source);
        let actual: Vec<_> = markers
            .iter()
            .filter(|m| m.direction == super::BeanMarkerDirection::ToBean)
            .map(|m| {
                assert_eq!(m.targets.len(), 1, "{m:?}");
                (
                    m.name.as_str(),
                    m.targets[0].label.split(" · ").next().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                ("defaults", "defaults"),
                ("explicit", "other"),
                ("type", "typeBean"),
                ("method", "methodBean"),
                ("compileOnly", "other")
            ]
        );
    }

    #[test]
    fn custom_qualifiers_match_resolved_enum_constants_and_defaults() {
        let fx = test_fixture::fixture(
            r#"
//- /java/lang/annotation/Retention.java
package java.lang.annotation; public @interface Retention { RetentionPolicy value(); }
//- /java/lang/annotation/RetentionPolicy.java
package java.lang.annotation; public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
//- /org/springframework/beans/factory/annotation/Qualifier.java
package org.springframework.beans.factory.annotation;
public @interface Qualifier { String value() default ""; }
//- /org/springframework/beans/factory/annotation/Autowired.java
package org.springframework.beans.factory.annotation;
public @interface Autowired { boolean required() default true; }
//- /org/springframework/context/annotation/Bean.java
package org.springframework.context.annotation;
public @interface Bean { String[] value() default {}; String[] name() default {}; }
//- /org/springframework/context/annotation/Primary.java
package org.springframework.context.annotation;
public @interface Primary {}
//- /org/springframework/stereotype/Component.java
package org.springframework.stereotype;
public @interface Component { String value() default ""; }
//- /q/Region.java
package q;
public enum Region { EAST, WEST, NORTH; public static final Region ALIAS = EAST; }
//- /other/Region.java
package other; public enum Region { EAST, WEST }
//- /q/Mode.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
import static q.Region.EAST;
@Qualifier @Retention(RetentionPolicy.RUNTIME)
public @interface Mode { Region region() default EAST; boolean enabled() default true; }
//- /q/Location.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME)
public @interface Location { Region value(); }
//- /q/Existing.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME)
public @interface Existing { String value(); int count() default 2; boolean enabled() default true; }
//- /p/Beans.java
package p;
import q.*;
import org.springframework.stereotype.Component;
import org.springframework.context.annotation.*;
interface Service {}
interface FactoryService {}
interface AmbiguousService {}
interface ControlService {}
@Component @Existing("stable") class Stable implements ControlService {}
@Component @Existing(value="stable", count=3, enabled=false) @Primary class Alternate implements ControlService {}
@Component @Mode(region=Region.WEST) class First implements AmbiguousService {}
@Component @Mode(region=Region.WEST) class Second implements AmbiguousService {}
@Component @Mode class East implements Service {}
@Component @Mode(region=Region.WEST) @Primary class West implements Service {}
@Component @Mode(enabled=false) class Disabled implements Service {}
@Component @Location(Region.NORTH) class North implements Service {}
@Mode(region=Region.NORTH) class FactoryImpl implements FactoryService {}
class Config {
 @Bean FactoryImpl inherited(){return null;}
 @Bean @Mode(region=Region.WEST) FactoryImpl override(){return null;}
}
//- /p/Consumer.java
package p;
import q.*;
import static q.Region.EAST;
import org.springframework.beans.factory.annotation.Autowired;
@Component class Consumer {
 @Autowired @Mode Service defaults;
 @Autowired @Mode(region=EAST) Service imported;
 @Autowired @Mode(region=q.Region.EAST) Service qualified;
 @Autowired @Mode(region=Region.WEST) Service west;
 @Autowired @Mode(region=Region.EAST, enabled=false) Service disabled;
 @Autowired @Location(Region.NORTH) Service north;
 @Autowired @Mode(region=Region.NORTH) FactoryService inherited;
 @Autowired @Mode(region=Region.WEST) FactoryService override;
 @Autowired @Mode(region=Region.ALIAS) Service nonEnumField;
 @Autowired @Mode(region=other.Region.EAST) Service wrongEnum;
 @Autowired @Mode(region=Region.MISSING) Service unknown;
 @Autowired @Mode(region=Region.NORTH) Service absent;
 Region instance = Region.EAST;
 @Autowired @Mode(region=instance.EAST) Service objectQualified;
 @Autowired @Mode(region=Region.WEST) AmbiguousService ambiguous;
 @Autowired @Mode(region=Region.WEST) AmbiguousService[] multiple;
 @Autowired @Existing("stable") ControlService stable;
 @Autowired @Existing(value="stable", count=3, enabled=false) ControlService alternate;
}
//- /p/AmbiguousImport.java
package p;
import q.Mode;
import static q.Region.EAST;
import static other.Region.EAST;
import org.springframework.beans.factory.annotation.Autowired;
class AmbiguousImport {
 @Autowired @Mode(region=EAST) Service ambiguousImport;
}
"#,
        );
        let file = fx.file_by_path("/p/Consumer.java");
        let markers = super::bean_markers(&fx.db, file.source);
        let mut actual: Vec<_> = markers
            .iter()
            .filter(|m| {
                m.direction == super::BeanMarkerDirection::ToBean
                    && !matches!(m.name.as_str(), "ambiguous" | "multiple")
            })
            .map(|m| {
                assert_eq!(m.targets.len(), 1, "{m:?}");
                assert!(m.targets[0].resolved, "{m:?}");
                (
                    m.name.as_str(),
                    m.targets[0].label.split(" · ").next().unwrap(),
                )
            })
            .collect();
        actual.sort_unstable();
        assert_eq!(
            actual,
            [
                ("alternate", "alternate"),
                ("defaults", "east"),
                ("disabled", "disabled"),
                ("imported", "east"),
                ("inherited", "inherited"),
                ("north", "north"),
                ("override", "override"),
                ("qualified", "east"),
                ("stable", "stable"),
                ("west", "west"),
            ]
        );
        for (name, resolved) in [("ambiguous", false), ("multiple", true)] {
            let marker = markers
                .iter()
                .find(|m| m.name == name && m.direction == super::BeanMarkerDirection::ToBean)
                .unwrap_or_else(|| panic!("{name}: {markers:?}"));
            let mut labels: Vec<_> = marker
                .targets
                .iter()
                .map(|target| {
                    assert_eq!(target.resolved, resolved);
                    target.label.split(" · ").next().unwrap()
                })
                .collect();
            labels.sort_unstable();
            assert_eq!(labels, ["first", "second"], "{name}");
        }
        let ambiguous = fx.file_by_path("/p/AmbiguousImport.java");
        assert!(!super::bean_markers(&fx.db, ambiguous.source)
            .iter()
            .any(|m| m.direction == super::BeanMarkerDirection::ToBean));
    }

    #[test]
    fn spring_enum_qualifiers_resolve_only_proven_static_on_demand_constants() {
        let fx = test_fixture::fixture(
            r#"
//- /java/lang/Object.java
package java.lang; public class Object {}
//- /java/lang/Enum.java
package java.lang; public abstract class Enum<E extends Enum<E>> {}
//- /java/lang/String.java
package java.lang; public final class String {}
//- /java/lang/annotation/Annotation.java
package java.lang.annotation; public interface Annotation {}
//- /java/lang/annotation/Retention.java
package java.lang.annotation; public @interface Retention { RetentionPolicy value(); }
//- /java/lang/annotation/RetentionPolicy.java
package java.lang.annotation; public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
//- /org/springframework/beans/factory/annotation/Qualifier.java
package org.springframework.beans.factory.annotation; public @interface Qualifier { String value() default ""; }
//- /org/springframework/beans/factory/annotation/Autowired.java
package org.springframework.beans.factory.annotation; public @interface Autowired {}
//- /org/springframework/stereotype/Component.java
package org.springframework.stereotype; public @interface Component { String value() default ""; }
//- /q/Region.java
package q; public enum Region { EAST, WEST, NORTH }
//- /competing/VisibleBase.java
package competing; public class VisibleBase { public static final int EAST=1; }
//- /competing/Inherited.java
package competing; public class Inherited extends VisibleBase {}
//- /competing/Hidden.java
package competing; public class Hidden { private static final int EAST=1; static final int WEST=2; protected static final int NORTH=3; }
//- /competing/OtherBase.java
package competing; public class OtherBase { public static final int SOUTH=1; }
//- /competing/NoConflict.java
package competing; public class NoConflict extends OtherBase {}
//- /competing/Instance.java
package competing; public class Instance { public int EAST; }
//- /competing/Hides.java
package competing; public class Hides extends VisibleBase { public int EAST; }
//- /competing/Left.java
package competing; public interface Left { int EAST=1; }
//- /competing/Right.java
package competing; public interface Right { int EAST=2; }
//- /competing/Both.java
package competing; public class Both implements Left,Right {}
//- /competing/Incomplete.java
package competing; public class Incomplete extends Missing {}
//- /competing/CyclicA.java
package competing; public class CyclicA extends CyclicB {}
//- /competing/CyclicB.java
package competing; public class CyclicB extends CyclicA {}
//- /wild/Mode.java
package wild;
import static q.Region.*;
import static competing.NoConflict.*;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME)
public @interface Mode { q.Region region() default EAST; }
//- /wild/Service.java
package wild; public interface Service {}
//- /wild/Beans.java
package wild;
import static q.Region.*;
import org.springframework.stereotype.Component;
@Component @Mode class East implements Service {}
@Component @Mode(region=WEST) class West implements Service {}
@Component @Mode(region=NORTH) class North implements Service {}
//- /wild/Consumer.java
package wild;
import static q.Region.*;
import static q.Region.*;
import static competing.Hidden.*;
import static competing.NoConflict.*;
import static competing.Instance.*;
import static competing.Hides.*;
import org.springframework.beans.factory.annotation.Autowired;
class Consumer {
 @Autowired @Mode Service defaults;
 @Autowired @Mode(region=EAST) Service east;
 @Autowired @Mode(region=WEST) Service west;
 @Autowired @Mode(region=NORTH) Service north;
}
//- /wild/ExplicitWins.java
package wild;
import static q.Region.EAST;
import static competing.Inherited.*;
import org.springframework.beans.factory.annotation.Autowired;
class ExplicitWins { @Autowired @Mode(region=EAST) Service target; }
//- /wild/InheritedConflict.java
package wild;
import static q.Region.*;
import static competing.Inherited.*;
import org.springframework.beans.factory.annotation.Autowired;
class InheritedConflict { @Autowired @Mode(region=EAST) Service target; }
//- /wild/AmbiguousOwner.java
package wild;
import static q.Region.*;
import static competing.Both.*;
import org.springframework.beans.factory.annotation.Autowired;
class AmbiguousOwner { @Autowired @Mode(region=EAST) Service target; }
//- /wild/MissingOwner.java
package wild;
import static q.Region.*;
import static competing.DoesNotExist.*;
import org.springframework.beans.factory.annotation.Autowired;
class MissingOwner { @Autowired @Mode(region=EAST) Service target; }
//- /wild/IncompleteOwner.java
package wild;
import static q.Region.*;
import static competing.Incomplete.*;
import org.springframework.beans.factory.annotation.Autowired;
class IncompleteOwner { @Autowired @Mode(region=EAST) Service target; }
//- /wild/CyclicOwner.java
package wild;
import static q.Region.*;
import static competing.CyclicA.*;
import org.springframework.beans.factory.annotation.Autowired;
class CyclicOwner { @Autowired @Mode(region=EAST) Service target; }
//- /wild/LexicalConflict.java
package wild;
import static q.Region.*;
import org.springframework.beans.factory.annotation.Autowired;
class LexicalConflict extends competing.VisibleBase { @Autowired @Mode(region=EAST) Service target; }
//- /wild/LexicalIncomplete.java
package wild;
import static q.Region.*;
import org.springframework.beans.factory.annotation.Autowired;
class LexicalIncomplete extends Missing { @Autowired @Mode(region=EAST) Service target; }
//- /competing/SamePackageProtected.java
package competing;
import static q.Region.*;
import static competing.Hidden.*;
import org.springframework.beans.factory.annotation.Autowired;
class SamePackageProtected { @Autowired @wild.Mode(region=NORTH) wild.Service target; }
"#,
        );
        let targets = |path: &str| {
            let file = fx.file_by_path(path);
            let markers = super::bean_markers(&fx.db, file.source);
            let mut actual: Vec<_> = markers
                .iter()
                .filter(|m| m.direction == super::BeanMarkerDirection::ToBean)
                .map(|m| {
                    assert_eq!(m.targets.len(), 1, "{m:?}");
                    assert!(m.targets[0].resolved, "{m:?}");
                    (
                        m.name.to_string(),
                        m.targets[0].label.split(" · ").next().unwrap().to_owned(),
                    )
                })
                .collect();
            actual.sort_unstable();
            actual
        };
        assert_eq!(
            targets("/wild/Consumer.java"),
            [
                ("defaults".into(), "east".into()),
                ("east".into(), "east".into()),
                ("north".into(), "north".into()),
                ("west".into(), "west".into())
            ]
        );
        assert_eq!(
            targets("/wild/ExplicitWins.java"),
            [("target".into(), "east".into())]
        );
        for path in [
            "/wild/InheritedConflict.java",
            "/wild/AmbiguousOwner.java",
            "/wild/MissingOwner.java",
            "/wild/IncompleteOwner.java",
            "/wild/CyclicOwner.java",
            "/wild/LexicalConflict.java",
            "/wild/LexicalIncomplete.java",
            "/competing/SamePackageProtected.java",
        ] {
            assert!(targets(path).is_empty(), "{path}");
        }
    }

    #[test]
    fn spring_enum_wildcards_remain_conservative_in_named_modules() {
        use base_db::{salsa::Setter, workspace, FileEntry, FileKind, ModuleId, SourceRootKind};
        use std::sync::Arc;

        let mut fx = test_fixture::fixture(
            r#"
//- /named/module-info.java
module sample {}
//- /java/lang/Object.java
package java.lang; public class Object {}
//- /java/lang/Enum.java
package java.lang; public abstract class Enum<E extends Enum<E>> {}
//- /java/lang/String.java
package java.lang; public final class String {}
//- /java/lang/annotation/Annotation.java
package java.lang.annotation; public interface Annotation {}
//- /java/lang/annotation/Retention.java
package java.lang.annotation; public @interface Retention { RetentionPolicy value(); }
//- /java/lang/annotation/RetentionPolicy.java
package java.lang.annotation; public enum RetentionPolicy { SOURCE, CLASS, RUNTIME }
//- /org/springframework/beans/factory/annotation/Qualifier.java
package org.springframework.beans.factory.annotation; public @interface Qualifier { String value() default ""; }
//- /org/springframework/beans/factory/annotation/Autowired.java
package org.springframework.beans.factory.annotation; public @interface Autowired {}
//- /org/springframework/stereotype/Component.java
package org.springframework.stereotype; public @interface Component { String value() default ""; }
//- /q/Region.java
package q; public enum Region { EAST }
//- /q/Mode.java
package q;
import java.lang.annotation.*;
import org.springframework.beans.factory.annotation.Qualifier;
@Qualifier @Retention(RetentionPolicy.RUNTIME)
public @interface Mode { Region region() default Region.EAST; }
//- /demo/Service.java
package demo; public interface Service {}
//- /demo/Beans.java
package demo;
import q.*;
import org.springframework.stereotype.Component;
@Component @Mode(region=Region.EAST) class East implements Service {}
//- /named/demo/Consumer.java
package demo;
import static q.Region.*;
import org.springframework.beans.factory.annotation.Autowired;
class Consumer { @Autowired @q.Mode(region=EAST) Service target; }
//- /named/demo/ExplicitConsumer.java
package demo;
import static q.Region.EAST;
import org.springframework.beans.factory.annotation.Autowired;
class ExplicitConsumer { @Autowired @q.Mode(region=EAST) Service target; }
//- /other-window/module-info.java
// Descriptor is incomplete and unowned in the shared daemon.
//- /ordinary/demo/OtherModule.java
package demo;
import static q.Region.*;
import org.springframework.beans.factory.annotation.Autowired;
class OtherModule { @Autowired @q.Mode(region=EAST) Service target; }
"#,
        );
        let consumer = fx.file_by_path("/named/demo/Consumer.java").source;
        let explicit = fx.file_by_path("/named/demo/ExplicitConsumer.java").source;
        let descriptor = fx.file_by_path("/named/module-info.java").source;
        let other = fx.file_by_path("/ordinary/demo/OtherModule.java").source;
        // An unrelated named or incomplete descriptor in another directory
        // must not affect a loose file's qualifier markers.
        assert!(!super::qualifier_wildcard_needs_module_visibility(
            &fx.db, other
        ));
        assert!(super::bean_markers(&fx.db, other).iter().any(|marker| {
            marker.direction == super::BeanMarkerDirection::ToBean
                && marker.targets.len() == 1
                && marker.targets[0].resolved
        }));
        assert!(!super::bean_markers(&fx.db, consumer)
            .iter()
            .any(|marker| marker.direction == super::BeanMarkerDirection::ToBean));
        let markers = super::bean_markers(&fx.db, explicit);
        assert!(markers.iter().any(|marker| {
            marker.direction == super::BeanMarkerDirection::ToBean
                && marker.targets.len() == 1
                && marker.targets[0].resolved
        }));
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        for (source, module) in [(descriptor, 0), (consumer, 0), (other, 1)] {
            files.insert(
                source.file_id(&fx.db),
                FileEntry {
                    source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(module)),
                        root: SourceRootKind::Main,
                    },
                },
            );
        }
        ws.set_files(&mut fx.db).to(Arc::new(files));
        // The still-unowned, incomplete descriptor belongs to a different
        // directory; it must not suppress a file with known module ownership.
        // The descriptor ownership check is file-based: an unrelated
        // ordinary classpath module is unaffected.
        assert!(super::qualifier_wildcard_needs_module_visibility(
            &fx.db, consumer
        ));
        assert!(!super::qualifier_wildcard_needs_module_visibility(
            &fx.db, other
        ));
    }

    #[test]
    fn explicit_spring_profiles_filter_in_application_context_and_preserve_unknown_mode() {
        use base_db::{
            salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, ModuleData,
            ModuleId, ProjectGraph, Scope, SourceRoot, SourceRootKind,
        };
        use std::{path::PathBuf, sync::Arc};

        let mut fx = test_fixture::fixture(
            r#"
//- /lib/src/org/springframework/context/annotation/Profile.java
package org.springframework.context.annotation;
public @interface Profile { String[] value(); }
//- /lib/src/fake/Profile.java
package fake;
public @interface Profile { String value(); }
//- /lib/src/demo/Beans.java
package demo;
import org.springframework.context.annotation.Profile;
@interface Component {}
@interface Configuration {}
@interface Bean {}
@interface Primary {}
interface Service {}
interface Choice {}
interface Overloaded {}
@Profile("dev") @interface DevMeta {}
@Component @Profile("prod") @DevMeta class MetaControl implements Service {}
@Configuration class OverloadConfig {
    @Bean @Profile("dev") Overloaded same(int x) { return null; }
    @Bean @Profile("prod") Overloaded same(String x) { return null; }
}
@Component @Profile("dev") class Dev implements Service {}
@Component @Profile("prod") class Prod implements Service {}
@Component @Profile("default") class DefaultService implements Service {}
@Component @Profile({"dev", "metrics"}) class AnyService implements Service {}
@Component @Profile("dev & !prod") class DevOnly implements Service {}
@Component @Profile("!(dev | prod)") class Neither implements Service {}
@Component @fake.Profile("never") class Fake implements Service {}
@Component @Profile(Unknown.PROFILE) class Unknown implements Service {
    static final String PROFILE = "never";
}
@Component @Profile("dev & prod | metrics") class Unsupported implements Service {}
@Component @Profile(value = "d" + "ev") class Concatenated implements Service {}
@Configuration @Profile("dev") class DevConfig {
    @Bean @Profile("metrics") Service metricBean() { return null; }
    @Bean Service devBean() { return null; }
}
@Component @Profile("prod") @Primary class ProdChoice implements Choice {}
@Component @Profile("dev") class DevChoice implements Choice {}
//- /app/src/demo/Consumer.java
package demo;
import java.util.List;
@interface Autowired {}
class Consumer {
    @Autowired List<Service> services;
    @Autowired Choice selected;
    @Autowired List<Overloaded> overloaded;
}
"#,
        );
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        for file in &fx.files {
            let module = if file.path.starts_with("/app/") { 1 } else { 0 };
            files.insert(
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: base_db::FileKind::Workspace {
                        module: Some(ModuleId(module)),
                        root: SourceRootKind::Main,
                    },
                },
            );
        }
        ws.set_files(&mut fx.db).to(Arc::new(files));
        let module = |name: &str, profiles, dependencies| ModuleData {
            name: name.to_owned(),
            root: PathBuf::from(format!("/{name}")),
            source_roots: vec![SourceRoot {
                path: PathBuf::from(format!("/{name}/src")),
                kind: SourceRootKind::Main,
            }],
            compilations: Default::default(),
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies,
            output_dirs: vec![],
            encoding: None,
            replaced_jars: vec![],
            repackaged_jars: vec![],
            artifact: None,
            spring_active_profiles: profiles,
            rules: Default::default(),
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let make_project = |profiles: Option<Vec<String>>| ProjectGraph {
            modules: vec![
                module("lib", Some(vec!["prod".into()]), vec![]),
                module(
                    "app",
                    profiles,
                    vec![Dependency {
                        target: DependencyTarget::Module(ModuleId(0)),
                        scope: Scope::Compile,
                    }],
                ),
            ],
            ..ProjectGraph::default()
        };
        let read = |fx: &test_fixture::Fixture, name: &str| {
            let file = fx.file_by_path("/app/src/demo/Consumer.java");
            let mut targets: Vec<String> = super::bean_markers(&fx.db, file.source)
                .iter()
                .filter(|marker| {
                    marker.name == name && marker.direction == super::BeanMarkerDirection::ToBean
                })
                .flat_map(|marker| marker.targets.iter())
                .map(|target| {
                    let text = base_db::source_file(&fx.db, target.file_id)
                        .unwrap()
                        .text(&fx.db);
                    text[usize::from(target.range.start())..usize::from(target.range.end())]
                        .to_owned()
                })
                .collect();
            targets.sort();
            targets
        };
        ws.set_project(&mut fx.db).to(Arc::new(make_project(None)));
        let all = read(&fx, "services");
        assert_eq!(
            all,
            [
                "AnyService",
                "Concatenated",
                "DefaultService",
                "Dev",
                "DevOnly",
                "Fake",
                "MetaControl",
                "Neither",
                "Prod",
                "Unknown",
                "Unsupported",
                "devBean",
                "metricBean",
            ]
        );
        assert_eq!(read(&fx, "selected"), ["ProdChoice"]);
        ws.set_project(&mut fx.db)
            .to(Arc::new(make_project(Some(vec!["dev".into()]))));
        assert_eq!(
            read(&fx, "services"),
            [
                "AnyService",
                "Concatenated",
                "Dev",
                "DevOnly",
                "Fake",
                "MetaControl",
                "Unknown",
                "Unsupported",
                "devBean",
            ]
        );
        assert_eq!(read(&fx, "selected"), ["DevChoice"]);
        assert_eq!(read(&fx, "overloaded"), ["same", "same"]);
        let mut shared = make_project(Some(vec!["dev".into()]));
        shared.modules[0].source_roots.push(SourceRoot {
            path: PathBuf::from("/app/src"),
            kind: SourceRootKind::Main,
        });
        ws.set_project(&mut fx.db).to(Arc::new(shared));
        assert_eq!(read(&fx, "services"), all, "conflicting shared source root");
        ws.set_project(&mut fx.db)
            .to(Arc::new(make_project(Some(vec![
                "dev".into(),
                "metrics".into(),
            ]))));
        assert!(read(&fx, "services").contains(&"metricBean".to_owned()));
        ws.set_project(&mut fx.db)
            .to(Arc::new(make_project(Some(vec![]))));
        assert_eq!(
            read(&fx, "services"),
            [
                "DefaultService",
                "Fake",
                "MetaControl",
                "Neither",
                "Unknown",
                "Unsupported",
            ]
        );
    }

    #[test]
    fn default_bean_names() {
        assert_eq!(decapitalize("OwnerService"), "ownerService");
        assert_eq!(decapitalize("URLParser"), "URLParser");
        assert_eq!(decapitalize("A"), "a");
        assert_eq!(decapitalize(""), "");
    }
}

crate::chunks::chunk_query!(
    annotation_types_chunk,
    file_annotation_types,
    Arc<Vec<(SmolStr, Vec<SmolStr>)>>
);
crate::chunks::chunk_query!(beans_chunk, file_beans, Arc<Vec<Bean>>);
crate::chunks::chunk_query!(
    injection_points_chunk,
    file_injection_points,
    Arc<Vec<InjectionPoint>>
);
