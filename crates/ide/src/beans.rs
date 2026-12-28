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

use std::{collections::HashMap, sync::Arc};

use base_db::{workspace, Db, FileId, FileKind, ModuleId, SourceFile, SourceRootKind};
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
        Some(FileKind::Workspace { module, root }) => (module, root == SourceRootKind::Test),
        _ => (None, false),
    }
}

fn has_annotation_text(text: &str, names: &[SmolStr]) -> bool {
    names.iter().any(|name| {
        text.match_indices('@')
            .any(|(i, _)| text[i + 1..].starts_with(name.as_str()))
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
    let text: &str = file.text(db);
    if !text.contains("@interface") {
        return Arc::new(Vec::new());
    }
    let root = base_db::parse_uncached(db, file).syntax_node();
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

/// `seeds`，加上工作区里（直接或间接）被它们标注的注解（都是简单名）。
pub(crate) fn composed_annotations(db: &dyn Db, seeds: &[&str]) -> Vec<SmolStr> {
    let mut res: Vec<SmolStr> = seeds.iter().map(SmolStr::new).collect();
    let mut decls = Vec::new();
    for (_, file) in workspace(db).files(db).workspace_files() {
        db.unwind_if_revision_cancelled();
        decls.extend(file_annotation_types(db, file).iter().cloned());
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

/// 让类成为 Bean 的注解：[`STEREOTYPES`]，加上工作区里（直接或间接）被它们标注的注解。
#[salsa::tracked(returns(clone))]
fn stereotypes(db: &dyn Db) -> Arc<Vec<SmolStr>> {
    Arc::new(composed_annotations(db, STEREOTYPES))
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

    fn resolve(&self, db: &dyn Db, file: SourceFile, class: ClassId) -> Ty {
        let scope = TypeScope {
            class: Some(class),
            method: self.method(db, class),
            in_class_header: self.owner == TypeOwner::Header,
            decl_limit: Some(self.decl_limit),
            ..TypeScope::file(file)
        };
        lower_type_ref(db, &scope, &self.ty)
    }
}

/// 类本身是不是 Bean（不含 `@Bean` 方法）。
fn class_syntax(
    decl: &ast::TypeDecl,
    list: &[(String, ast::Annotation)],
    stereotypes: &[SmolStr],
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
        primary: find(list, &["Primary"]).is_some(),
        only_spring_data,
    })
}

fn bean_methods(db: &dyn Db, file: SourceFile, decl: &ast::TypeDecl) -> Vec<MethodSyntax> {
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
            primary: find(&method_annotations, &["Primary"]).is_some(),
            ty: TypeSyntax::new(db, file, &ret),
        });
    }
    res
}

/// 文件里声明 Bean 的类型（含 `@Bean` 方法所在的类型）。
#[salsa::tracked(returns(clone))]
fn file_bean_syntax(db: &dyn Db, file: SourceFile) -> Arc<Vec<BeanSyntax>> {
    let text: &str = file.text(db);
    let stereotypes = stereotypes(db);
    let maybe = text.contains("@Bean")
        || text.contains("@FeignClient")
        || text.contains("@Mapper")
        || (text.contains("interface") && text.contains("Repository"))
        || has_annotation_text(text, &stereotypes);
    if !maybe {
        return Arc::default();
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        let Some(binary_name) = sema.binary_name_of_decl(file, &decl) else {
            continue;
        };
        let class = class_syntax(&decl, &annotations(decl.syntax()), &stereotypes);
        let methods = bean_methods(db, file, &decl);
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
            res.push(Bean {
                def: Definition::Method(method_id),
                file_id,
                focus_range: method.focus_range,
                names: method.names.clone(),
                qualifiers: method.qualifiers.clone(),
                primary: method.primary,
                ty,
                module: None,
                test: false,
            });
        }
    }
    Arc::new(res)
}

/// 工作区里的全部 Bean 定义。
#[salsa::tracked(returns(clone))]
fn workspace_beans(db: &dyn Db) -> Arc<Vec<Bean>> {
    let files = workspace(db).files(db);
    let mut res = Vec::new();
    for (file_id, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        let found = file_beans(db, file);
        if found.is_empty() {
            continue;
        }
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
pub(crate) fn bean_classes(db: &dyn Db) -> Arc<Vec<ClassId>> {
    let mut classes: Vec<ClassId> = workspace_beans(db)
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
    let stereotypes = stereotypes(db);
    let maybe = ["@Autowired", "@Inject", "@Resource", "@Bean"]
        .iter()
        .any(|a| text.contains(a))
        || has_annotation_text(text, &stereotypes);
    if !maybe {
        return Arc::default();
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        let Some(binary_name) = sema.binary_name_of_decl(file, &decl) else {
            continue;
        };
        let mut collector = PointCollector {
            db,
            file,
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

/// 工作区里的全部注入点。
#[salsa::tracked(returns(clone))]
fn workspace_injection_points(db: &dyn Db) -> Arc<Vec<InjectionPoint>> {
    let files = workspace(db).files(db);
    let mut res = Vec::new();
    for (file_id, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        let found = file_injection_points(db, file);
        if found.is_empty() {
            continue;
        }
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
        return found;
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
    let beans = workspace_beans(db);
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
    let beans = workspace_beans(db);
    workspace_injection_points(db)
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
    let beans = workspace_beans(db);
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
        for point in workspace_injection_points(db).iter() {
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
        let beans = workspace_beans(db);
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
            let refs: Vec<_> = references::find_all_refs(&fx.db, position, false)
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
    fn default_bean_names() {
        assert_eq!(decapitalize("OwnerService"), "ownerService");
        assert_eq!(decapitalize("URLParser"), "URLParser");
        assert_eq!(decapitalize("A"), "a");
        assert_eq!(decapitalize(""), "");
    }
}
