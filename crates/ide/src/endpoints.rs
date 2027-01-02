//! Web 端点。
//!
//! 服务端：Spring MVC（`@RequestMapping`、`@GetMapping` …）和 JAX-RS（`@Path` + `@GET` …）。
//! 客户端：Spring Cloud OpenFeign 的 `@FeignClient` 接口（方法上是 Spring MVC 的映射注解）和
//! Spring 6 的 HTTP 接口（`@HttpExchange`、`@GetExchange` …）。
//!
//! 只看注解的写法，不依赖 Spring 的类在不在类路径上。服务端端点以 `GET /api/users/{id}` 的形式
//! 出现在工作区符号搜索里：查询里带 `/` 时按路径匹配。客户端方法按 HTTP 方法和路径匹配服务端端点
//! （路径变量 `{id}` / `{name:regex}` 当作通配），用于在两边之间跳转和查找引用。
//! `@FeignClient` 的服务名和某个模块的 `spring.application.name` 相同时，优先那个模块里的端点。

use std::{cell::OnceCell, sync::Arc};

use base_db::{workspace, Db, FileId, FileKind, ModuleId, SourceFile, WindowGroup, WindowScope};
use hir::Definition;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    navigation::{NavFile, NavigationTarget},
    SymbolKind,
};

/// 端点在哪一边。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Side {
    Server,
    /// `service`：`@FeignClient` 的 `name` / `value`，可能是 `${key:default}` 形式的占位符
    Client {
        service: Option<String>,
    },
}

/// 一个方法上的一个端点（同一个方法有几个 HTTP 方法或几条路径时有几个）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub(crate) file_id: FileId,
    pub(crate) module: Option<ModuleId>,
    pub(crate) side: Side,
    /// `GET`、`POST` …；没有限定 HTTP 方法时是 `ANY`
    pub(crate) verb: SmolStr,
    /// 规范化后的完整路径：以 `/` 开头，没有重复和结尾的 `/`
    pub(crate) path: String,
    pub(crate) class_name: Option<String>,
    pub(crate) method_name: SmolStr,
    /// 整个方法声明
    pub(crate) full_range: TextRange,
    /// 方法名
    pub(crate) focus_range: TextRange,
    /// 方法上映射注解里的字符串字面量（光标在这里也算在这个端点上）
    pub(crate) literals: Vec<TextRange>,
}

impl Endpoint {
    pub(crate) fn is_client(&self) -> bool {
        matches!(self.side, Side::Client { .. })
    }

    /// `GET /api/users/{id}`
    pub(crate) fn route(&self) -> String {
        format!("{} {}", self.verb, self.path)
    }

    fn contains(&self, offset: TextSize) -> bool {
        self.focus_range.contains_inclusive(offset)
            || self.literals.iter().any(|r| r.contains_inclusive(offset))
    }

    fn to_nav(&self) -> NavigationTarget {
        NavigationTarget {
            file: NavFile::Source(self.file_id),
            full_range: self.full_range,
            focus_range: self.focus_range,
            name: SmolStr::new(self.route()),
            kind: SymbolKind::Method,
            container: self.class_name.clone(),
            detail: Some(format!("{}()", self.method_name)),
            deprecated: false,
            key: None,
        }
    }

    /// 悬停里的一行：`` `GET /api/users/{id}` → `UserController.get()` ``
    fn describe(&self) -> String {
        match &self.class_name {
            Some(class) => format!("`{}` → `{class}.{}()`", self.route(), self.method_name),
            None => format!("`{}` → `{}()`", self.route(), self.method_name),
        }
    }
}

/// 注解的简单名和它的实参。
pub(crate) fn annotations(node: &SyntaxNode) -> Vec<(String, ast::Annotation)> {
    node.children()
        .find_map(ast::ModifierList::cast)
        .map(|list| {
            list.annotations()
                .filter_map(|a| {
                    let name = a.name()?.segments().last()?.to_string();
                    Some((name, a))
                })
                .collect()
        })
        .unwrap_or_default()
}

type StringEval<'a> = &'a dyn Fn(&ast::Expr) -> Option<String>;

/// 节点里的字符串值。整个属性值（或数组里的一个元素）是只由字符串字面量拼成的 `"/a" + "/b"`
/// 时它是一个值；有求值器时也求值常量表达式；别的表达式里的字面量各算一个。
fn string_literals(node: &SyntaxNode, eval: Option<StringEval<'_>>) -> Vec<String> {
    let mut res = Vec::new();
    let mut walk = node.preorder_with_tokens();
    while let Some(event) = walk.next() {
        match event {
            syntax::WalkEvent::Enter(syntax::NodeOrToken::Node(node)) => {
                let whole_value = !matches!(
                    node.kind(),
                    SyntaxKind::ARRAY_INITIALIZER | SyntaxKind::PAREN_EXPR
                ) && node
                    .ancestors()
                    .skip(1)
                    .find(|a| a.kind() != SyntaxKind::PAREN_EXPR)
                    .is_some_and(|a| {
                        matches!(
                            a.kind(),
                            SyntaxKind::ANNOTATION_ARG | SyntaxKind::ARRAY_INITIALIZER
                        )
                    });
                if let Some(text) = ast::Expr::cast(node)
                    .filter(|_| whole_value)
                    .and_then(|expr| literal_concat(&expr).or_else(|| eval.and_then(|f| f(&expr))))
                {
                    res.push(text);
                    walk.skip_subtree();
                }
            }
            syntax::WalkEvent::Enter(syntax::NodeOrToken::Token(token))
                if token.kind() == SyntaxKind::STRING_LITERAL =>
            {
                res.push(token.text().trim_matches('"').to_owned());
            }
            _ => {}
        }
    }
    res
}

/// `"/a" + ("/b" + "/c")` 拼出来的字符串；有一项不是字符串字面量就是 `None`。带转义的字面量
/// （包括 text block）也是 `None`：这里不按 Java 的规则解码，拼起来的原文可能是另一个转义。
pub(crate) fn literal_concat(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Literal(literal) => {
            let token = literal.token()?;
            let text = token.text();
            let inner = text.strip_prefix('"')?.strip_suffix('"')?;
            (token.kind() == SyntaxKind::STRING_LITERAL && !inner.contains(['\\', '"']))
                .then(|| inner.to_owned())
        }
        ast::Expr::ParenExpr(paren) => literal_concat(&paren.expr()?),
        ast::Expr::BinaryExpr(binary) if binary.op_kind() == Some(SyntaxKind::PLUS) => {
            Some(literal_concat(&binary.lhs()?)? + &literal_concat(&binary.rhs()?)?)
        }
        _ => None,
    }
}

fn literal_ranges(node: &SyntaxNode) -> Vec<TextRange> {
    node.descendants_with_tokens()
        .filter_map(|e| e.into_token())
        .filter(|t| t.kind() == SyntaxKind::STRING_LITERAL)
        .map(|t| t.text_range())
        .collect()
}

fn eval_constant_string(
    db: &dyn Db,
    file: SourceFile,
    decl: &ast::TypeDecl,
    class: &OnceCell<Option<hir::ClassId>>,
    expr: &ast::Expr,
) -> Option<String> {
    let class = (*class.get_or_init(|| {
        let sema = hir::Semantics::new(db);
        sema.class_of_decl(file, decl)
            .or_else(|| sema.local_class_of_decl(file, decl))
    }))?;
    let result = hir::infer_annotation_value(db, file, class, expr);
    match hir::strict_expr_constant(db, &result, expr.syntax()) {
        Ok(hir::Constant::Str(s)) => Some(s),
        Ok(hir::Constant::StrUtf16(units)) => Some(String::from_utf16_lossy(&units)),
        _ => None,
    }
}

/// 注解里这些属性（或不带名字的唯一实参）的字符串值。
pub(crate) fn attribute_strings(annotation: &ast::Annotation, keys: &[&str]) -> Vec<String> {
    attribute_strings_in(annotation, keys, None)
}

fn attribute_strings_in(
    annotation: &ast::Annotation,
    keys: &[&str],
    eval: Option<StringEval<'_>>,
) -> Vec<String> {
    let Some(args) = annotation.arg_list() else {
        return Vec::new();
    };
    let named: Vec<ast::AnnotationArg> = args.args().collect();
    if named.iter().all(|arg| arg.name_ref().is_none()) {
        return if keys.contains(&"value") {
            string_literals(args.syntax(), eval)
        } else {
            Vec::new()
        };
    }
    let mut res = Vec::new();
    for arg in &named {
        let key = arg.name_ref().map(|n| n.text().to_string());
        if key.as_deref().is_some_and(|k| keys.contains(&k)) {
            res.extend(string_literals(arg.syntax(), eval));
        }
    }
    res
}

/// 注解里的路径：`("/x")`、`(value = "/x")`、`(path = {"/x", "/y"})`。没写时是空串。
fn paths_of(
    annotation: &ast::Annotation,
    keys: &[&str],
    eval: Option<StringEval<'_>>,
) -> Vec<String> {
    let mut paths = attribute_strings_in(annotation, keys, eval);
    if paths.is_empty() {
        paths.push(String::new());
    }
    paths
}

/// `@RequestMapping(method = RequestMethod.POST)` 里的 HTTP 方法。
fn request_methods(annotation: &ast::Annotation) -> Vec<String> {
    let Some(args) = annotation.arg_list() else {
        return Vec::new();
    };
    args.args()
        .filter(|arg| arg.name_ref().is_some_and(|n| n.text() == "method"))
        .flat_map(|arg| {
            arg.syntax()
                .descendants()
                .filter_map(ast::NameRef::cast)
                .map(|n| n.text().to_string())
                .filter(|n| is_verb(n))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn is_verb(name: &str) -> bool {
    matches!(
        name,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
    )
}

/// URL 里的路径部分：`http://host:8080/api` → `/api`；不带协议的原样返回。
/// 含占位符的 URL（`${user.url}`）通常代表协议、主机和端口，不计入路径。
fn url_path(url: &str) -> String {
    if url.contains("${") {
        return String::new();
    }
    match url.split_once("://") {
        Some((_, rest)) => rest
            .find('/')
            .map_or(String::new(), |i| rest[i..].to_owned()),
        None => url.to_owned(),
    }
}

fn join_path(prefix: &str, path: &str) -> String {
    let joined = format!("/{}/{}", prefix.trim_matches('/'), path.trim_matches('/'));
    let mut out = String::new();
    for ch in joined.chars() {
        if ch == '/' && out.ends_with('/') {
            continue;
        }
        out.push(ch);
    }
    if out.len() > 1 {
        out.truncate(out.trim_end_matches('/').len());
    }
    out
}

pub(crate) fn spring_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GetMapping" => "GET",
        "PostMapping" => "POST",
        "PutMapping" => "PUT",
        "DeleteMapping" => "DELETE",
        "PatchMapping" => "PATCH",
        _ => return None,
    })
}

fn exchange_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GetExchange" => "GET",
        "PostExchange" => "POST",
        "PutExchange" => "PUT",
        "DeleteExchange" => "DELETE",
        "PatchExchange" => "PATCH",
        _ => return None,
    })
}

fn jaxrs_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        _ => return None,
    })
}

/// 一个方法上的映射：HTTP 方法、相对路径、注解里的字符串字面量。
#[derive(Default)]
struct Mapping {
    verbs: Vec<String>,
    paths: Vec<String>,
    literals: Vec<TextRange>,
}

impl Mapping {
    fn add(&mut self, verbs: Vec<String>, paths: Vec<String>, annotation: &ast::Annotation) {
        self.verbs.extend(verbs);
        self.paths = paths;
        self.literals.extend(literal_ranges(annotation.syntax()));
    }
}

/// Spring MVC 风格（服务端控制器和 Feign 客户端共用）的方法映射。
fn mvc_mapping(
    method_annotations: &[(String, ast::Annotation)],
    jaxrs: bool,
    eval: Option<StringEval<'_>>,
) -> Mapping {
    let mut mapping = Mapping::default();
    for (name, annotation) in method_annotations {
        if let Some(verb) = spring_verb(name) {
            mapping.add(
                vec![verb.to_owned()],
                paths_of(annotation, &["value", "path"], eval),
                annotation,
            );
        } else if name == "RequestMapping" {
            let mut verbs = request_methods(annotation);
            if verbs.is_empty() {
                verbs.push("ANY".to_owned());
            }
            mapping.add(
                verbs,
                paths_of(annotation, &["value", "path"], eval),
                annotation,
            );
        } else if !jaxrs {
            continue;
        } else if let Some(verb) = jaxrs_verb(name) {
            mapping.verbs.push(verb.to_owned());
        } else if name == "Path" {
            mapping.paths = paths_of(annotation, &["value"], eval);
            mapping.literals.extend(literal_ranges(annotation.syntax()));
        }
    }
    mapping
}

/// HTTP 接口的方法映射：`@GetExchange("/x")`、`@HttpExchange(method = "POST", url = "/x")`。
fn exchange_mapping(
    method_annotations: &[(String, ast::Annotation)],
    eval: Option<StringEval<'_>>,
) -> Mapping {
    let mut mapping = Mapping::default();
    for (name, annotation) in method_annotations {
        if let Some(verb) = exchange_verb(name) {
            mapping.add(
                vec![verb.to_owned()],
                paths_of(annotation, &["value", "url"], eval),
                annotation,
            );
        } else if name == "HttpExchange" {
            let mut verbs: Vec<String> = attribute_strings_in(annotation, &["method"], eval)
                .into_iter()
                .map(|m| m.to_uppercase())
                .filter(|m| is_verb(m))
                .collect();
            if verbs.is_empty() {
                verbs.push("ANY".to_owned());
            }
            mapping.add(
                verbs,
                paths_of(annotation, &["value", "url"], eval),
                annotation,
            );
        }
    }
    mapping
}

fn type_endpoints(db: &dyn Db, file: SourceFile, decl: &ast::TypeDecl, out: &mut Vec<Endpoint>) {
    let file_id = file.file_id(db);
    let class = OnceCell::new();
    let eval = |expr: &ast::Expr| eval_constant_string(db, file, decl, &class, expr);
    let class_annotations = annotations(decl.syntax());
    let find = |wanted: &str| {
        class_annotations
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, a)| a)
    };
    let is_interface = decl.syntax().kind() == SyntaxKind::INTERFACE_DECL;
    let request_mapping =
        find("RequestMapping").map(|a| paths_of(a, &["value", "path"], Some(&eval)));
    // Feign 客户端：url 的路径部分 + path 属性 + 类上的 `@RequestMapping`
    let feign = find("FeignClient").map(|feign| {
        let service = attribute_strings_in(feign, &["value", "name"], Some(&eval))
            .into_iter()
            .next();
        let url = attribute_strings_in(feign, &["url"], Some(&eval))
            .into_iter()
            .next();
        let path = attribute_strings_in(feign, &["path"], Some(&eval))
            .into_iter()
            .next();
        let base = join_path(
            &url_path(url.as_deref().unwrap_or("")),
            path.as_deref().unwrap_or(""),
        );
        let prefixes: Vec<String> = request_mapping
            .clone()
            .unwrap_or_else(|| vec![String::new()])
            .iter()
            .map(|p| join_path(&base, p))
            .collect();
        (service, prefixes)
    });
    let exchange = find("HttpExchange");
    let exchange_prefixes: Vec<String> = exchange
        .map(|a| paths_of(a, &["value", "url"], Some(&eval)))
        .unwrap_or_else(|| vec![String::new()])
        .iter()
        .map(|url| url_path(url))
        .collect();
    let server_prefixes: Vec<String> = request_mapping
        .or_else(|| find("Path").map(|a| paths_of(a, &["value"], Some(&eval))))
        .unwrap_or_else(|| vec![String::new()]);
    let class_name = decl.name().map(|n| n.text().to_string());
    let Some(body) = decl.body() else { return };
    for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else { continue };
        let method_annotations = annotations(method.syntax());
        let (side, prefixes, mut mapping) = if let Some((service, prefixes)) = &feign {
            let side = Side::Client {
                service: service.clone(),
            };
            (
                side,
                prefixes,
                mvc_mapping(&method_annotations, false, Some(&eval)),
            )
        } else {
            let mapping = if is_interface || exchange.is_some() {
                exchange_mapping(&method_annotations, Some(&eval))
            } else {
                Mapping::default()
            };
            if !mapping.verbs.is_empty() {
                (Side::Client { service: None }, &exchange_prefixes, mapping)
            } else if is_interface {
                // 带 Spring MVC / JAX-RS 映射的普通接口是"契约"：真正的端点在实现它的类上，
                // 继承它的 Feign 客户端调用这些端点（见 `contract_endpoints`）
                continue;
            } else {
                (
                    Side::Server,
                    &server_prefixes,
                    mvc_mapping(&method_annotations, true, Some(&eval)),
                )
            }
        };
        if mapping.verbs.is_empty() {
            continue;
        }
        if mapping.paths.is_empty() {
            mapping.paths.push(String::new());
        }
        for verb in &mapping.verbs {
            for prefix in prefixes {
                for path in &mapping.paths {
                    out.push(Endpoint {
                        file_id,
                        module: None,
                        side: side.clone(),
                        verb: SmolStr::new(verb),
                        path: join_path(prefix, path),
                        class_name: class_name.clone(),
                        method_name: SmolStr::new(name.text()),
                        full_range: method.syntax().text_range(),
                        focus_range: name.syntax().text_range(),
                        literals: mapping.literals.clone(),
                    });
                }
            }
        }
    }
}

/// 契约接口相关的类型：语法形状用于预筛选，跨文件链接时解析 Java 类型。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Role {
    /// 带 Spring MVC / JAX-RS 映射、没有 `@FeignClient` 的接口
    Contract,
    /// An unannotated interface may bridge a shared contract to a controller/client.
    ContractBridge,
    /// 实现接口的具体类（控制器、JAX-RS 资源类）
    Implementation,
    /// 抽象基类：具体子类继承它的处理方法（抽象类本身不会被注册成端点）
    Base,
    /// `@FeignClient` 接口：服务名和 url / path 拼出的前缀
    Feign {
        service: Option<String>,
        base: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MethodShape {
    name: SmolStr,
    params: usize,
    private_method: bool,
    static_method: bool,
    full_range: TextRange,
    focus_range: TextRange,
    /// 方法自己带的映射（`verbs` 为空表示没有）
    verbs: Vec<String>,
    paths: Vec<String>,
    literals: Vec<TextRange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SuperName {
    name: String,
    /// Only unqualified references without an explicit matching import can
    /// use the incomplete-model fallback. Never guess a qualified edge.
    allow_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TypeShape {
    name: String,
    declaration: syntax::SyntaxNodePtr,
    role: Role,
    /// `extends`：类是父类，接口是父接口
    extends: Vec<SuperName>,
    /// `implements` 的接口
    implements: Vec<SuperName>,
    /// 类型上的 `@RequestMapping` / `@Path`
    prefixes: Option<Vec<String>>,
    methods: Vec<MethodShape>,
}

impl TypeShape {
    /// `extends` 和 `implements` 里写到的类型（契约匹配用）。
    fn supers(&self) -> impl Iterator<Item = &SuperName> {
        self.extends.iter().chain(&self.implements)
    }

    fn contract_links(&self) -> impl Iterator<Item = &SuperName> {
        let extends = if self.is_class() {
            &[][..]
        } else {
            &self.extends[..]
        };
        extends.iter().chain(&self.implements)
    }

    fn is_class(&self) -> bool {
        matches!(self.role, Role::Base | Role::Implementation)
    }
}

fn type_shape(
    db: &dyn Db,
    file: SourceFile,
    decl: &ast::TypeDecl,
    explicit_imports: &FxHashSet<SmolStr>,
) -> Option<TypeShape> {
    let class = OnceCell::new();
    let eval = |expr: &ast::Expr| eval_constant_string(db, file, decl, &class, expr);
    let class_annotations = annotations(decl.syntax());
    let find = |wanted: &str| {
        class_annotations
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, a)| a)
    };
    let is_interface = decl.syntax().kind() == SyntaxKind::INTERFACE_DECL;
    let mut extends = Vec::new();
    let mut implements = Vec::new();
    for clause in decl.syntax().children() {
        let target = match clause.kind() {
            SyntaxKind::EXTENDS_CLAUSE => &mut extends,
            SyntaxKind::IMPLEMENTS_CLAUSE => &mut implements,
            _ => continue,
        };
        target.extend(
            clause
                .children()
                .filter_map(ast::ClassType::cast)
                .filter_map(|t| {
                    let name = t.name_ref()?.text();
                    Some(SuperName {
                        allow_fallback: t.qualifier().is_none()
                            && !explicit_imports.contains(&name),
                        name: name.to_string(),
                    })
                }),
        );
    }
    let prefixes = find("RequestMapping")
        .map(|a| paths_of(a, &["value", "path"], Some(&eval)))
        .or_else(|| find("Path").map(|a| paths_of(a, &["value"], Some(&eval))));
    let body = decl.body()?;
    let mut methods = Vec::new();
    for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else { continue };
        let mapping = mvc_mapping(&annotations(method.syntax()), true, Some(&eval));
        let modifiers = method.syntax().children().find_map(ast::ModifierList::cast);
        methods.push(MethodShape {
            name: SmolStr::new(name.text()),
            params: method.param_list().map_or(0, |l| l.params().count()),
            private_method: modifiers
                .as_ref()
                .is_some_and(|m| m.has(SyntaxKind::PRIVATE_KW)),
            static_method: modifiers
                .as_ref()
                .is_some_and(|m| m.has(SyntaxKind::STATIC_KW)),
            full_range: method.syntax().text_range(),
            focus_range: name.syntax().text_range(),
            verbs: mapping.verbs,
            paths: mapping.paths,
            literals: mapping.literals,
        });
    }
    let name = decl.name()?.text().to_string();
    let has_supers = !extends.is_empty() || !implements.is_empty();
    let has_mapping = prefixes.is_some() || methods.iter().any(|m| !m.verbs.is_empty());
    let role = if let Some(feign) = find("FeignClient") {
        if !has_supers {
            return None;
        }
        let service = attribute_strings_in(feign, &["value", "name"], Some(&eval))
            .into_iter()
            .next();
        let url = attribute_strings_in(feign, &["url"], Some(&eval))
            .into_iter()
            .next();
        let path = attribute_strings_in(feign, &["path"], Some(&eval))
            .into_iter()
            .next();
        let base = join_path(
            &url_path(url.as_deref().unwrap_or("")),
            path.as_deref().unwrap_or(""),
        );
        Role::Feign { service, base }
    } else if is_interface {
        if find("HttpExchange").is_some() {
            return None;
        }
        if methods.iter().any(|m| !m.verbs.is_empty()) {
            Role::Contract
        } else if has_supers {
            Role::ContractBridge
        } else {
            return None;
        }
    } else {
        let is_abstract = decl
            .syntax()
            .children()
            .find_map(ast::ModifierList::cast)
            .is_some_and(|m| m.has(SyntaxKind::ABSTRACT_KW));
        // 抽象基类本身不会被注册，但具体子类继承它的映射：没有父类型也没有可继承的映射时不用记。
        // 具体类没有父类型时只在它有映射（可能被别的类继承）时保留。
        if !has_supers && !has_mapping {
            return None;
        }
        // Feign 的降级实现也实现同一个接口，但不是服务端
        if !is_abstract && name.ends_with("Fallback") {
            return None;
        }
        if is_abstract {
            Role::Base
        } else {
            Role::Implementation
        }
    };
    Some(TypeShape {
        name,
        declaration: syntax::SyntaxNodePtr::new(decl.syntax()),
        role,
        extends,
        implements,
        prefixes,
        methods,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Scan {
    Workspace,
    SingleFile,
}

/// 一个文件里和契约接口有关的类型。
#[salsa::tracked(returns(clone))]
fn file_shapes(db: &dyn Db, file: SourceFile, scan: Scan) -> Arc<Vec<TypeShape>> {
    let text: &str = file.text(db);
    if !text.contains("implements")
        && !text.contains("extends")
        && !text.contains("Mapping")
        && !text.contains("@Path")
    {
        return Arc::new(Vec::new());
    }
    // 整个工作区扫描时不能把所有语法树留在内存里。单文件跳转和悬停则可以复用
    // 已有的 parse 查询，即使文件已不在增量重解析的旁路缓存里。
    let root = match scan {
        Scan::Workspace => base_db::parse_uncached(db, file),
        Scan::SingleFile => base_db::parse(db, file),
    }
    .syntax_node();
    let explicit_imports: FxHashSet<SmolStr> = root
        .children()
        .filter_map(ast::ImportDecl::cast)
        .filter(|import| !import.is_on_demand() && !import.is_module())
        .filter_map(|import| import.name()?.segments().last().cloned())
        .collect();
    Arc::new(
        root.descendants()
            .filter_map(ast::TypeDecl::cast)
            .filter_map(|decl| type_shape(db, file, &decl, &explicit_imports))
            .collect(),
    )
}

/// 一个文件里的类型形状，连同文件和所属模块。
type FileShapes = (FileId, Option<ModuleId>, Arc<Vec<TypeShape>>);

/// 一个端点的身份（不含类名）：同一条路由在同一个方法声明上只算一个。
type EndpointKey = (FileId, TextRange, SmolStr, String, bool);

fn endpoint_key(e: &Endpoint) -> EndpointKey {
    (
        e.file_id,
        e.focus_range,
        e.verb.clone(),
        e.path.clone(),
        e.is_client(),
    )
}

/// 契约接口和基类继承带来的端点。
///
/// 契约：实现接口的类上的方法是服务端端点（映射注解从接口继承），继承它的 Feign 客户端
/// 调用这些端点（客户端端点的位置就是契约里的方法声明）。
///
/// 继承：具体控制器沿父类链找到带映射的方法，用具体类的类级前缀生成端点。覆写不带映射时
/// 继承父类的映射，带映射时替换它，重载各算一个。
/// Resolve only shapes in the route prefilter, and only during workspace
/// endpoint discovery. `file_shapes` itself stays syntax-only for the
/// ordinary hover/navigation gates and the incremental shape cache.
struct ResolvedShape<'a> {
    file_id: FileId,
    module: Option<ModuleId>,
    shape: &'a TypeShape,
    class: Option<hir::ClassId>,
    supers: Vec<(hir::ClassId, SmolStr)>,
}

impl ResolvedShape<'_> {
    fn key(&self) -> (FileId, syntax::SyntaxNodePtr) {
        (self.file_id, self.shape.declaration)
    }

    fn has_resolved_name(&self, name: &str) -> bool {
        self.supers
            .iter()
            .any(|(_, resolved)| resolved.as_str() == name)
    }
}

fn resolve_route_shapes<'a>(
    db: &dyn Db,
    shapes: &'a [FileShapes],
    candidate_names: &FxHashSet<&str>,
) -> Vec<ResolvedShape<'a>> {
    let files = workspace(db).files(db);
    let mut resolved = Vec::new();
    for (file_id, module, file_shapes) in shapes {
        let source = files.get(*file_id).map(|entry| entry.source);
        // The related-route prefilter has already lowered item trees. Reuse
        // the declaration map to find exact identities (including local /
        // nested classes), without keeping or re-parsing an AST per shape.
        let source_map = source.map(|file| hir::source_map(db, file));
        for shape in file_shapes.iter() {
            db.unwind_if_revision_cancelled();
            let class = source.zip(source_map.as_ref()).and_then(|(file, map)| {
                let decl = map
                    .decls_in(shape.declaration.text_range())
                    .find_map(|(idx, ptr)| (ptr == shape.declaration).then_some(idx))?;
                let binary = hir::class_at_decl(db, file, decl)?;
                Some(hir::class_in_file(db, file, &binary))
            });
            let supers = class
                .filter(|_| {
                    shape
                        .supers()
                        .any(|link| candidate_names.contains(link.name.as_str()))
                })
                .map(|class| {
                    hir::direct_supers(db, class)
                        .iter()
                        .map(|id| {
                            let name = hir::class_header(db, *id)
                                .map(|header| header.name.clone())
                                .unwrap_or_else(|| {
                                    let binary = id.binary_name(db);
                                    SmolStr::new(
                                        binary.rsplit(['/', '$']).next().unwrap_or(&binary),
                                    )
                                });
                            (*id, name)
                        })
                        .collect()
                })
                .unwrap_or_default();
            resolved.push(ResolvedShape {
                file_id: *file_id,
                module: *module,
                shape,
                class,
                supers,
            });
        }
    }
    resolved
}

struct RouteShapeIndex<'a, 's> {
    by_class: FxHashMap<hir::ClassId, &'a ResolvedShape<'s>>,
    by_name: FxHashMap<&'s str, Vec<&'a ResolvedShape<'s>>>,
    unique_fallback: FxHashSet<&'s str>,
}

impl<'a, 's> RouteShapeIndex<'a, 's> {
    fn new(
        db: &dyn Db,
        shapes: &'a [ResolvedShape<'s>],
        workspace_files: &[(FileId, SourceFile)],
    ) -> Self {
        let mut by_class = FxHashMap::default();
        let mut by_name: FxHashMap<&'s str, Vec<&'a ResolvedShape<'s>>> = FxHashMap::default();
        for shape in shapes {
            if let Some(class) = shape.class {
                by_class.entry(class).or_insert(shape);
            }
            by_name
                .entry(shape.shape.name.as_str())
                .or_default()
                .push(shape);
        }
        // Only unresolved, unqualified links with one possible shape need
        // the old incomplete-model heuristic. Also count declarations that
        // were not route shapes, so an unrelated ordinary same-named class
        // or interface cannot silently turn into a route contract. Only use
        // the already scope-filtered files: a different daemon window must
        // not affect this window's incomplete-model fallback.
        let mut fallback_counts = FxHashMap::<&'s str, usize>::default();
        for shape in shapes {
            for link in shape.shape.supers() {
                if link.allow_fallback
                    && !shape.has_resolved_name(&link.name)
                    && by_name
                        .get(link.name.as_str())
                        .is_some_and(|candidates| candidates.len() == 1)
                {
                    fallback_counts.entry(link.name.as_str()).or_default();
                }
            }
        }
        if !fallback_counts.is_empty() {
            for &(_, file) in workspace_files {
                db.unwind_if_revision_cancelled();
                for class in &hir::item_tree(db, file).classes {
                    if let Some(count) = fallback_counts.get_mut(class.name.as_str()) {
                        *count += 1;
                    }
                }
            }
        }
        let unique_fallback = fallback_counts
            .into_iter()
            .filter_map(|(name, count)| (count <= 1).then_some(name))
            .collect();
        Self {
            by_class,
            by_name,
            unique_fallback,
        }
    }

    fn fallback(
        &self,
        shape: &ResolvedShape<'s>,
        link: &SuperName,
    ) -> Option<&'a ResolvedShape<'s>> {
        if !link.allow_fallback
            || shape.has_resolved_name(&link.name)
            || !self.unique_fallback.contains(link.name.as_str())
        {
            return None;
        }
        self.by_name.get(link.name.as_str())?.first().copied()
    }

    fn direct_contracts(
        &self,
        shape: &ResolvedShape<'s>,
        allow_fallback: bool,
    ) -> Vec<&'a ResolvedShape<'s>> {
        let resolved = shape
            .supers
            .iter()
            .filter_map(|(id, _)| self.by_class.get(id).copied());
        let fallback = shape
            .shape
            .contract_links()
            .filter_map(|link| allow_fallback.then(|| self.fallback(shape, link)).flatten());
        resolved
            .chain(fallback)
            .filter(|candidate| {
                matches!(candidate.shape.role, Role::Contract | Role::ContractBridge)
            })
            .collect()
    }

    fn contracts(&self, shape: &ResolvedShape<'s>) -> Vec<&'a ResolvedShape<'s>> {
        let mut contracts = Vec::new();
        let mut seen = FxHashSet::default();
        // Traverse the resolved interface graph breadth-first. Keep the old
        // unique-source incomplete fallback for a direct mapped contract,
        // but never chase unresolved links through intermediate interfaces.
        let mut queue: std::collections::VecDeque<_> = self.direct_contracts(shape, false).into();
        while let Some(candidate) = queue.pop_front() {
            if seen.insert(candidate.key()) {
                contracts.push(candidate);
                queue.extend(self.direct_contracts(candidate, false));
            }
        }
        for candidate in self.direct_contracts(shape, true) {
            if candidate.shape.role == Role::Contract && seen.insert(candidate.key()) {
                contracts.push(candidate);
            }
        }
        contracts
    }

    fn parent(&self, shape: &ResolvedShape<'s>) -> Option<&'a ResolvedShape<'s>> {
        let parent = shape.shape.extends.first()?;
        shape
            .supers
            .iter()
            .filter(|(_, name)| name.as_str() == parent.name.as_str())
            .filter_map(|(id, _)| self.by_class.get(id).copied())
            .find(|candidate| candidate.shape.is_class())
            .or_else(|| {
                self.fallback(shape, parent)
                    .filter(|candidate| candidate.shape.is_class())
            })
    }
}

fn contract_endpoints(
    db: &dyn Db,
    shapes: &[FileShapes],
    workspace_files: &[(FileId, SourceFile)],
    out: &mut Vec<Endpoint>,
) {
    // Keep normal controllers and unrelated inheritance entirely on the
    // old syntax-only path. Simple names are only a conservative candidate
    // prefilter; every actual link below resolves Java class identity.
    let candidate_names: FxHashSet<&str> = shapes
        .iter()
        .flat_map(|(_, _, shapes)| shapes.iter())
        .filter(|shape| !matches!(shape.role, Role::Feign { .. }))
        .map(|shape| shape.name.as_str())
        .collect();
    if !shapes
        .iter()
        .flat_map(|(_, _, shapes)| shapes.iter())
        .flat_map(TypeShape::supers)
        .any(|link| candidate_names.contains(link.name.as_str()))
    {
        return;
    }
    let resolved = resolve_route_shapes(db, shapes, &candidate_names);
    let index = RouteShapeIndex::new(db, &resolved, workspace_files);
    // Feign 客户端：契约里的每个映射方法都是一个客户端端点，位置在契约的方法声明上
    for record in &resolved {
        let shape = record.shape;
        let Role::Feign { service, base } = &shape.role else {
            continue;
        };
        let contracts = index.contracts(record);
        let direct: FxHashSet<_> = index
            .direct_contracts(record, true)
            .into_iter()
            .map(ResolvedShape::key)
            .collect();
        let method_ids = std::cell::OnceCell::<FxHashMap<_, _>>::new();
        let id = |owner: &ResolvedShape<'_>, method: &MethodShape| {
            method_ids
                .get_or_init(|| {
                    std::iter::once(record)
                        .chain(contracts.iter().copied())
                        .map(|item| (item.key(), route_method_ids(db, item)))
                        .collect()
                })
                .get(&owner.key())?
                .get(&method.full_range)
                .copied()
        };
        for contract in &contracts {
            if contract.shape.role != Role::Contract {
                continue;
            }
            let Some(contract_prefixes) = nearest_contract_prefix(db, &contracts, contract) else {
                continue;
            };
            // The Spring Feign contract parser rejects inherited type-level
            // RequestMapping; do not invent a new transitive endpoint from
            // such a client. Retain existing direct-contract behavior.
            if !direct.contains(&contract.key())
                && contracts.iter().any(|owner| {
                    owner.shape.prefixes.is_some()
                        && (owner.key() == contract.key()
                            || contract_descends_from(db, owner, contract))
                })
            {
                continue;
            }
            let prefixes: Vec<String> = shape
                .prefixes
                .clone()
                .unwrap_or(contract_prefixes)
                .iter()
                .map(|p| join_path(base, p))
                .collect();
            let side = Side::Client {
                service: service.clone(),
            };
            for cm in contract
                .shape
                .methods
                .iter()
                .filter(|m| !m.verbs.is_empty() && !m.private_method && !m.static_method)
            {
                let shadowed = std::iter::once(record)
                    .chain(contracts.iter().copied())
                    .filter(|other| other.key() != contract.key())
                    .any(|other| {
                        other
                            .shape
                            .methods
                            .iter()
                            .filter(|m| {
                                !m.private_method && !m.static_method && same_arity_method(cm, m)
                            })
                            .any(|m| {
                                if contract_descends_from(db, contract, other) {
                                    return false;
                                }
                                let Some(root) = record.class else {
                                    return !direct.contains(&contract.key());
                                };
                                let Some(own) = id(contract, cm) else {
                                    return !direct.contains(&contract.key());
                                };
                                let Some(competing) = id(other, m) else {
                                    return !direct.contains(&contract.key());
                                };
                                // A closer redeclaration (even without a mapping) or
                                // unrelated competing signature can hide this Feign
                                // method. Do not guess reflection enumeration order.
                                route_overrides(db, root, competing).contains(&own)
                            })
                    });
                if shadowed {
                    continue;
                }
                push_endpoints(
                    out,
                    contract.file_id,
                    record.module,
                    side.clone(),
                    &shape.name,
                    cm,
                    cm,
                    &prefixes,
                    cm.literals.clone(),
                );
            }
        }
    }
    // 具体控制器：父类链上继承的方法
    let mut inherited = Vec::new();
    for shape in resolved
        .iter()
        .filter(|s| s.shape.role == Role::Implementation)
    {
        inherited_endpoints(db, &index, shape, &mut inherited);
    }
    if inherited.is_empty() {
        return;
    }
    // 同一个方法上同一条路由只留一个（不同子类、基类自己都算出来时）；具体子类的排在后面，
    // 优先于基类自己的那条（抽象类本身不会被注册）。
    let mut seen = FxHashSet::default();
    let mut kept = Vec::new();
    for endpoint in inherited.into_iter().rev() {
        if seen.insert(endpoint_key(&endpoint)) {
            kept.push(endpoint);
        }
    }
    let keys: FxHashSet<EndpointKey> = kept.iter().map(endpoint_key).collect();
    out.retain(|e| !keys.contains(&endpoint_key(e)));
    out.extend(kept);
}

/// 父类链：自己、父类、祖父类……（按声明身份防环），连同每个声明所在的文件。
fn class_chain<'a, 's>(
    index: &RouteShapeIndex<'a, 's>,
    shape: &'a ResolvedShape<'s>,
) -> Vec<&'a ResolvedShape<'s>> {
    let mut chain = vec![shape];
    let mut seen = FxHashSet::default();
    seen.insert(shape.key());
    let mut current = shape;
    while let Some(next) = index.parent(current) {
        if !seen.insert(next.key()) {
            break;
        }
        chain.push(next);
        current = next;
    }
    chain
}

/// Exact source declaration identity, using the already lowered declaration map.
fn route_method_ids(
    db: &dyn Db,
    record: &ResolvedShape<'_>,
) -> FxHashMap<TextRange, hir::MethodId> {
    let Some(class) = record.class else {
        return FxHashMap::default();
    };
    let Some(data) = hir::class_data(db, class) else {
        return FxHashMap::default();
    };
    let Some(file) = workspace(db)
        .files(db)
        .get(record.file_id)
        .map(|entry| entry.source)
    else {
        return FxHashMap::default();
    };
    let map = hir::source_map(db, file);
    data.methods
        .iter()
        .enumerate()
        .filter_map(|(idx, method)| {
            let ptr = map.get(method.decl?)?;
            Some((
                ptr.text_range(),
                hir::MethodId {
                    class,
                    idx: idx as u32,
                },
            ))
        })
        .collect()
}

/// An inherited implementation may satisfy a contract introduced by the
/// concrete controller, not by the class declaring that method. Compare its
/// parameters as seen from the controller before using Java override rules.
fn route_overrides(
    db: &dyn Db,
    root: hir::ClassId,
    method: hir::MethodId,
) -> FxHashSet<hir::MethodId> {
    use ide_db::overrides::{self, OverrideSource};
    let matches = if root == method.class {
        overrides::overridden_methods(db, method)
    } else {
        let Some(decl) = hir::method_data(db, method) else {
            return FxHashSet::default();
        };
        if decl.flags.visibility() == hir::Visibility::Package {
            let same_package = |class: hir::ClassId| {
                let binary = class.binary_name(db);
                binary
                    .rsplit_once('/')
                    .map(|(package, _)| package.to_owned())
            };
            if same_package(root) != same_package(method.class) {
                return FxHashSet::default();
            }
        }
        let root_ty = hir::this_ty(db, root);
        let platform = hir::Platform::of_class(db, root);
        let Some(args) = hir::member_super_tys(db, platform, &root_ty)
            .into_iter()
            .find_map(|ty| {
                if let hir::Ty::Class(class, args) = ty {
                    (class == method.class).then_some(args)
                } else {
                    None
                }
            })
        else {
            return FxHashSet::default();
        };
        let subst = hir::Subst::for_class(db, platform, method.class, &args);
        let erase = overrides::raw_inherited_from_ty(db, &root_ty).contains(&method.class);
        let signature = hir::method_sig(db, method);
        let params: Vec<_> = signature
            .params
            .iter()
            .map(|param| overrides::erase_if(db, platform, param.subst(&subst), erase))
            .collect();
        overrides::overridden_methods_of(
            db,
            &OverrideSource {
                root: &root_ty,
                class: root,
                root_is_self: true,
                name: &decl.name,
                params: &params,
                n_type_params: decl.type_params.len(),
                method: Some(method),
                is_anonymous: false,
            },
        )
    };
    matches
        .methods
        .into_iter()
        .map(|m| m.method)
        .filter(|id| *id != method)
        .collect()
}

/// Declaration ancestry is checked only when two actual interface shapes
/// compete for a route or type-level prefix.
fn contract_descends_from(
    db: &dyn Db,
    child: &ResolvedShape<'_>,
    ancestor: &ResolvedShape<'_>,
) -> bool {
    child
        .class
        .zip(ancestor.class)
        .is_some_and(|(child, ancestor)| {
            child != ancestor && hir::all_supers(db, child).contains(&ancestor)
        })
}

/// A nearer interface-level prefix overrides the method owner's prefix.
/// Incomparable conflicting prefixes have no reliable static winner.
fn nearest_contract_prefix(
    db: &dyn Db,
    contracts: &[&ResolvedShape<'_>],
    owner: &ResolvedShape<'_>,
) -> Option<Vec<String>> {
    let candidates: Vec<_> = contracts
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.shape.prefixes.is_some()
                && (candidate.key() == owner.key() || contract_descends_from(db, candidate, owner))
        })
        .collect();
    let mut nearest = candidates.iter().copied().filter(|candidate| {
        !candidates
            .iter()
            .any(|other| contract_descends_from(db, other, candidate))
    });
    let Some(first) = nearest.next() else {
        return Some(vec![String::new()]);
    };
    let prefixes = first.shape.prefixes.as_ref()?;
    nearest
        .all(|candidate| candidate.shape.prefixes.as_ref() == Some(prefixes))
        .then(|| prefixes.clone())
}

fn same_arity_method(a: &MethodShape, b: &MethodShape) -> bool {
    a.name == b.name && a.params == b.params
}

/// 具体控制器 `shape` 从父类链继承的端点：父类上带映射的方法、覆写继承的映射、契约的映射。
fn inherited_endpoints<'a, 's>(
    db: &dyn Db,
    index: &RouteShapeIndex<'a, 's>,
    shape: &'a ResolvedShape<'s>,
    out: &mut Vec<Endpoint>,
) {
    let chain = class_chain(index, shape);
    let module = shape.module;
    // 最近的类级 `@RequestMapping`：子类优先，然后父类
    let prefix = chain
        .iter()
        .find_map(|record| record.shape.prefixes.clone());
    let mut seen_contracts = FxHashSet::default();
    let implemented: Vec<_> = chain
        .iter()
        .flat_map(|record| index.contracts(record))
        .filter(|record| seen_contracts.insert(record.key()))
        .collect();
    if chain.len() == 1
        && !implemented
            .iter()
            .any(|contract| contract.shape.role == Role::Contract)
    {
        return;
    }
    // Ordinary inheritance with no potentially overriding declaration needs
    // no signature or source-method queries at all.
    let method_ids = std::cell::OnceCell::<FxHashMap<_, _>>::new();
    let id = |record: &ResolvedShape<'_>, method: &MethodShape| {
        method_ids
            .get_or_init(|| {
                chain
                    .iter()
                    .copied()
                    .chain(implemented.iter().copied())
                    .map(|record| (record.key(), route_method_ids(db, record)))
                    .collect()
            })
            .get(&record.key())?
            .get(&method.full_range)
            .copied()
    };
    let resolved_ancestors = std::cell::OnceCell::new();
    // Only an actual overriding declaration hides an ancestor method: same
    // arity overloads must remain independent route targets.
    let mut covered = FxHashSet::default();
    for (depth, current) in chain.iter().enumerate() {
        for method in &current.shape.methods {
            if covered.contains(&(current.key(), method.full_range)) {
                continue;
            }
            let ancestors = &chain[depth + 1..];
            let candidates = ancestors.iter().copied().chain(implemented.iter().copied());
            let has_candidate = !method.private_method
                && candidates.clone().any(|record| {
                    record.shape.methods.iter().any(|candidate| {
                        !candidate.private_method
                            && method.static_method == candidate.static_method
                            && (record.shape.is_class() || !candidate.verbs.is_empty())
                            && same_arity_method(method, candidate)
                    })
                });
            let matched = if has_candidate {
                shape
                    .class
                    .zip(id(current, method))
                    .map(|(root, own)| route_overrides(db, root, own))
                    .unwrap_or_default()
            } else {
                FxHashSet::default()
            };
            let matches = |record: &ResolvedShape<'_>, candidate: &MethodShape| {
                if method.private_method
                    || candidate.private_method
                    || method.static_method != candidate.static_method
                    || !same_arity_method(method, candidate)
                {
                    return false;
                }
                if id(record, candidate).is_some_and(|id| matched.contains(&id)) {
                    return true;
                }
                // The existing unique-source incomplete type heuristic can
                // still pair parameterless methods: no unresolved parameter
                // types can silently turn them into different overloads.
                method.params == 0
                    && record.class.is_none_or(|class| {
                        resolved_ancestors
                            .get_or_init(|| shape.class.map(|class| hir::all_supers(db, class)))
                            .as_ref()
                            .is_none_or(|known| !known.contains(&class))
                    })
            };
            let mut inherited = None;
            for record in ancestors {
                for candidate in &record.shape.methods {
                    if matches(record, candidate) {
                        covered.insert((record.key(), candidate.full_range));
                        if inherited.is_none() && !candidate.verbs.is_empty() {
                            inherited = Some(candidate);
                        }
                    }
                }
            }
            // 自己声明的映射由 `type_endpoints` 处理
            if depth == 0 && !method.verbs.is_empty() {
                continue;
            }
            if !method.verbs.is_empty() || inherited.is_some() {
                let mapping = inherited
                    .filter(|_| method.verbs.is_empty())
                    .unwrap_or(method);
                let prefixes = prefix.clone().unwrap_or_else(|| vec![String::new()]);
                push_endpoints(
                    out,
                    current.file_id,
                    module,
                    Side::Server,
                    &shape.shape.name,
                    method,
                    mapping,
                    &prefixes,
                    Vec::new(),
                );
            } else {
                let candidates: Vec<_> = implemented
                    .iter()
                    .filter_map(|contract| {
                        contract
                            .shape
                            .methods
                            .iter()
                            .find(|m| matches(contract, m) && !m.verbs.is_empty())
                            .map(|m| (*contract, m))
                    })
                    .collect();
                let mut selected: Option<(&MethodShape, Vec<String>)> = None;
                let mut conflict = false;
                for (contract, cm) in &candidates {
                    // The nearer mapped override wins; an unannotated
                    // override in an interface still inherits MVC metadata.
                    if candidates
                        .iter()
                        .any(|(other, _)| contract_descends_from(db, other, contract))
                    {
                        continue;
                    }
                    let Some(prefixes) = prefix
                        .clone()
                        .or_else(|| nearest_contract_prefix(db, &implemented, contract))
                    else {
                        conflict = true;
                        break;
                    };
                    if let Some((previous, previous_prefixes)) = &selected {
                        if previous.verbs != cm.verbs
                            || previous.paths != cm.paths
                            || previous_prefixes != &prefixes
                        {
                            conflict = true;
                            break;
                        }
                    } else {
                        selected = Some((*cm, prefixes));
                    }
                }
                if !conflict {
                    if let Some((cm, prefixes)) = selected {
                        push_endpoints(
                            out,
                            current.file_id,
                            module,
                            Side::Server,
                            &shape.shape.name,
                            method,
                            cm,
                            &prefixes,
                            Vec::new(),
                        );
                    }
                }
            }
        }
    }
}

/// `at`：端点所在的方法声明；`mapping`：映射来自的方法（契约里的）。
#[allow(clippy::too_many_arguments)]
fn push_endpoints(
    out: &mut Vec<Endpoint>,
    file_id: FileId,
    module: Option<ModuleId>,
    side: Side,
    class_name: &str,
    at: &MethodShape,
    mapping: &MethodShape,
    prefixes: &[String],
    literals: Vec<TextRange>,
) {
    let paths = if mapping.paths.is_empty() {
        vec![String::new()]
    } else {
        mapping.paths.clone()
    };
    for verb in &mapping.verbs {
        for prefix in prefixes {
            for path in &paths {
                out.push(Endpoint {
                    file_id,
                    module,
                    side: side.clone(),
                    verb: SmolStr::new(verb),
                    path: join_path(prefix, path),
                    class_name: Some(class_name.to_owned()),
                    method_name: at.name.clone(),
                    full_range: at.full_range,
                    focus_range: at.focus_range,
                    literals: literals.clone(),
                });
            }
        }
    }
}

/// 一个文件里的端点（`module` 还没有填）。
#[salsa::tracked(returns(clone))]
fn file_endpoints(db: &dyn Db, file: SourceFile) -> Arc<Vec<Endpoint>> {
    let text: &str = file.text(db);
    // 绝大多数文件没有端点：先按文本筛一遍，不解析
    if !text.contains("Mapping") && !text.contains("@Path") && !text.contains("Exchange") {
        return Arc::new(Vec::new());
    }
    let root = base_db::parse_uncached(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        type_endpoints(db, file, &decl, &mut res);
    }
    Arc::new(res)
}

/// 只筛选能提供 HTTP 方法的注解。类名中的 `Mapping` 和 `Exchange` 不必触发解析。
#[salsa::tracked(returns(clone))]
fn may_have_route_annotation(db: &dyn Db, file: SourceFile) -> bool {
    let text = file.text(db);
    // `@` 本身也可能是 Unicode 转义。拿不准的名字仍交给语法树判断。
    memchr::memchr2_iter(b'@', b'\\', text.as_bytes()).any(|at| {
        if text.as_bytes()[at] == b'\\' {
            let escaped = &text[at + 1..];
            return escaped.starts_with('u') && escaped.trim_start_matches('u').starts_with("0040");
        }
        let mut rest = &text[at + 1..];
        loop {
            rest = rest.trim_start();
            let name = rest
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                .next()
                .unwrap_or_default();
            if matches!(name, "RequestMapping" | "HttpExchange")
                || spring_verb(name).is_some()
                || jaxrs_verb(name).is_some()
                || exchange_verb(name).is_some()
            {
                return true;
            }
            let after = &rest[name.len()..];
            let mut tail = after.trim_start();
            // 普通注解后常跟行注释。仅当后面还可能有 `.` 时它才可能是限定名。
            while let Some(comment) = tail.strip_prefix("//") {
                let end = comment.find(['\n', '\r']).unwrap_or(comment.len());
                if comment[..end].contains("\\u") {
                    return true;
                }
                tail = comment[end..].trim_start();
            }
            if let Some(next) = tail.strip_prefix('.') {
                rest = next;
                continue;
            }
            return name.is_empty() && rest.starts_with('/')
                || tail.starts_with("/*")
                || tail.starts_with("\\u")
                // 只有紧挨着的才可能是名字的一部分；`@author 张三` 不是
                || after.as_bytes().first().is_some_and(|b| !b.is_ascii());
        }
    })
}

/// 具名类型的名字、父类和接口的简单名（和 [`TypeShape`] 一样取限定名的最后一段）。
type TypeSupers = (hir::Name, Option<hir::Name>, Vec<hir::Name>);

/// 文件里具名类型的继承关系。改方法体、字段、import、方法签名都不改变它。
#[salsa::tracked(returns(ref))]
fn file_type_supers(db: &dyn Db, file: SourceFile) -> Vec<TypeSupers> {
    let simple_name = |ty: &hir::TypeRef| match ty {
        hir::TypeRef::Path(segments) => Some(segments.last()?.name.clone()),
        _ => None,
    };
    hir::item_tree(db, file)
        .classes
        .iter()
        // 匿名类没有名字，也不会成为端点
        .filter(|class| !class.name.is_empty())
        .map(|class| {
            (
                class.name.clone(),
                class.superclass.as_ref().and_then(simple_name),
                class.interfaces.iter().filter_map(simple_name).collect(),
            )
        })
        .collect()
}

/// 工作区里有没有能被继承的路由：契约和继承来的路由最终都要有一个带映射的方法。注释、字符串里的
/// 例子不能触发全工程的继承扫描，用和生成端点相同的类型形状确认。
#[salsa::tracked(returns(copy))]
fn has_inheritable_route(db: &dyn Db, ws: base_db::Workspace) -> bool {
    ws.files(db).workspace_files().into_iter().any(|(_, file)| {
        db.unwind_if_revision_cancelled();
        may_have_route_annotation(db, file)
            && file_shapes(db, file, Scan::Workspace)
                .iter()
                .any(|s| s.methods.iter().any(|m| !m.verbs.is_empty()))
    })
}

/// [`contract_endpoints`] 可能用到的文件：带路由注解的，以及里面有类型（按简单名、直接或间接）
/// 继承它们的，再加上这些类型的父类（契约的方法可能由父类实现）。没有能被继承的路由时为空。
#[salsa::tracked(returns(clone))]
fn related_to_routes(db: &dyn Db, ws: base_db::Workspace) -> Arc<FxHashSet<SourceFile>> {
    if !has_inheritable_route(db, ws) {
        return Arc::default();
    }
    let mut related = FxHashSet::default();
    let mut names: Vec<&hir::Name> = Vec::new();
    let mut subtypes: FxHashMap<&hir::Name, Vec<&hir::Name>> = FxHashMap::default();
    let mut superclasses: FxHashMap<&hir::Name, Vec<&hir::Name>> = FxHashMap::default();
    let mut declared: FxHashMap<&hir::Name, Vec<SourceFile>> = FxHashMap::default();
    for (_, file) in ws.files(db).workspace_files() {
        db.unwind_if_revision_cancelled();
        let has_route = may_have_route_annotation(db, file);
        if has_route {
            related.insert(file);
        }
        for (name, superclass, interfaces) in file_type_supers(db, file) {
            if has_route {
                names.push(name);
            }
            for sup in superclass.iter().chain(interfaces) {
                subtypes.entry(sup).or_default().push(name);
            }
            if let Some(superclass) = superclass {
                superclasses.entry(name).or_default().push(superclass);
            }
            declared.entry(name).or_default().push(file);
        }
    }
    let mut seen: FxHashSet<&hir::Name> = names.iter().copied().collect();
    // 先往下找子类型，再从找到的全部类型往上找父类
    for next in [&subtypes, &superclasses] {
        while let Some(name) = names.pop() {
            for &other in next.get(name).into_iter().flatten() {
                if seen.insert(other) {
                    names.push(other);
                }
            }
        }
        names.extend(&seen);
    }
    related.extend(seen.iter().filter_map(|name| declared.get(name)).flatten());
    Arc::new(related)
}

/// 工作区里的全部端点（服务端和客户端）。
#[salsa::tracked(returns(clone))]
fn workspace_endpoints(db: &dyn Db) -> Arc<Vec<Endpoint>> {
    Arc::new(combine_endpoints(db, WindowScope::All))
}

/// 只用 `scope` 里的类型组合出来的端点：继承关系按简单名连，别的窗口里同名的接口、父类不能连进来。
#[salsa::tracked]
fn window_endpoints(
    db: &dyn Db,
    _ws: base_db::Workspace,
    scope: WindowScope,
) -> Arc<Vec<Endpoint>> {
    Arc::new(combine_endpoints(db, scope))
}

fn combine_endpoints(db: &dyn Db, scope: WindowScope) -> Vec<Endpoint> {
    let files = workspace(db).files(db);
    let mut workspace_files = files.workspace_files();
    workspace_files.retain(|(file_id, _)| scope.has_file(db, *file_id));
    let mut res = Vec::new();
    for &(file_id, file) in &workspace_files {
        db.unwind_if_revision_cancelled();
        if !may_have_route_annotation(db, file) {
            continue;
        }
        let found = file_endpoints(db, file);
        if found.is_empty() {
            continue;
        }
        let module = file_module(db, file_id);
        res.extend(found.iter().cloned().map(|mut e| {
            e.module = module;
            e
        }));
    }
    let related = related_to_routes(db, workspace(db));
    if !related.is_empty() {
        let mut shapes = Vec::new();
        for &(file_id, file) in &workspace_files {
            db.unwind_if_revision_cancelled();
            if !related.contains(&file) {
                continue;
            }
            let file_shapes = file_shapes(db, file, Scan::Workspace);
            if !file_shapes.is_empty() {
                shapes.push((file_id, file_module(db, file_id), file_shapes));
            }
        }
        contract_endpoints(db, &shapes, &workspace_files, &mut res);
    }
    res
}

/// `scope` 里的全部端点（服务端和客户端）。
fn endpoints_in(db: &dyn Db, scope: WindowScope) -> Arc<Vec<Endpoint>> {
    match scope {
        WindowScope::All => workspace_endpoints(db),
        _ => window_endpoints(db, workspace(db), scope).clone(),
    }
}

/// `scope` 里的全部服务端端点。
pub(crate) fn endpoints(db: &dyn Db, scope: WindowScope) -> Vec<NavigationTarget> {
    endpoints_in(db, scope)
        .iter()
        .filter(|e| !e.is_client())
        .map(Endpoint::to_nav)
        .collect()
}

/// 按路径（或 `GET /path`）搜索服务端端点。
pub(crate) fn search(
    db: &dyn Db,
    scope: WindowScope,
    query: &str,
    limit: usize,
) -> Vec<NavigationTarget> {
    let needle = query.trim().to_lowercase();
    let mut found: Vec<NavigationTarget> = endpoints(db, scope)
        .into_iter()
        .filter(|endpoint| endpoint.name.to_lowercase().contains(&needle))
        .collect();
    found.sort_by(|a, b| (a.name.len(), &a.name).cmp(&(b.name.len(), &b.name)));
    found.truncate(limit);
    found
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// 能匹配任意一段的路径段：路径变量、`*`、没法解析的占位符。
fn is_wildcard(segment: &str) -> bool {
    (segment.starts_with('{') && segment.ends_with('}')) || segment == "*" || segment.contains("${")
}

/// 两条路径能不能指向同一个端点。返回匹配的精确程度（越大越精确），不能匹配时返回 `None`。
fn match_score(a: &[&str], b: &[&str]) -> Option<u32> {
    match (a.split_first(), b.split_first()) {
        (None, None) => Some(0),
        // `/**` 匹配剩下的全部
        (Some((&"**", _)), _) | (_, Some((&"**", _))) => Some(0),
        (Some((x, rest_a)), Some((y, rest_b))) => {
            let score = match (is_wildcard(x), is_wildcard(y)) {
                (false, false) if x == y => 2,
                (false, false) => return None,
                (true, true) => 2,
                _ => 1,
            };
            Some(score + match_score(rest_a, rest_b)?)
        }
        _ => None,
    }
}

fn verbs_match(a: &str, b: &str) -> bool {
    a == b || a == "ANY" || b == "ANY"
}

/// 模块自己的 Spring 配置文件（`application*.yml` / `.properties`、`bootstrap*`）里和端点有关的项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModuleWebConfig {
    /// `spring.application.name`
    application_name: Option<String>,
    /// `server.servlet.context-path` 等：服务端路径的公共前缀
    context_path: Option<String>,
}

/// 每个模块（按编号）的 [`ModuleWebConfig`]。
#[salsa::tracked(returns(clone))]
fn module_web_configs(db: &dyn Db) -> Arc<Vec<ModuleWebConfig>> {
    let ws = workspace(db);
    let mut res = vec![ModuleWebConfig::default(); ws.project(db).modules.len()];
    let name_key = ide_db::spring::canonical("spring.application.name");
    let context_keys: Vec<String> = [
        "server.servlet.context-path",
        "spring.mvc.servlet.path",
        "spring.webflux.base-path",
    ]
    .iter()
    .map(|k| ide_db::spring::canonical(k))
    .collect();
    for resource in ws.resources(db).iter() {
        let spring_file =
            resource.name.starts_with("application") || resource.name.starts_with("bootstrap");
        let Some(slot) = resource.module.and_then(|m| res.get_mut(m.0 as usize)) else {
            continue;
        };
        if !spring_file || !ide_db::spring::is_config_name(&resource.name) {
            continue;
        }
        let mut properties = Vec::new();
        ide_db::spring::parse_resource(resource, &mut properties);
        for property in properties {
            let value = property.value.trim().trim_matches(['"', '\'']).to_owned();
            if value.is_empty() {
                continue;
            }
            let key = ide_db::spring::canonical(&property.key);
            if key == name_key && slot.application_name.is_none() {
                slot.application_name = Some(value);
            } else if context_keys.contains(&key) && slot.context_path.is_none() {
                slot.context_path = Some(value);
            }
        }
    }
    Arc::new(res)
}

/// `${key:default}` 形式的服务名：先在客户端模块的配置里找 `key`，找不到用默认值。
fn resolve_service(
    db: &dyn Db,
    client_module: Option<ModuleId>,
    group: WindowGroup,
    service: &str,
) -> String {
    let Some(inner) = service
        .trim()
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
    else {
        return service.trim().to_owned();
    };
    let (key, default) = inner.split_once(':').unwrap_or((inner, ""));
    let configured = ide_db::spring::config_properties(db, client_module, group)
        .into_iter()
        .find(|p| ide_db::spring::canonical(&p.key) == ide_db::spring::canonical(key))
        .map(|p| p.value);
    configured.unwrap_or_else(|| default.to_owned())
}

/// 某个客户端端点匹配的服务端端点，按精确程度只留最好的那些。
fn matching_servers(db: &dyn Db, scope: WindowScope, clients: &[&Endpoint]) -> Vec<Endpoint> {
    let all = endpoints_in(db, scope);
    let servers: Vec<&Endpoint> = all.iter().filter(|e| !e.is_client()).collect();
    if servers.is_empty() {
        return Vec::new();
    }
    let configs = module_web_configs(db);
    let mut res: Vec<(u32, Endpoint)> = Vec::new();
    for client in clients {
        let client_path = segments(&client.path);
        let mut found: Vec<(u32, &Endpoint)> = Vec::new();
        for server in &servers {
            if !verbs_match(&client.verb, &server.verb) {
                continue;
            }
            let direct = match_score(&client_path, &segments(&server.path));
            // 服务端配了 context-path 时客户端的路径通常带着它
            let with_context = server
                .module
                .and_then(|m| configs.get(m.0 as usize)?.context_path.as_deref())
                .and_then(|ctx| {
                    match_score(&client_path, &segments(&join_path(ctx, &server.path)))
                });
            if let Some(score) = direct.max(with_context) {
                found.push((score, server));
            }
        }
        // Feign 的服务名对上某个模块的 `spring.application.name` 时只看那个模块（和它依赖的模块）
        if let Side::Client {
            service: Some(service),
        } = &client.side
        {
            let service = resolve_service(
                db,
                client.module,
                crate::beans::group_of_id(db, client.file_id),
                service,
            );
            let preferred = service_modules(db, &service);
            if found
                .iter()
                .any(|(_, e)| e.module.is_some_and(|m| preferred.contains(&m)))
            {
                found.retain(|(_, e)| e.module.is_some_and(|m| preferred.contains(&m)));
            }
        }
        res.extend(found.into_iter().map(|(score, e)| (score, e.clone())));
    }
    let best = res.iter().map(|(score, _)| *score).max().unwrap_or(0);
    let mut seen = FxHashSet::default();
    res.into_iter()
        .filter(|(score, _)| *score == best)
        .map(|(_, e)| e)
        .filter(|e| seen.insert((e.file_id, e.focus_range)))
        .collect()
}

/// `spring.application.name` 是 `service` 的模块，加上它们依赖的模块（控制器可能在被依赖的模块里）。
fn service_modules(db: &dyn Db, service: &str) -> Vec<ModuleId> {
    if service.is_empty() {
        return Vec::new();
    }
    let project = workspace(db).project(db);
    let configs = module_web_configs(db);
    let mut res = Vec::new();
    for (idx, module) in project.modules.iter().enumerate() {
        let id = ModuleId(idx as u32);
        let name = configs.get(idx).and_then(|c| c.application_name.as_deref());
        if !name.is_some_and(|n| n.eq_ignore_ascii_case(service)) {
            continue;
        }
        res.push(id);
        for dependency in &module.dependencies {
            if let base_db::DependencyTarget::Module(dep) = dependency.target {
                res.push(dep);
            }
        }
    }
    res
}

/// 匹配某个服务端端点的客户端端点。
fn matching_clients(db: &dyn Db, scope: WindowScope, servers: &[&Endpoint]) -> Vec<Endpoint> {
    let all = endpoints_in(db, scope);
    let mut res = Vec::new();
    let mut seen = FxHashSet::default();
    for client in all.iter().filter(|e| e.is_client()) {
        if seen.contains(&(client.file_id, client.focus_range)) {
            continue;
        }
        // 先粗筛：HTTP 方法对得上、路径的段数对得上（或带 `**`）
        let rough = servers.iter().any(|s| {
            verbs_match(&client.verb, &s.verb)
                && (segments(&client.path).len() >= segments(&s.path).len()
                    || s.path.contains("**"))
        });
        if !rough {
            continue;
        }
        // 反过来算一遍客户端的匹配，保证两个方向的结果一致（服务名优先、只留最精确的）
        let matched = matching_servers(db, scope, &[client]);
        let hit = matched.iter().any(|server| {
            servers
                .iter()
                .any(|s| s.file_id == server.file_id && s.focus_range == server.focus_range)
        });
        if hit {
            seen.insert((client.file_id, client.focus_range));
            res.push(client.clone());
        }
    }
    res
}

/// 文件里的端点只来自它自己的映射（`file_endpoints`）和它里面契约相关类型的方法（`file_shapes`，
/// 见 `contract_endpoints`）。这里是这些方法的名字和映射字符串所在的范围：每个方法一个名字的范围，
/// 有映射字符串时再加一个从第一个到最后一个字符串的范围。
#[salsa::tracked(returns(clone))]
fn endpoint_ranges(db: &dyn Db, file: SourceFile) -> Arc<Vec<TextRange>> {
    let mut ranges = Vec::new();
    let mut push = |focus: TextRange, literals: &[TextRange]| {
        ranges.push(focus);
        let start = literals.iter().map(|r| r.start()).min();
        let end = literals.iter().map(|r| r.end()).max();
        if let (Some(start), Some(end)) = (start, end) {
            ranges.push(TextRange::new(start, end));
        }
    };
    // 同一个方法的端点（每个 HTTP 方法、前缀、路径各一个）挨在一起，范围和字面量都相同
    let mut last = None;
    for e in file_endpoints(db, file).iter() {
        if last.replace(e.focus_range) != Some(e.focus_range) {
            push(e.focus_range, &e.literals);
        }
    }
    // 只收 `contract_endpoints` 可能放端点的位置：契约里带映射的方法（客户端端点，连同映射字符串）
    // 和实现类 / 基类里不带映射的方法名；Feign 接口的端点都在契约文件里。
    // 没有父类型又没有映射的类型不会继承出端点，它的普通方法不必进闸门。
    for shape in file_shapes(db, file, Scan::SingleFile).iter() {
        let linked = shape.supers().next().is_some();
        for m in &shape.methods {
            match shape.role {
                Role::Contract if !m.verbs.is_empty() => push(m.focus_range, &m.literals),
                Role::Implementation | Role::Base if linked && m.verbs.is_empty() => {
                    push(m.focus_range, &[]);
                }
                _ => {}
            }
        }
    }
    Arc::new(ranges)
}

/// 文件所属的模块（端点带上它，匹配服务名和 context-path 时用）。
pub(crate) fn file_module(db: &dyn Db, file_id: FileId) -> Option<ModuleId> {
    match workspace(db).files(db).get(file_id).map(|entry| entry.kind) {
        Some(FileKind::Workspace { module, .. }) => module,
        _ => None,
    }
}

/// 文件自己声明的端点（`file_endpoints`）里满足 `hit` 的，补上模块。
/// 契约 / 父类推导出来的端点在别的文件里，这时返回空，由调用方决定要不要查整个工作区。
fn endpoints_in_file(
    db: &dyn Db,
    file: SourceFile,
    hit: impl Fn(&Endpoint) -> bool,
) -> Vec<Endpoint> {
    let module = file_module(db, file.file_id(db));
    file_endpoints(db, file)
        .iter()
        .filter(|e| hit(e))
        .cloned()
        .map(|mut e| {
            e.module = module;
            e
        })
        .collect()
}

/// 文件的端点范围里有没有 `hit` 的。没有时不必算整个工作区的端点：第一次在普通方法上悬停或
/// 跳转不再解析工作区的所有文件。`workspace_endpoints` 只看工作区文件，库源码直接跳过；这个检查
/// 不放进 `endpoint_ranges`，增删文件时各文件的范围不用重算。
fn may_have_endpoint(db: &dyn Db, file: SourceFile, hit: impl Fn(TextRange) -> bool) -> bool {
    let in_workspace = matches!(
        workspace(db)
            .files(db)
            .get(file.file_id(db))
            .map(|entry| entry.kind),
        Some(FileKind::Workspace { .. })
    );
    in_workspace
        && endpoint_ranges(db, file).iter().any(|range| hit(*range))
        && (may_have_route_annotation(db, file)
            || related_to_routes(db, workspace(db)).contains(&file))
}

/// 文件里光标所在的端点（方法名上或映射注解的字符串里）。
fn endpoints_at(
    db: &dyn Db,
    scope: WindowScope,
    file: SourceFile,
    offset: TextSize,
) -> Vec<Endpoint> {
    if !may_have_endpoint(db, file, |range| range.contains_inclusive(offset)) {
        return Vec::new();
    }
    // 文件里直接声明的端点先算：普通控制器方法只需要这个文件，不扫整个工作区
    let direct = endpoints_in_file(db, file, |e| e.contains(offset));
    if !direct.is_empty() {
        return direct;
    }
    let file_id = file.file_id(db);
    // 契约接口里的方法上可能有推出来的客户端端点：从整个工作区的端点里找
    endpoints_in(db, scope)
        .iter()
        .filter(|e| e.file_id == file_id && e.contains(offset))
        .cloned()
        .collect()
}

/// 方法声明对应的端点。
fn endpoints_of_method(db: &dyn Db, scope: WindowScope, def: &Definition) -> Vec<Endpoint> {
    let Definition::Method(_) = def else {
        return Vec::new();
    };
    let Some(source) = def.source(db) else {
        return Vec::new();
    };
    if !may_have_endpoint(db, source.file, |range| range == source.focus_range) {
        return Vec::new();
    }
    // 悬停要列出继承来的路由（具体子类的端点也在基类的方法声明上），所以这里查整个工作区
    let file_id = source.file.file_id(db);
    endpoints_in(db, scope)
        .iter()
        .filter(|e| e.file_id == file_id && e.focus_range == source.focus_range)
        .cloned()
        .collect()
}

/// 光标在客户端方法的名字或映射注解的字符串上时，它匹配的服务端方法。
/// 光标不在客户端方法上、或者没有匹配时返回 `None`。
pub(crate) fn goto_server(
    db: &dyn Db,
    scope: WindowScope,
    file: SourceFile,
    offset: TextSize,
) -> Option<(TextRange, Vec<NavigationTarget>)> {
    // 客户端端点总在带映射的方法上（包括 Feign 继承的契约声明）。
    // 不带映射的实现类只可能提供服务端端点，普通跳转无需提取它的类型形状。
    if !may_have_route_annotation(db, file) {
        return None;
    }
    let found = endpoints_at(db, scope, file, offset);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    let first = clients.first()?;
    let range = std::iter::once(first.focus_range)
        .chain(first.literals.iter().copied())
        .find(|r| r.contains_inclusive(offset))?;
    let targets: Vec<NavigationTarget> = matching_servers(db, scope, &clients)
        .iter()
        .map(Endpoint::to_nav)
        .collect();
    (!targets.is_empty()).then_some((range, targets))
}

/// 客户端方法匹配的服务端方法（跳转到实现时用）。
pub(crate) fn servers_of_method(
    db: &dyn Db,
    scope: WindowScope,
    def: &Definition,
) -> Vec<NavigationTarget> {
    let found = endpoints_of_method(db, scope, def);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    if clients.is_empty() {
        return Vec::new();
    }
    matching_servers(db, scope, &clients)
        .iter()
        .map(Endpoint::to_nav)
        .collect()
}

/// 客户端方法对应的服务端方法：`(文件, 方法名的范围)`（查找引用时用）。
pub(crate) fn servers_of_client(
    db: &dyn Db,
    scope: WindowScope,
    def: &Definition,
) -> Vec<(FileId, TextRange)> {
    let found = endpoints_of_method(db, scope, def);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    if clients.is_empty() {
        return Vec::new();
    }
    matching_servers(db, scope, &clients)
        .iter()
        .map(|e| (e.file_id, e.focus_range))
        .collect()
}

/// 调用服务端方法的客户端方法：`(文件, 方法名的范围)`。
pub(crate) fn clients_of_method(
    db: &dyn Db,
    scope: WindowScope,
    def: &Definition,
) -> Vec<(FileId, TextRange)> {
    let found = endpoints_of_method(db, scope, def);
    let servers: Vec<&Endpoint> = found.iter().filter(|e| !e.is_client()).collect();
    if servers.is_empty() {
        return Vec::new();
    }
    matching_clients(db, scope, &servers)
        .iter()
        .map(|e| (e.file_id, e.focus_range))
        .collect()
}

/// 光标在端点方法映射注解的字符串里时，方法名的起点（之后按方法本身处理）。
pub(crate) fn method_name_at_literal(
    db: &dyn Db,
    scope: WindowScope,
    file: SourceFile,
    offset: TextSize,
) -> Option<TextSize> {
    endpoints_at(db, scope, file, offset)
        .first()
        .map(|e| e.focus_range.start())
}

/// 悬停时附加的端点信息：客户端方法列出匹配的服务端端点，服务端方法列出自己的路由。
pub(crate) fn hover_lines(db: &dyn Db, scope: WindowScope, def: &Definition) -> Option<String> {
    let found = endpoints_of_method(db, scope, def);
    if found.is_empty() {
        return None;
    }
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    let mut lines: Vec<String> = Vec::new();
    if clients.is_empty() {
        for endpoint in &found {
            let line = format!("`{}`", endpoint.route());
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        return Some(lines.join("  \n"));
    }
    let servers = matching_servers(db, scope, &clients);
    if servers.is_empty() {
        for client in &clients {
            lines.push(format!("`{}`", client.route()));
        }
        lines.dedup();
        return Some(lines.join("  \n"));
    }
    for server in &servers {
        lines.push(server.describe());
    }
    Some(lines.join("  \n"))
}

#[cfg(test)]
mod tests {
    use super::{attribute_strings, join_path, match_score, segments, url_path};
    use syntax::ast::{self, AstNode};

    #[test]
    fn mapping_examples_do_not_trigger_a_workspace_inheritance_scan() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Example.java
package p;
/** {@literal @MXBeanMappingClass} */
class Example { String example = "@jakarta.ws.rs.GET"; }
//- /p/Child.java
package p;
class Child extends Example { void work() {} }
"#,
        );
        let (found, executions) =
            ide_db::record_executions(&fx.db, || super::workspace_endpoints(&fx.db));
        assert!(found.is_empty());
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
    }

    #[test]
    fn mapping_gate_keeps_qualified_and_separated_annotations() {
        for annotation in [
            "@GetMapping",
            "@web.RequestMapping",
            "@ /*gap*/ GetMapping",
            "@web // qualifier\n .GetMapping",
            "@ // comment\n GetMapping",
            "@包.GetMapping",
            r"\u0040GetMapping",
            "@GET",
        ] {
            let fx = test_fixture::fixture(&format!(
                "interface Api extends Parent {{ {annotation} String get(); }}\n\
                 class Controller implements Api {{ public String get() {{ return \"\"; }} }}"
            ));
            assert!(
                !super::workspace_endpoints(&fx.db).is_empty(),
                "{annotation}"
            );
        }
    }

    /// 普通方法：悬停和跳转都不计算整个工作区的端点。控制器方法：跳转只用这个文件的端点
    /// （只有客户端端点需要跨文件匹配），悬停要列出继承来的路由，仍然查整个工作区。
    #[test]
    fn plain_methods_skip_workspace_endpoints() {
        use crate::{hover, navigation, FilePosition};
        let text = r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } void helper() {} }
//- /p/Plain.java
package p;
class Plain {
    void helper() {}
    void use() { hel$0per(); }
}
"#;
        let fx = test_fixture::fixture(text);
        let (_, file_id, offset) = fx.position();
        let position = FilePosition { file_id, offset };
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, crate::WindowScope::All, position)
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            navigation::goto_definition(&fx.db, crate::WindowScope::All, position)
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // 控制器文件里的普通方法：同文件有端点，但它不是端点，也不扫
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Api.java", "helper"),
            )
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // 控制器方法：悬停仍要查继承来的路由
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Api.java", "x()"),
            )
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
        assert_eq!(executions.count("workspace_endpoints"), 1, "{executions:?}");
        // 跳转只看客户端端点：服务端方法不需要扫整个工作区
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            navigation::goto_definition(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Api.java", "x()"),
            )
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // Feign 客户端方法：服务端端点在别的文件，必须查整个工作区。
        // 单独一个 fixture：工作区端点在同一个数据库里算过一次之后就命中缓存了。
        let fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } }
//- /p/Client.java
package p;
@FeignClient(name = "api") interface Client { @GetMapping("/x") String call(); }
"#,
        );
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Client.java", "call"),
            )
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
        assert_eq!(executions.count("workspace_endpoints"), 1, "{executions:?}");
    }

    /// 静态方法不会有实现：客户端接口里带映射注解的也不跳到服务端。
    #[test]
    fn static_client_method_has_no_implementation() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } }
//- /p/Client.java
package p;
@FeignClient(name = "api") interface Client {
    @GetMapping("/x") static String call() { return ""; }
    @GetMapping("/x") String live();
}
"#,
        );
        let count = |name| {
            let position = at(&fx, "/p/Client.java", name);
            crate::navigation::goto_implementation(&fx.db, crate::WindowScope::All, position)
                .map_or(0, |t| t.info.len())
        };
        assert_eq!((count("call"), count("live")), (0, 1));
    }

    /// 工作区里没有映射注解时没有契约接口：在实现了接口的类的方法上悬停，只看光标所在的文件，
    /// 不为找契约的实现逐个解析继承了别的类型的文件。
    #[test]
    fn non_web_workspace_skips_contract_shapes() {
        use crate::{hover, FilePosition};
        let text = r#"
//- /p/Shape.java
package p;
interface Shape { double area(); }
//- /p/CharsetMapping.java
package p;
class CharsetMapping {}
//- /p/Square.java
package p;
class Square implements Shape { public double area() { return 4; } }
//- /p/Circle.java
package p;
class Circle implements Shape {
    static final CharsetMapping MAPPING = null;
    public double area() { return 3; }
    double twice() { return 2 * are$0a(); }
}
"#;
        let fx = test_fixture::fixture(text);
        let (_, file_id, offset) = fx.position();
        let (target, executions) = ide_db::record_executions(&fx.db, || {
            crate::navigation::goto_definition(
                &fx.db,
                crate::WindowScope::All,
                FilePosition { file_id, offset },
            )
        });
        assert!(target.is_some());
        assert_eq!(executions.count("file_shapes"), 0, "{executions:?}");
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                FilePosition { file_id, offset },
            )
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
    }

    /// 注释里的例子不是能被继承的路由：不建继承关系。
    #[test]
    fn unconfirmed_routes_do_not_build_the_hierarchy() {
        use crate::hover;
        let fx = test_fixture::fixture(
            r#"
//- /p/Example.java
package p;
/** {@code @GetMapping("/x")} */
interface Example { void area(); }
//- /p/Circle.java
package p;
class Circle implements Example { public void area() {} }
"#,
        );
        let (_, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Circle.java", "area"),
            )
        });
        assert_eq!(
            executions.count("has_inheritable_route"),
            1,
            "{executions:?}"
        );
        assert_eq!(executions.count("file_type_supers"), 0, "{executions:?}");
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
    }

    /// 只有类名、父类型和路由注解的变化才重建和路由有关的文件。
    #[test]
    fn related_files_survive_unrelated_edits() {
        use super::*;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
interface Api { @GetMapping("/x") String api(); }
//- /p/Ctl.java
package p;
class Ctl implements Api { public String api() { return ""; } }
//- /p/Other.java
package p;
class Other { int f; void run() {} Object o = new Object() {}; }
//- /p/Another.java
package p;
class Another { Object o = new Api() { public String api() { return ""; } }; }
"#,
        );
        let related = |fx: &test_fixture::Fixture| {
            let (found, executions) = ide_db::record_executions(&fx.db, || {
                related_to_routes(&fx.db, base_db::workspace(&fx.db))
            });
            (found.len(), executions.count("related_to_routes"))
        };
        // 匿名类不把别的文件带进来
        assert_eq!(related(&fx), (2, 1));
        for (path, from, to, expected) in [
            (
                "/p/Ctl.java",
                "return \"\";",
                "int i = 0; return \"\";",
                (2, 0),
            ),
            ("/p/Other.java", "int f;", "long g;", (2, 0)),
            (
                "/p/Other.java",
                "package p;",
                "package p; import java.util.List;",
                (2, 0),
            ),
            ("/p/Other.java", "void run()", "int run(String a)", (2, 0)),
            (
                "/p/Api.java",
                "interface Api {",
                "interface Api { int N = 1;",
                (2, 0),
            ),
            (
                "/p/Other.java",
                "class Other",
                "class Other extends Ctl",
                (3, 1),
            ),
            ("/p/Ctl.java", "class Ctl", "class Ctl2", (2, 1)),
            ("/p/Api.java", "@GetMapping(\"/x\")", "", (0, 1)),
        ] {
            let file = fx.file_by_path(path).source;
            let text = file.text(&fx.db).to_string();
            assert!(text.contains(from), "{from}");
            hir::edit_text(
                &mut fx.db,
                file,
                text.replacen(from, to, 1).into(),
                base_db::salsa::Durability::LOW,
            );
            assert_eq!(related(&fx), expected, "{from} -> {to}");
        }
    }

    /// 名字后面隔着空白的中文不是注解名的一部分；紧挨着的仍然拿不准。
    #[test]
    fn javadoc_tags_are_not_route_annotations() {
        let may = |text: &str| {
            let fx = test_fixture::fixture(&format!("//- /p/A.java\n{text}\nclass A {{}}\n"));
            super::may_have_route_annotation(&fx.db, fx.file_by_path("/p/A.java").source)
        };
        assert!(!may("/** @author 芋道源码 */"));
        assert!(!may("/** @param id 编号 */"));
        assert!(may("/** @author中文 */"));
        assert!(may("@包名.GetMapping"));
        assert!(may("@org.包名.GetMapping"));
        assert!(may("@org . GetMapping"));
    }

    /// 只解析和路由有关的文件时，经继承得到的端点一个也不少，无关的文件不解析。
    #[test]
    fn only_types_related_to_routes_are_scanned() {
        use super::*;
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/Api.java
package p;
public interface Api { @GetMapping("/api") String api(); }
//- /p/Middle.java
package p;
public interface Middle extends p.Api {}
//- /p/Root.java
package p;
public abstract class Root implements java.io.Serializable { public String api() { return ""; } }
//- /p/Support.java
package p;
public abstract class Support extends Root {}
//- /p/FromParent.java
package p;
@RestController public class FromParent extends Support implements Middle, Api {}
//- /p/Direct.java
package p;
@RestController public class Direct implements Api { public String api() { return ""; } }
//- /p/Holder.java
package p;
class Holder {
    void run() {
        @RestController class Local implements Api { public String api() { return ""; } }
    }
}
//- /p/Constant.java
package p;
@RestController enum Constant implements Api { ONE; public String api() { return ""; } }
//- /p/Data.java
package p;
@RestController record Data(int id) implements Api { public String api() { return ""; } }
//- /p/Other.java
package p;
class Other implements Runnable { public void run() {} }
"#,
        );
        let related = related_to_routes(&fx.db, base_db::workspace(&fx.db));
        for file in [
            "Root",
            "Support",
            "Middle",
            "FromParent",
            "Holder",
            "Constant",
            "Data",
        ] {
            let source = fx.file_by_path(&format!("/p/{file}.java")).source;
            assert!(related.contains(&source), "{file}");
        }
        assert!(!related.contains(&fx.file_by_path("/p/Other.java").source));
        let (found, executions) = ide_db::record_executions(&fx.db, || workspace_endpoints(&fx.db));
        // Middle、Root、Support 和五个控制器所在的文件；Api 查 related 时已经算过，Other 不解析
        assert_eq!(executions.count("file_shapes"), 8, "{executions:?}");
        // 与不筛选文件时的结果相同
        let mut shapes = Vec::new();
        let workspace_files = base_db::workspace(&fx.db).files(&fx.db).workspace_files();
        for &(file_id, file) in &workspace_files {
            let file_shapes = file_shapes(&fx.db, file, Scan::Workspace);
            if !file_shapes.is_empty() {
                shapes.push((file_id, file_module(&fx.db, file_id), file_shapes));
            }
        }
        let mut all = Vec::new();
        contract_endpoints(&fx.db, &shapes, &workspace_files, &mut all);
        assert_eq!(all.len(), 5, "{all:?}");
        assert_eq!(*found, all);
    }

    /// 文件里第一个 `name` 的位置。
    fn at(fx: &test_fixture::Fixture, path: &str, name: &str) -> crate::FilePosition {
        let file = fx.file_by_path(path);
        let offset = file.source.text(&fx.db).find(name).unwrap();
        crate::FilePosition {
            file_id: file.file_id,
            offset: (offset as u32).into(),
        }
    }

    /// 工作区里的服务端端点：`(路由, 类名)`。
    fn routes(fx: &test_fixture::Fixture) -> Vec<(String, Option<String>)> {
        super::workspace_endpoints(&fx.db)
            .iter()
            .filter(|e| !e.is_client())
            .map(|e| (e.route(), e.class_name.clone()))
            .collect()
    }

    fn has_route(routes: &[(String, Option<String>)], route: &str, class: &str) -> bool {
        routes
            .iter()
            .any(|(r, c)| r == route && c.as_deref() == Some(class))
    }

    #[test]
    fn same_simple_name_contract_and_base_routes_use_exact_java_identity() {
        let fx = test_fixture::fixture(
            r#"
//- /a/Shared.java
package a;
@RequestMapping("/identity/a") public interface Shared { @GetMapping("/value") String value(); }
//- /b/Shared.java
package b;
@RequestMapping("/identity/b") public interface Shared { @GetMapping("/value") String value(); }
//- /plain/Shared.java
package plain;
public interface Shared { String value(); }
//- /c/AlphaController.java
package c;
import a.Shared;
@RestController public class AlphaController implements Shared { public String value() { return "a"; } }
//- /c/BetaController.java
package c;
import b.Shared;
@RestController public class BetaController implements Shared { public String value() { return "b"; } }
//- /c/PlainController.java
package c;
import plain.Shared;
@RestController public class PlainController implements Shared { public String value() { return "plain"; } }
//- /c/AlphaClient.java
package c;
import a.Shared;
@FeignClient("alpha-service") public interface AlphaClient extends Shared {}
//- /c/BetaClient.java
package c;
@FeignClient("beta-service") public interface BetaClient extends b.Shared {}
//- /a/Base.java
package a;
public abstract class Base { @GetMapping("/a-base") public String base() { return "a"; } }
//- /b/Base.java
package b;
public abstract class Base { @GetMapping("/b-base") public String base() { return "b"; } }
//- /c/AlphaChild.java
package c;
import a.Base;
@RestController @RequestMapping("/identity/child-a") public class AlphaChild extends Base {}
//- /c/BetaChild.java
package c;
import b.Base;
@RestController @RequestMapping("/identity/child-b") public class BetaChild extends Base {}
//- /c/Base.java
package c;
@RestController @RequestMapping("/identity/same-name") public class Base extends a.Base {}
//- /c/Holder.java
package c;
class Holder { void m() { @RestController class Local implements a.Shared { public String value() { return "a"; } } } }
"#,
        );
        let found = routes(&fx);
        for (route, class) in [
            ("GET /identity/a/value", "AlphaController"),
            ("GET /identity/b/value", "BetaController"),
            ("GET /identity/child-a/a-base", "AlphaChild"),
            ("GET /identity/child-b/b-base", "BetaChild"),
            ("GET /identity/same-name/a-base", "Base"),
            ("GET /identity/a/value", "Local"),
            // Preserve pre-existing direct declaration discovery on abstract bases.
            ("GET /a-base", "Base"),
            ("GET /b-base", "Base"),
        ] {
            assert!(
                has_route(&found, route, class),
                "missing {route} {class}: {found:?}"
            );
        }
        assert_eq!(found.len(), 8, "{found:?}");
        let all = super::workspace_endpoints(&fx.db);
        let clients: Vec<_> = all.iter().filter(|e| e.is_client()).collect();
        assert_eq!(clients.len(), 2, "{clients:?}");
        assert!(clients.iter().any(|e| e.route() == "GET /identity/a/value"
            && e.file_id == fx.file_by_path("/a/Shared.java").file_id
            && e.class_name.as_deref() == Some("AlphaClient")));
        assert!(clients.iter().any(|e| e.route() == "GET /identity/b/value"
            && e.file_id == fx.file_by_path("/b/Shared.java").file_id
            && e.class_name.as_deref() == Some("BetaClient")));
    }

    #[test]
    fn ordinary_web_routes_without_related_contracts_do_not_resolve_type_edges() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Ordinary.java
package p;
interface Ordinary { String run(); }
//- /p/Controller.java
package p;
@RestController class Controller implements Ordinary {
    @GetMapping("/ordinary") public String run() { return "ok"; }
}
"#,
        );
        let (found, executions) =
            ide_db::record_executions(&fx.db, || super::workspace_endpoints(&fx.db));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].route(), "GET /ordinary");
        assert_eq!(
            executions.count("direct_supers_query_tracked"),
            0,
            "{executions:?}"
        );
    }

    #[test]
    fn same_name_endpoint_import_edits_rebind_without_shape_changes() {
        use super::{file_shapes, Endpoint, Scan};
        use std::sync::Arc;
        let mut fx = test_fixture::fixture(
            r#"
//- /a/Shared.java
package a;
@RequestMapping("/a") public interface Shared { @GetMapping("/value") String value(); }
//- /b/Shared.java
package b;
@RequestMapping("/b") public interface Shared { @GetMapping("/value") String value(); }
//- /c/Controller.java
package c;
import a.Shared;
@RestController class Controller implements Shared { public String value() { return ""; } }
//- /c/Client.java
package c;
import a.Shared;
@FeignClient("svc") interface Client extends Shared {}
"#,
        );
        let controller = fx.file_by_path("/c/Controller.java").source;
        let client = fx.file_by_path("/c/Client.java").source;
        assert_eq!(
            routes(&fx),
            vec![("GET /a/value".to_owned(), Some("Controller".to_owned()))]
        );
        assert!(super::workspace_endpoints(&fx.db)
            .iter()
            .any(|e| e.is_client() && e.route() == "GET /a/value"));
        for source in [controller, client] {
            let before = file_shapes(&fx.db, source, Scan::Workspace);
            let text = source
                .text(&fx.db)
                .replace("import a.Shared;", "import b.Shared;");
            hir::edit_text(
                &mut fx.db,
                source,
                Arc::from(text),
                base_db::salsa::Durability::LOW,
            );
            // Names, declaration ranges, and syntax-only fallback flags are
            // identical. The Java type resolution dependency must invalidate.
            assert_eq!(before, file_shapes(&fx.db, source, Scan::Workspace));
        }
        let found = super::workspace_endpoints(&fx.db);
        assert_eq!(
            routes(&fx),
            vec![("GET /b/value".to_owned(), Some("Controller".to_owned()))]
        );
        let client_routes: Vec<_> = found
            .iter()
            .filter(|e| e.is_client())
            .map(Endpoint::route)
            .collect();
        assert_eq!(client_routes, ["GET /b/value"]);
    }

    #[test]
    fn incomplete_contract_fallback_is_unique_and_never_overrides_qualified_imports() {
        let fx = test_fixture::fixture(
            r#"
//- /legacy/Unique.java
package legacy;
@RequestMapping("/legacy") public interface Unique { @GetMapping("/value") String value(); }
//- /a/Duplicate.java
package a;
@RequestMapping("/a") public interface Duplicate { @GetMapping("/value") String value(); }
//- /b/Duplicate.java
package b;
public interface Duplicate { String value(); }
//- /partial/UniqueController.java
package partial;
@RestController class UniqueController implements Unique { public String value(){ return ""; } }
//- /partial/Ambiguous.java
package partial;
@RestController class Ambiguous implements Duplicate { public String value(){ return ""; } }
//- /partial/MissingImport.java
package partial;
import absent.Unique;
@RestController class MissingImport implements Unique { public String value(){ return ""; } }
//- /partial/MissingQualified.java
package partial;
@RestController class MissingQualified implements absent.Unique { public String value(){ return ""; } }
"#,
        );
        let found = routes(&fx);
        // Preserve the existing useful heuristic only if the incomplete
        // unqualified reference has exactly one source declaration.
        assert_eq!(
            found,
            vec![(
                "GET /legacy/value".to_owned(),
                Some("UniqueController".to_owned())
            )],
            "{found:?}"
        );
    }

    #[test]
    fn fallback_contract_uniqueness_is_scoped_to_each_shared_window() {
        use std::sync::Arc;
        let fx = test_fixture::fixture(
            r#"
//- /first/api/Unique.java
package api;
interface Unique { @GetMapping("/scoped/value") String value(); }
//- /first/controller/Controller.java
package controller;
@RestController class Controller implements Unique { public String value(){ return ""; } }
//- /second/unrelated/Unique.java
package unrelated;
interface Unique { String value(); }
"#,
        );
        let api = fx.file_by_path("/first/api/Unique.java").file_id;
        let controller = fx.file_by_path("/first/controller/Controller.java").file_id;
        let unrelated = fx.file_by_path("/second/unrelated/Unique.java").file_id;
        let mut host = crate::AnalysisHost::new();
        host.db = fx.db;
        let scope_files = |window, files: &[base_db::FileId]| {
            (
                window,
                Arc::new(base_db::WindowProject::default()),
                base_db::WindowFiles {
                    open: files.iter().copied().collect(),
                    ..Default::default()
                },
            )
        };
        host.set_windows(vec![
            scope_files(1, &[api, controller]),
            scope_files(2, &[unrelated]),
            scope_files(3, &[api, controller, unrelated]),
        ]);
        let first = super::endpoints(&host.db, host.window_scope(1));
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].name.as_str(), "GET /scoped/value");
        assert_eq!(
            first[0].file,
            crate::navigation::NavFile::Source(controller)
        );
        assert!(super::endpoints(&host.db, host.window_scope(2)).is_empty());
        assert!(super::endpoints(&host.db, host.window_scope(3)).is_empty());
        assert!(super::endpoints(&host.db, base_db::WindowScope::All).is_empty());
    }

    #[test]
    fn inherited_routes_match_same_arity_overloads_by_java_signature() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
interface Api<T> {
    @GetMapping("/sig/int") String find(int n);
    @GetMapping("/sig/ref") String find(Arg a);
    @GetMapping("/sig/generic") String generic(T t);
    @GetMapping("/sig/fixed") String generic(int n);
    @GetMapping("/sig/varargs") String many(Arg... values);
    @GetMapping("/sig/array-int") String many(int[] values);
}
class Arg {}
//- /p/Controller.java
package p;
@RestController class Controller implements Api<Arg> {
    public String find(int n) { return ""; }
    public String find(Arg a) { return ""; }
    public String find(long n) { return ""; }
    public String generic(Arg t) { return ""; }
    public String generic(int n) { return ""; }
    public String many(Arg[] values) { return ""; }
    public String many(int[] values) { return ""; }
}
//- /p/Base.java
package p;
abstract class Base<T> {
    @GetMapping("/base-int") public String get(int n) { return ""; }
    @GetMapping("/base-ref") public String get(Arg a) { return ""; }
    @GetMapping("/base-generic") public String generic(T t) { return ""; }
    @GetMapping("/base-fixed") public String generic(int n) { return ""; }
}
//- /p/Child.java
package p;
@RestController @RequestMapping("/sig/child") class Child extends Base<Arg> {
    @Override @PostMapping("/own-int") public String get(int n) { return ""; }
    @Override public String generic(Arg t) { return ""; }
    public String get(long n) { return ""; }
}
//- /p/InheritedApi.java
package p;
interface InheritedApi<T> { @GetMapping("/sig/add-interface") String inherited(T value); }
//- /p/OtherBase.java
package p;
abstract class OtherBase<T> {
    @GetMapping("/unrelated") public String other() { return ""; }
    public String inherited(T value) { return ""; }
}
//- /p/OtherChild.java
package p;
@RestController class OtherChild extends OtherBase<Arg> implements InheritedApi<Arg> {}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let actual: Vec<_> = all
            .iter()
            .filter(|e| !e.is_client() && e.path.starts_with("/sig/"))
            .collect();
        let expected = [
            ("GET /sig/int", "/p/Controller.java", "find(int"),
            ("GET /sig/ref", "/p/Controller.java", "find(Arg"),
            ("GET /sig/generic", "/p/Controller.java", "generic(Arg"),
            ("GET /sig/fixed", "/p/Controller.java", "generic(int"),
            ("GET /sig/varargs", "/p/Controller.java", "many(Arg"),
            ("GET /sig/array-int", "/p/Controller.java", "many(int"),
            ("POST /sig/child/own-int", "/p/Child.java", "get(int"),
            ("GET /sig/child/base-ref", "/p/Base.java", "get(Arg"),
            (
                "GET /sig/child/base-generic",
                "/p/Child.java",
                "generic(Arg",
            ),
            ("GET /sig/child/base-fixed", "/p/Base.java", "generic(int"),
            ("GET /sig/add-interface", "/p/OtherBase.java", "inherited(T"),
        ];
        for (route, file, marker) in expected {
            let at = at(&fx, file, marker);
            assert!(
                actual.iter().any(|e| e.route() == route
                    && e.file_id == at.file_id
                    && e.focus_range.start() == at.offset),
                "missing {route} {file} {marker}: {actual:?}"
            );
        }
        assert_eq!(actual.len(), expected.len(), "{actual:?}");
    }

    #[test]
    fn unresolved_and_unrelated_same_arity_methods_do_not_inherit_routes() {
        let fx = test_fixture::fixture(
            r#"
//- /a/Arg.java
package a; public class Arg {}
//- /b/Arg.java
package b; public class Arg {}
//- /p/Api.java
package p;
interface Api {
    @GetMapping("/sig/correct") String find(a.Arg a);
    @GetMapping("/sig/unknown-a") String find(Missing a);
}
//- /p/Controller.java
package p;
@RestController abstract class Controller implements Api {
    public String find(b.Arg a) { return ""; }
    public String find(Unknown a) { return ""; }
}
//- /p/Child.java
package p;
@RestController class Child extends Controller {
    public String find(a.Arg a) { return ""; }
}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let actual: Vec<_> = all
            .iter()
            .filter(|e| !e.is_client() && e.path.starts_with("/sig/"))
            .collect();
        assert_eq!(actual.len(), 1, "{actual:?}");
        assert_eq!(actual[0].route(), "GET /sig/correct");
        assert_eq!(actual[0].file_id, fx.file_by_path("/p/Child.java").file_id);
    }

    #[test]
    fn transitive_generic_diamond_contracts_deduplicate_and_override_routes() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Root.java
package p;
interface Root<T> {
    @GetMapping("/trans/root") String read(T value);
    @GetMapping("/trans/fixed") String read(int value);
    @GetMapping("/trans/old") String changed(T value);
    @GetMapping("/trans/plain") String plain(T value);
}
class Arg {}
//- /p/Middle.java
package p;
interface Middle<T> extends Root<T> {
    @Override @GetMapping("/trans/new") String changed(T value);
}
//- /p/Left.java
package p; interface Left<T> extends Middle<T> {}
//- /p/Right.java
package p; interface Right<T> extends Middle<T> {}
//- /p/Diamond.java
package p; interface Diamond extends Left<Arg>, Right<Arg> {}
//- /p/Controller.java
package p;
@RestController class Controller implements Diamond {
    public String read(Arg value){ return ""; }
    public String read(int value){ return ""; }
    public String changed(Arg value){ return ""; }
    public String plain(Arg value){ return ""; }
}
//- /p/Client.java
package p;
@FeignClient("svc") interface Client extends Left<Arg> {}
//- /p/DiamondClient.java
package p;
@FeignClient("svc") interface DiamondClient extends Diamond {}
//- /p/RejectedClient.java
package p;
@FeignClient("svc") interface RejectedClient extends Root<Arg> {
    @Override String plain(Arg value);
}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let routes = ["/trans/root", "/trans/fixed", "/trans/new", "/trans/plain"];
        for name in ["Controller", "Client", "DiamondClient"] {
            let found: Vec<_> = all
                .iter()
                .filter(|e| e.class_name.as_deref() == Some(name))
                .collect();
            assert_eq!(found.len(), routes.len(), "{name}: {found:?}");
            for path in routes {
                assert!(
                    found.iter().any(|e| e.path == path),
                    "{name} missing {path}: {found:?}"
                );
            }
        }
        assert!(
            !all.iter()
                .any(|e| e.class_name.as_deref() == Some("RejectedClient")
                    && e.path == "/trans/plain"),
            "{all:?}"
        );
        let source = fx.file_by_path("/p/Middle.java").file_id;
        assert!(
            all.iter()
                .filter(|e| e.is_client() && e.path == "/trans/new")
                .all(|e| e.file_id == source),
            "{all:?}"
        );
    }

    #[test]
    fn transitive_conflicting_sibling_routes_are_not_guessed_and_nearer_prefix_wins() {
        let fx = test_fixture::fixture(
            r#"
//- /p/First.java
package p;
interface First { @GetMapping("/conflict/first") String read(int value); }
//- /p/Second.java
package p;
interface Second { @GetMapping("/conflict/second") String read(int value); }
//- /p/Both.java
package p; interface Both extends First, Second {}
//- /p/ConflictController.java
package p;
@RestController class ConflictController implements Both { public String read(int value){return "";} }
//- /p/ConflictClient.java
package p;
@FeignClient("svc") interface ConflictClient extends Both {}
//- /p/PrefixRoot.java
package p;
@RequestMapping("/root-prefix") interface PrefixRoot { @GetMapping("/value") String read(int value); }
//- /p/PrefixMiddle.java
package p;
@RequestMapping("/middle-prefix") interface PrefixMiddle extends PrefixRoot {}
//- /p/PrefixLeaf.java
package p; interface PrefixLeaf extends PrefixMiddle {}
//- /p/PrefixController.java
package p;
@RestController class PrefixController implements PrefixLeaf { public String read(int value){return "";} }
//- /p/PrefixClient.java
package p;
@FeignClient("svc") interface PrefixClient extends PrefixLeaf {}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        // Runtime MVC and Feign choose different sibling declarations; do
        // not invent both routes or rely on reflection enumeration order.
        assert!(
            !all.iter().any(|e| e.path.starts_with("/conflict/")),
            "{all:?}"
        );
        assert!(
            all.iter()
                .any(|e| e.path == "/middle-prefix/value" && !e.is_client()),
            "{all:?}"
        );
        assert!(
            !all.iter().any(|e| e.path == "/root-prefix/value"
                || e.path == "/middle-prefix/value" && e.is_client()),
            "{all:?}"
        );
    }

    #[test]
    fn transitive_unannotated_redeclarations_and_unresolved_bridges_remain_safe() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Root.java
package p;
interface Root { @GetMapping("/plain/value") String value(int n); }
//- /p/Bridge.java
package p;
interface Bridge extends Root { @Override String value(int n); }
//- /p/Leaf.java
package p; interface Leaf extends Bridge {}
//- /p/Controller.java
package p;
@RestController class Controller implements Leaf { public String value(int n){return "";} }
//- /p/Client.java
package p;
@FeignClient("svc") interface Client extends Leaf {}
//- /p/Unknown.java
package p;
@RestController class Unknown implements missing.Leaf { public String value(int n){return "";} }
//- /p/Unresolved.java
package p;
@RestController class Unresolved implements UnresolvedBridge { public String value(int n){return "";} }
//- /other/UnresolvedBridge.java
package other; public interface UnresolvedBridge extends p.Leaf {}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let found: Vec<_> = all.iter().filter(|e| e.path == "/plain/value").collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(!found[0].is_client());
        assert_eq!(found[0].class_name.as_deref(), Some("Controller"));
    }

    /// #182：抽象基类上的处理方法，用具体子类的类级前缀，端点在基类的方法声明上。
    /// 基类自己的那条仍然保留。
    #[test]
    fn inherited_handler_uses_concrete_prefix() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/BaseCrud.java
package p;
public abstract class BaseCrud<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends BaseCrud<String> {}
//- /p/UserController.java
package p;
@RestController
@RequestMapping("/users")
public class UserController extends BaseCrud<String> {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        assert!(
            has_route(&routes, "GET /users/list", "UserController"),
            "{routes:?}"
        );
        assert!(has_route(&routes, "GET /list", "BaseCrud"), "{routes:?}");
    }

    /// 子类没有自己的前缀时，基类的那条路由只列一次，归到具体子类。
    #[test]
    fn inherited_route_is_not_listed_twice() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface GetMapping { String[] value() default {}; }
//- /p/Base.java
package p;
public abstract class Base {
    @GetMapping("/list") public String list() { return ""; }
}
//- /p/ChildController.java
package p;
public class ChildController extends Base {}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let list: Vec<_> = all.iter().filter(|e| e.route() == "GET /list").collect();
        assert_eq!(list.len(), 1, "{all:?}");
        assert_eq!(list[0].class_name.as_deref(), Some("ChildController"));
    }

    /// 多级继承：最近的类级 `@RequestMapping` 生效；子类没有再往上找。
    #[test]
    fn inherited_mapping_walks_multiple_levels() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/Base.java
package p;
public abstract class Base<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/Middle.java
package p;
@RequestMapping("/middle")
public abstract class Middle<T> extends Base<T> {}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Middle<String> {}
//- /p/PlainController.java
package p;
@RestController
public class PlainController extends Middle<String> {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        assert!(
            has_route(&routes, "GET /middle/list", "PlainController"),
            "{routes:?}"
        );
    }

    /// 覆写带映射时替换继承的映射；不带映射时继承；重载各算一个。
    #[test]
    fn inherited_override_and_overload_rules() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface PostMapping { String[] value() default {}; }
@interface RestController {}
//- /p/Base.java
package p;
public abstract class Base {
    @GetMapping("/list") public String list() { return ""; }
    @GetMapping("/{id}") public String list(int id) { return ""; }
    @GetMapping("/find") public String find() { return ""; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Base {
    @Override @PostMapping("/create") public String list() { return ""; }
    @Override public String find() { return ""; }
}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "POST /orders/create", "OrderController"),
            "{routes:?}"
        );
        assert!(
            !has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        // 重载：父类的另一个 list(int) 还在
        assert!(
            has_route(&routes, "GET /orders/{id}", "OrderController"),
            "{routes:?}"
        );
        // 覆写不带映射：继承父类的映射，端点在覆写的方法上
        assert!(
            has_route(&routes, "GET /orders/find", "OrderController"),
            "{routes:?}"
        );
    }

    /// 契约接口的方法由抽象基类实现时，具体子类也得到端点，前缀用子类的。
    #[test]
    fn inherited_contract_handler() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/UserApi.java
package p;
@RequestMapping("/api")
public interface UserApi {
    @GetMapping("/{id}") String get(long id);
}
//- /p/Base.java
package p;
public abstract class Base implements UserApi {
    public String get(long id) { return ""; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Base {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/{id}", "OrderController"),
            "{routes:?}"
        );
    }

    /// Feign 客户端调用继承来的路由时，跳转到基类的方法声明。
    #[test]
    fn feign_client_navigates_to_inherited_handler() {
        use crate::navigation::{self, NavFile};
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
//- /p/BaseCrud.java
package p;
public abstract class BaseCrud<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends BaseCrud<String> {}
//- /p/OrderClient.java
package p;
@FeignClient(name = "orders")
public interface OrderClient {
    @GetMapping("/orders/list") String list();
}
"#,
        );
        let base = at(&fx, "/p/BaseCrud.java", "list()");
        let found = navigation::goto_definition(
            &fx.db,
            crate::WindowScope::All,
            at(&fx, "/p/OrderClient.java", "list()"),
        )
        .expect("client method navigates");
        assert_eq!(found.info.len(), 1, "{:?}", found.info);
        let target = &found.info[0];
        assert_eq!(
            target.file,
            NavFile::Source(fx.file_by_path("/p/BaseCrud.java").file_id)
        );
        assert_eq!(target.focus_range.start(), base.offset);
    }

    /// 改了父类型或注解之后，和路由有关的文件跟着变。
    #[test]
    fn related_files_follow_edits() {
        use crate::hover;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
interface Api { @GetMapping("/x") String api(); }
//- /p/Ctl.java
package p;
@RestController class Ctl extends Plain { public String api() { return ""; } }
//- /p/Plain.java
package p;
class Plain {}
"#,
        );
        let route = |fx: &test_fixture::Fixture| {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(fx, "/p/Ctl.java", "api"),
            )
            .and_then(|found| found.info.docs)
            .is_some_and(|docs| docs.contains("GET /x"))
        };
        let edit = |fx: &mut test_fixture::Fixture, path: &str, from: &str, to: &str| {
            let file = fx.file_by_path(path).source;
            let text = file.text(&fx.db).to_string();
            assert!(text.contains(from), "{from}");
            hir::edit_text(
                &mut fx.db,
                file,
                text.replace(from, to).into(),
                base_db::salsa::Durability::LOW,
            );
        };
        assert!(!route(&fx));
        edit(
            &mut fx,
            "/p/Ctl.java",
            "extends Plain",
            "extends Plain implements Api",
        );
        assert!(route(&fx));
        edit(&mut fx, "/p/Api.java", "@GetMapping(\"/x\") ", "");
        assert!(!route(&fx));
        edit(
            &mut fx,
            "/p/Api.java",
            "String api()",
            "@GetMapping(\"/x\") String api()",
        );
        assert!(route(&fx));
        edit(&mut fx, "/p/Ctl.java", " implements Api", "");
        assert!(!route(&fx));
    }

    /// 编辑之后闸门跟着文件变：改了的路由、新加的映射都照样查得到。
    #[test]
    fn gate_follows_edits() {
        use crate::hover;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@RestController class Api { @GetMapping("/x") String route() { return ""; } }
//- /p/A.java
package p;
class A { void alpha() {} }
"#,
        );
        let docs = |fx: &test_fixture::Fixture, path: &str, name: &str| {
            hover::hover(&fx.db, crate::WindowScope::All, at(fx, path, name))
                .and_then(|found| found.info.docs)
                .unwrap_or_default()
        };
        assert!(docs(&fx, "/p/Api.java", "route").contains("GET /x"));
        assert!(!docs(&fx, "/p/A.java", "alpha").contains("GET"));

        let api = fx.file_by_path("/p/Api.java").source;
        let edited: std::sync::Arc<str> = api.text(&fx.db).replace("/x", "/y").into();
        hir::edit_text(&mut fx.db, api, edited, base_db::salsa::Durability::LOW);
        let a = fx.file_by_path("/p/A.java").source;
        let edited: std::sync::Arc<str> = a
            .text(&fx.db)
            .replace("class A {", "@RestController class A { @GetMapping(\"/a\")")
            .into();
        hir::edit_text(&mut fx.db, a, edited, base_db::salsa::Durability::LOW);

        let route = docs(&fx, "/p/Api.java", "route");
        assert!(route.contains("GET /y") && !route.contains("/x"), "{route}");
        let alpha = docs(&fx, "/p/A.java", "alpha");
        assert!(alpha.contains("GET /a"), "{alpha}");
    }

    /// 编辑一个文件后，别的文件里的普通方法上悬停不重新解析任何文件；编辑过的文件只重算它自己。
    #[test]
    fn edit_rechecks_only_the_edited_file() {
        use crate::hover;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@RestController class Api { @GetMapping("/x") String route() { return ""; } }
//- /p/A.java
package p;
class A { void alpha() {} }
//- /p/B.java
package p;
class B { void beta() {} }
"#,
        );
        for (path, name) in [("/p/A.java", "alpha"), ("/p/B.java", "beta")] {
            hover::hover(&fx.db, crate::WindowScope::All, at(&fx, path, name));
        }
        let a = fx.file_by_path("/p/A.java").source;
        let edited: std::sync::Arc<str> = a.text(&fx.db).replace("{}", "{ int i = 0; }").into();
        hir::edit_text(&mut fx.db, a, edited, base_db::salsa::Durability::LOW);

        let (_, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/B.java", "beta"),
            )
        });
        assert_eq!(executions.count("file_shapes"), 0, "{executions:?}");
        assert_eq!(executions.count("file_endpoints"), 0, "{executions:?}");
        assert_eq!(executions.count("endpoint_ranges"), 0, "{executions:?}");
        let (_, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/A.java", "alpha"),
            )
        });
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
        let (found, _) = ide_db::record_executions(&fx.db, || {
            hover::hover(
                &fx.db,
                crate::WindowScope::All,
                at(&fx, "/p/Api.java", "route"),
            )
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
    }

    /// 闸门只是提前返回：每个位置上找到的端点、每个方法的端点都和直接查整个工作区的一样。
    #[test]
    fn gate_keeps_every_endpoint() {
        use super::{endpoints_at, may_have_endpoint, workspace_endpoints};
        let fx = test_fixture::fixture(
            r#"
//- /web/Annotations.java
package web;
@interface RequestMapping { String[] value() default {}; String[] path() default {}; RequestMethod[] method() default {}; }
enum RequestMethod { GET, POST }
@interface GetMapping { String[] value() default {}; String[] path() default {}; }
@interface PostMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; String url() default ""; String path() default ""; }
@interface HttpExchange { String value() default ""; }
@interface GetExchange { String value() default ""; }
@interface Path { String value(); }
@interface GET {}
//- /web/UserApi.java
package web;
@RequestMapping("/api/users")
public interface UserApi {
    @GetMapping("/{id}") String get(long id);
    @PostMapping String create(String body);
    @RequestMapping(value = "/search", method = {RequestMethod.GET, RequestMethod.POST}) String search(String q);
    String unmapped();
}
//- /web/ResourceApi.java
package web;
@Path("/res")
public interface ResourceApi { @GET @Path("/one") String one(); }
//- /web/UserController.java
package web;
@RestController
public class UserController implements UserApi, ResourceApi {
    public String get(long id) { return ""; }
    public String create(String body) { return body; }
    public String search(String q) { return q; }
    public String unmapped() { return ""; }
    public String one() { return ""; }
    public String helper() { return ""; }
    @GetMapping("/own" + "/path") public String own() { return ""; }
}
//- /web/AbstractController.java
package web;
public abstract class AbstractController implements UserApi { public String get(long id) { return ""; } }
//- /web/UserClient.java
package web;
@FeignClient(name = "users", url = "http://host/base", path = "/v1")
public interface UserClient extends UserApi {}
//- /web/UserClientFallback.java
package web;
class UserClientFallback implements UserClient { public String get(long id) { return ""; } }
//- /web/DirectClient.java
package web;
@FeignClient("direct")
public interface DirectClient { @GetMapping({"/a", "/b"}) String direct(); }
//- /web/Exchange.java
package web;
@HttpExchange("/ex")
public interface Exchange { @GetExchange("/get") String fetch(); }
//- /web/Jaxrs.java
package web;
@Path("/jax")
public class Jaxrs { @GET @Path("/用户/{id}") public String user() { return ""; } }
//- /web/Outer.java
package web;
public class Outer {
    @RestController static class Inner { @PostMapping("/inner") public void post() {} }
    interface Nested { @GetMapping("/nested") String nested(); }
    static class NestedImpl implements Nested { public String nested() { return ""; } }
}
//- /web/Broken.java
package web;
@RestController
public class Broken extends Base {
    @GetMapping("/broken") public String broken( { return ""; }
    public String get(long id) { return ""
"#,
        );
        let db = &fx.db;
        let all = workspace_endpoints(db);
        assert!(all.len() > 15, "{all:?}");
        for file in &fx.files {
            let len = file.source.text(db).len() as u32;
            for offset in 0..=len {
                let offset = offset.into();
                let ungated: Vec<_> = all
                    .iter()
                    .filter(|e| e.file_id == file.file_id && e.contains(offset))
                    .cloned()
                    .collect();
                assert_eq!(
                    endpoints_at(db, crate::WindowScope::All, file.source, offset),
                    ungated,
                    "{} {offset:?}",
                    file.path
                );
            }
        }
        for e in all.iter() {
            let file = fx.files.iter().find(|f| f.file_id == e.file_id).unwrap();
            assert!(
                may_have_endpoint(db, file.source, |range| range == e.focus_range),
                "{e:?}"
            );
        }
    }

    fn values(arg: &str) -> Vec<String> {
        let source = format!("@A({arg}) class C {{}}");
        let parse = ast::CompilationUnit::parse(&source);
        let annotation = parse
            .syntax_node()
            .descendants()
            .find_map(ast::Annotation::cast)
            .unwrap();
        attribute_strings(&annotation, &["value"])
    }

    #[test]
    fn joins_whole_values_of_plain_string_literals() {
        assert_eq!(values(r#""/a" + "/b""#), ["/a/b"]);
        assert_eq!(values(r#"value = {"/a" + ("/b"), "/c"}"#), ["/a/b", "/c"]);
        // 不是整个属性值，或者带转义：和以前一样每个字面量各算一个
        assert_eq!(values(r#"c ? "/x" : "/y" + "/z""#), ["/x", "/y", "/z"]);
        assert_eq!(values(r#"P + "/a" + "/b""#), ["/a", "/b"]);
        assert_eq!(values(r#""/oct/\12" + "3""#).len(), 2);
        assert_eq!(values(r#""a\"" + "b""#).len(), 2);
    }

    #[test]
    fn joins_prefix_and_path() {
        assert_eq!(join_path("", ""), "/");
        assert_eq!(join_path("/api", ""), "/api");
        assert_eq!(join_path("/api/", "/users/{id}"), "/api/users/{id}");
        assert_eq!(join_path("api", "users/"), "/api/users");
        assert_eq!(join_path("", "/x"), "/x");
    }

    #[test]
    fn extracts_path_of_url() {
        assert_eq!(url_path("http://localhost:8080/api"), "/api");
        assert_eq!(url_path("https://users"), "");
        assert_eq!(url_path("${users.url}"), "");
        assert_eq!(url_path("/api"), "/api");
    }

    #[test]
    fn matches_paths_with_variables() {
        let score = |a: &str, b: &str| match_score(&segments(a), &segments(b));
        assert_eq!(score("/api/users/{id}", "/api/users/{userId}"), Some(6));
        assert_eq!(score("/api/users/{id:\\d+}", "/api/users/{id}"), Some(6));
        assert_eq!(score("/api/users/me", "/api/users/{id}"), Some(5));
        assert_eq!(score("/api/users", "/api/users/{id}"), None);
        assert_eq!(score("/api/orders/1", "/api/users/{id}"), None);
        assert_eq!(score("/files/a/b", "/files/**"), Some(2));
        assert_eq!(score("/", "/"), Some(0));
    }

    #[test]
    fn cross_class_static_constants_in_request_mapping() {
        use crate::navigation::workspace_symbols;
        let mut fx = test_fixture::fixture(
            r#"
//- /common/ApiUrlConstants.java
package common;
public class ApiUrlConstants {
    private static final String BASE = "/resource/iscmpurchase";
    public static final String GATEWAY_ADMIN = BASE;
    public static final String GATEWAY_OPEN = BASE + "/open";
}
//- /common/ApiPaths.java
package common;
public interface ApiPaths {
    String LIST_PATH = "/list";
}
//- /web/SupplierSettlementQueryController.java
package web;
import common.ApiPaths;
import common.ApiUrlConstants;
@RestController
@RequestMapping(ApiUrlConstants.GATEWAY_ADMIN + "/supplier/settlement")
public class SupplierSettlementQueryController {
    @PostMapping(ApiPaths.LIST_PATH)
    public String list() { return ""; }
}
//- /web/OpenSupplierSettlementQueryController.java
package web;
import common.ApiUrlConstants;
@RestController
@RequestMapping(ApiUrlConstants.GATEWAY_OPEN + "/supplier/settlement")
public class OpenSupplierSettlementQueryController {
    @PostMapping("/list")
    public String list() { return ""; }
}
//- /web/StaticImportController.java
package web;
import static common.ApiUrlConstants.GATEWAY_ADMIN;
@RestController
@RequestMapping(GATEWAY_ADMIN)
public class StaticImportController {
    @GetMapping({GATEWAY_ADMIN + "/a", "/b"})
    public String items() { return ""; }
}
//- /web/MissingConstController.java
package web;
@RestController
@RequestMapping(Missing.PREFIX + "/fallback")
public class MissingConstController {
    @GetMapping("/ok")
    public String ok() { return ""; }
}
"#,
        );
        let found = routes(&fx);
        for (route, class) in [
            (
                "POST /resource/iscmpurchase/supplier/settlement/list",
                "SupplierSettlementQueryController",
            ),
            (
                "POST /resource/iscmpurchase/open/supplier/settlement/list",
                "OpenSupplierSettlementQueryController",
            ),
            (
                "GET /resource/iscmpurchase/resource/iscmpurchase/a",
                "StaticImportController",
            ),
            ("GET /resource/iscmpurchase/b", "StaticImportController"),
            ("GET /fallback/ok", "MissingConstController"),
        ] {
            assert!(
                has_route(&found, route, class),
                "missing {route} {class}: {found:?}"
            );
        }

        let symbols: Vec<_> = workspace_symbols(
            &fx.db,
            crate::WindowScope::All,
            "/supplier/settlement",
            20,
            0,
        )
        .into_iter()
        .map(|t| (t.name.to_string(), t.container))
        .collect();
        assert_eq!(
            symbols,
            vec![
                (
                    "POST /resource/iscmpurchase/supplier/settlement/list".to_owned(),
                    Some("SupplierSettlementQueryController".to_owned()),
                ),
                (
                    "POST /resource/iscmpurchase/open/supplier/settlement/list".to_owned(),
                    Some("OpenSupplierSettlementQueryController".to_owned()),
                ),
            ]
        );

        let constants = fx.file_by_path("/common/ApiUrlConstants.java").source;
        let updated = constants
            .text(&fx.db)
            .replace("\"/resource/iscmpurchase\"", "\"/v2/iscmpurchase\"");
        hir::edit_text(
            &mut fx.db,
            constants,
            updated.into(),
            base_db::salsa::Durability::LOW,
        );
        let found = routes(&fx);
        assert!(
            has_route(
                &found,
                "POST /v2/iscmpurchase/supplier/settlement/list",
                "SupplierSettlementQueryController"
            ),
            "{found:?}"
        );
        assert!(
            has_route(
                &found,
                "POST /v2/iscmpurchase/open/supplier/settlement/list",
                "OpenSupplierSettlementQueryController"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn cross_class_constants_in_contract_and_inherited_endpoints() {
        let fx = test_fixture::fixture(
            r#"
//- /common/ApiUrlConstants.java
package common;
public class ApiUrlConstants {
    public static final String GATEWAY_ADMIN = "/resource/iscmpurchase";
    public static final String GATEWAY_OPEN = "/resource/iscmpurchase/open";
    public static final String DETAIL = "/detail";
}
//- /api/UserApi.java
package api;
import common.ApiUrlConstants;
@RequestMapping(ApiUrlConstants.GATEWAY_ADMIN + "/users")
public interface UserApi {
    @GetMapping(ApiUrlConstants.DETAIL)
    String detail();
}
//- /web/UserController.java
package web;
import api.UserApi;
@RestController
public class UserController implements UserApi {
    public String detail() { return ""; }
}
//- /web/BaseController.java
package web;
import common.ApiUrlConstants;
public abstract class BaseController {
    @GetMapping(ApiUrlConstants.DETAIL)
    public String detail() { return ""; }
}
//- /web/OpenController.java
package web;
import common.ApiUrlConstants;
@RestController
@RequestMapping(ApiUrlConstants.GATEWAY_OPEN + "/items")
public class OpenController extends BaseController {}
//- /client/PurchaseClient.java
package client;
import common.ApiUrlConstants;
@FeignClient(name = "purchase", path = ApiUrlConstants.GATEWAY_OPEN)
public interface PurchaseClient {
    @GetMapping("/items" + ApiUrlConstants.DETAIL)
    String detail();
}
"#,
        );
        let found = routes(&fx);
        assert!(
            has_route(
                &found,
                "GET /resource/iscmpurchase/users/detail",
                "UserController"
            ),
            "{found:?}"
        );
        assert!(
            has_route(
                &found,
                "GET /resource/iscmpurchase/open/items/detail",
                "OpenController"
            ),
            "{found:?}"
        );
        let nav = crate::navigation::goto_definition(
            &fx.db,
            crate::WindowScope::All,
            at(&fx, "/client/PurchaseClient.java", "detail()"),
        )
        .expect("Feign client resolves constant path");
        assert_eq!(nav.info.len(), 1, "{:?}", nav.info);
        assert_eq!(
            nav.info[0].file,
            crate::navigation::NavFile::Source(fx.file_by_path("/web/BaseController.java").file_id)
        );
    }
}
