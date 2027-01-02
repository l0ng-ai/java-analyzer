//! 文档注释里的引用：`{@link Foo#bar(int)}`、`{@linkplain}`、`{@value}`、`@see`、
//! `@throws` / `@exception` 的类型，以及 `@param` 的形参名和类型参数（`@param <T>`）。
//!
//! 引用按被注释的声明所在的作用域解析：类型名走 import 和成员类型，`#member` 不写类型时
//! 在被注释的类（成员的注释里是它所在的类）、它的父类型和外层类里找。

use base_db::{Db, SourceFile};
use hir::{all_supers, class_data, method_sig, ClassId, Definition, FieldId, MethodId, Semantics};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize,
};

/// 文档注释里一个名字指向的东西。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocTarget {
    /// 类型路径的前若干段（`java.util.Map.Entry` 里的 `Map` 是 `["java", "util", "Map"]`）
    Type(Vec<String>),
    /// `Type#name` / `#name(params)`. Plain parameter lists retain
    /// normalized simple names; generic lists retain their written types so
    /// overload selection can resolve erased type identities exactly.
    Member {
        ty: Vec<String>,
        name: String,
        params: Option<Vec<String>>,
    },
    /// `@param name`
    Param(String),
    /// `@param <T>`
    TypeParam(String),
}

/// 文档注释里的一个名字（范围是文件里的绝对位置）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSegment {
    pub range: TextRange,
    pub target: DocTarget,
}

/// 文档注释里的全部引用名字。
pub fn doc_segments(token: &SyntaxToken) -> Vec<DocSegment> {
    let base = token.text_range().start();
    parse_segments(token.text())
        .into_iter()
        .map(|(start, len, target)| DocSegment {
            range: TextRange::at(
                base + TextSize::from(start as u32),
                TextSize::from(len as u32),
            ),
            target,
        })
        .collect()
}

/// 仅提取引用目标，供不需要源码位置的检查使用。`text` 是 `/** */` 注释，或者连续的 `///` 行。
pub fn doc_targets(text: &str) -> impl Iterator<Item = DocTarget> {
    let segments = if text.starts_with("///") {
        parse_segments(&crate::javadoc::markdown_to_block_tags(text))
    } else {
        parse_segments(text)
    };
    segments.into_iter().map(|(_, _, target)| target)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `(起点, 长度, 目标)`，位置相对注释文本。
fn parse_segments(text: &str) -> Vec<(usize, usize, DocTarget)> {
    let mut res = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(at) = text[i..].find('@').map(|p| p + i) {
        i = at + 1;
        let tag_end = text[i..]
            .find(|c: char| !c.is_ascii_alphabetic())
            .map_or(text.len(), |p| p + i);
        let tag = &text[i..tag_end];
        let inline = at > 0 && bytes[at - 1] == b'{';
        let block = !inline && at_line_start(text, at);
        let kind = match (tag, inline, block) {
            ("link" | "linkplain" | "value", true, _) => Some(TagKind::Reference),
            ("see", _, true) => Some(TagKind::Reference),
            ("throws" | "exception", _, true) => Some(TagKind::Type),
            ("param", _, true) => Some(TagKind::Param),
            _ => None,
        };
        let Some(kind) = kind else {
            continue;
        };
        // 标签名之后至少一个空白，再到引用本身
        let rest = &text[tag_end..];
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if trimmed.len() == rest.len() && !rest.is_empty() {
            continue;
        }
        let start = tag_end + (rest.len() - trimmed.len());
        i = start;
        match kind {
            TagKind::Param => parse_param(text, start, &mut res),
            TagKind::Type | TagKind::Reference => {
                let end = reference_end(text, start);
                if end > start {
                    parse_reference(
                        text,
                        start,
                        end,
                        matches!(kind, TagKind::Reference),
                        &mut res,
                    );
                    i = end;
                }
            }
        }
    }
    res
}

#[derive(Clone, Copy)]
enum TagKind {
    Reference,
    Type,
    Param,
}

/// `@` 前面这一行只有空白和 `*`（或者注释开头的 `/**`）。
fn at_line_start(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map_or(0, |p| p + 1);
    let prefix = &text[line_start..at];
    let prefix = prefix.strip_prefix("/**").unwrap_or(prefix);
    prefix.chars().all(|c| c.is_whitespace() || c == '*')
}

/// 引用在哪里结束：空白或 `}`，括号里的空白不算。
fn reference_end(text: &str, start: usize) -> usize {
    let mut depth = 0;
    for (offset, c) in text[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return start + offset + 1;
                }
            }
            '\n' | '\r' => return start + offset,
            '}' if depth == 0 => return start + offset,
            c if c.is_whitespace() && depth == 0 => return start + offset,
            _ => {}
        }
    }
    text.len()
}

fn parse_param(text: &str, start: usize, out: &mut Vec<(usize, usize, DocTarget)>) {
    let rest = &text[start..];
    if let Some(inner) = rest.strip_prefix('<') {
        let len = inner
            .find(|c: char| !is_ident_char(c))
            .unwrap_or(inner.len());
        if len > 0 && inner[len..].starts_with('>') {
            out.push((
                start + 1,
                len,
                DocTarget::TypeParam(inner[..len].to_owned()),
            ));
        }
        return;
    }
    let len = rest.find(|c: char| !is_ident_char(c)).unwrap_or(rest.len());
    if len > 0 {
        out.push((start, len, DocTarget::Param(rest[..len].to_owned())));
    }
}

/// 一条类型路径（`a.b.C`）的各段：`(起点, 长度, 到这一段为止的路径)`。
fn path_segments(text: &str, start: usize, end: usize) -> Vec<(usize, usize, Vec<String>)> {
    let mut res = Vec::new();
    let mut path = Vec::new();
    let mut seg_start = start;
    for part in text[start..end].split('.') {
        let len = part.len();
        if len == 0 || !part.chars().all(is_ident_char) {
            return res;
        }
        path.push(part.to_owned());
        res.push((seg_start, len, path.clone()));
        seg_start += len + 1;
    }
    res
}

/// Split only at parameter separators, not commas within type arguments.
fn parameter_parts(text: &str) -> Option<Vec<(usize, &str)>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '<' => depth = depth.checked_add(1)?,
            '>' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                parts.push((start, &text[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    parts.push((start, &text[start..]));
    Some(parts)
}

// Use the Java type parser for parameterized spellings rather than erasing
// angle brackets with string splits. The synthetic name supports signatures
// with no written parameter name, while the second parse supports those with
// one. This only runs for generic parameters. Syntax offsets inside the
// parameter are relative to this fixed prefix.
const GENERIC_PARAM_PREFIX: &str = "class DocParam { void m(";

fn generic_doc_param(parameter: &str) -> Option<ast::Param> {
    if !parameter.chars().all(|c| {
        is_ident_char(c)
            || c.is_whitespace()
            || matches!(c, '<' | '>' | ',' | '.' | '[' | ']' | '?')
    }) {
        return None;
    }
    for suffix in [" __doc_param", ""] {
        let source = format!("{GENERIC_PARAM_PREFIX}{parameter}{suffix}) {{}} }}");
        let parsed = ast::CompilationUnit::parse(&source);
        if !parsed.errors().is_empty() {
            continue;
        }
        let method = parsed
            .syntax_node()
            .descendants()
            .find_map(ast::MethodDecl::cast)?;
        let list = method.param_list()?;
        let mut params = list.params();
        let param = params.next()?;
        if params.next().is_some() || param.ty().is_none() || param.name().is_none() {
            continue;
        }
        // Empty type arguments and primitive type arguments are not Java
        // parameterized types (primitive arrays remain legal arguments).
        if param
            .syntax()
            .descendants()
            .filter_map(ast::TypeArgList::cast)
            .any(|list| {
                list.args().next().is_none()
                    || list.args().any(|arg| match arg {
                        ast::Type::PrimitiveType(_) => true,
                        ast::Type::WildcardType(wildcard) => {
                            matches!(wildcard.bound(), Some(ast::Type::PrimitiveType(_)))
                        }
                        _ => false,
                    })
            })
        {
            continue;
        }
        return Some(param);
    }
    None
}

fn generic_param_segments(
    param: &ast::Param,
    start: usize,
    out: &mut Vec<(usize, usize, DocTarget)>,
) {
    let Some(ty) = param.ty() else {
        return;
    };
    let mut segments = Vec::new();
    for class in ty.syntax().descendants().filter_map(ast::ClassType::cast) {
        let Some(name) = class.name_ref() else {
            continue;
        };
        let mut path = Vec::new();
        let mut current = Some(class);
        while let Some(segment) = current {
            let Some(name) = segment.name_ref() else {
                path.clear();
                break;
            };
            path.push(name.text().to_string());
            current = segment.qualifier();
        }
        if path.is_empty() {
            continue;
        }
        path.reverse();
        let range = name.syntax().text_range();
        let offset = usize::from(range.start()) - GENERIC_PARAM_PREFIX.len();
        segments.push((
            start + offset,
            usize::from(range.len()),
            DocTarget::Type(path),
        ));
    }
    segments.sort_by_key(|segment| segment.0);
    out.extend(segments);
}

fn parse_reference(
    text: &str,
    start: usize,
    end: usize,
    allow_member: bool,
    out: &mut Vec<(usize, usize, DocTarget)>,
) {
    let reference = &text[start..end];
    // `@see "书名"`、`@see <a href=…>`
    if reference.starts_with(['"', '<']) {
        return;
    }
    // 模块前缀 `java.base/java.util.List`
    let paren = reference.find('(').unwrap_or(reference.len());
    let hash = reference[..paren].find('#');
    let type_end_rel = hash.unwrap_or(paren);
    let module_end = reference[..type_end_rel].find('/').map_or(0, |p| p + 1);
    let type_start = start + module_end;
    let type_end = start + type_end_rel;
    let mut type_path = Vec::new();
    if type_end > type_start {
        for (s, len, path) in path_segments(text, type_start, type_end) {
            type_path = path.clone();
            out.push((s, len, DocTarget::Type(path)));
        }
        if type_path.is_empty() {
            return;
        }
    }
    let Some(hash) = hash.filter(|_| allow_member) else {
        return;
    };
    let name_start = start + hash + 1;
    let name_end = start + paren;
    let name = &text[name_start..name_end];
    if name.is_empty() || !name.chars().all(is_ident_char) {
        return;
    }
    let params = if paren < reference.len() {
        let generic_signature = reference[paren + 1..].contains(['<', '>']);
        if generic_signature && !reference.ends_with(')') {
            return;
        }
        let inner_start = start + paren + 1;
        // 去掉结尾的 `)`。引用在换行处被截断时，结尾可能是一个多字节字符：它不是 `)`，
        // 不能从中间切开。
        let inner_end = if reference.ends_with(|c: char| !c.is_ascii()) {
            end
        } else {
            end.saturating_sub(1).max(inner_start)
        };
        let inner = &text[inner_start..inner_end];
        let mut params = Vec::new();
        let Some(parts) = parameter_parts(inner) else {
            return;
        };
        for (offset, part) in parts {
            if generic_signature && part.trim().is_empty() {
                return;
            }
            let offset = inner_start + offset;
            if part.contains(['<', '>']) {
                let Some(param) = generic_doc_param(part) else {
                    // An incomplete generic spelling cannot identify an overload.
                    return;
                };
                generic_param_segments(&param, offset, out);
                params.push(part.trim().to_owned());
                continue;
            }
            let leading = part.len() - part.trim_start().len();
            let word = part
                .trim_start()
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("");
            let ty = word.trim_end_matches("...").trim_end_matches("[]");
            let ty = ty.trim_end_matches("[]");
            if !ty.is_empty() {
                let ty_start = offset + leading;
                for (s, len, path) in path_segments(text, ty_start, ty_start + ty.len()) {
                    out.push((s, len, DocTarget::Type(path)));
                }
                params.push(if generic_signature {
                    part.trim().to_owned()
                } else {
                    normalize_param(word)
                });
            }
        }
        Some(params)
    } else {
        None
    };
    out.push((
        name_start,
        name.len(),
        DocTarget::Member {
            ty: type_path,
            name: name.to_owned(),
            params,
        },
    ));
}

/// 文档里写的形参类型去掉限定名，`...` 当数组：`java.lang.String...` → `String[]`。
fn normalize_param(word: &str) -> String {
    let (base, varargs) = match word.strip_suffix("...") {
        Some(base) => (base, true),
        None => (word, false),
    };
    let simple = base.rsplit('.').next().unwrap_or(base);
    if varargs {
        format!("{simple}[]")
    } else {
        simple.to_owned()
    }
}

/// 文档注释所注释的声明：类型、方法、构造器、字段、枚举常量、记录。
pub fn documented_decl(token: &SyntaxToken) -> Option<SyntaxNode> {
    token.parent()
}

/// 解析文档注释里的名字时取作用域的节点。类的注释按类体里的作用域解析：
/// 类自己的成员类型和类型参数都看得见，`#member` 指的是它自己的成员。
pub fn doc_scope_node(token: &SyntaxToken) -> Option<SyntaxNode> {
    let decl = documented_decl(token)?;
    Some(if ast::TypeDecl::can_cast(decl.kind()) {
        decl.children()
            .find(|c| c.kind() == SyntaxKind::CLASS_BODY)
            .unwrap_or(decl)
    } else {
        decl
    })
}

/// 文档里引用方法时形参类型的写法：擦除后的类型，不带包名（嵌套类带外层类名），
/// 例如 `Map.Entry[]`、`int`、`Object`（类型参数擦除到上界）。
pub fn doc_param_type(db: &dyn Db, platform: hir::Platform, ty: &hir::Ty) -> String {
    match ty.erasure(db, platform) {
        hir::Ty::Array(element) => format!("{}[]", doc_param_type(db, platform, &element)),
        hir::Ty::Class(class, _) => {
            let name = class.binary_name(db);
            let simple = name.rsplit('/').next().unwrap_or(&name);
            simple.replace('$', ".")
        }
        other => other.display(db),
    }
}

/// 解析文档注释里的一个名字。
pub fn resolve_segment(
    db: &dyn Db,
    file: SourceFile,
    token: &SyntaxToken,
    target: &DocTarget,
) -> Option<Definition> {
    let platform = hir::Platform::of_file(db, file);
    let sema = Semantics::new(db);
    let decl = documented_decl(token)?;
    let scope = sema.type_scope(file, &doc_scope_node(token)?);
    let resolve_type = |path: &[String]| -> Option<Definition> {
        match hir::resolve_type_path(db, &scope, path)? {
            hir::TypeNs::Class(class) => Some(Definition::Class(class)),
            hir::TypeNs::TypeParam(param) => Some(Definition::TypeParam(param)),
        }
    };
    match target {
        DocTarget::Type(path) => resolve_type(path),
        DocTarget::Member { ty, name, params } => {
            let classes: Vec<ClassId> = if ty.is_empty() {
                // 被注释的类自己（成员的注释里是它所在的类），再往外层类找
                let mut res = Vec::new();
                let mut class = scope.class;
                while let Some(c) = class {
                    res.push(c);
                    class = hir::outer_class(db, c);
                }
                res
            } else {
                match resolve_type(ty)? {
                    Definition::Class(class) => vec![class],
                    _ => return None,
                }
            };
            if let Some(params) = params
                .as_ref()
                .filter(|params| params.iter().any(|param| param.contains(['<', '>'])))
            {
                let resolved = params
                    .iter()
                    .map(|param| strict_doc_param(db, &scope, param))
                    .collect::<Option<Vec<_>>>()?;
                return classes.into_iter().find_map(|class| {
                    find_exact_doc_member(db, platform, class, name, Some(&resolved))
                });
            }
            classes
                .into_iter()
                .find_map(|class| find_member(db, platform, class, name, params.as_deref()))
        }
        DocTarget::Param(name) | DocTarget::TypeParam(name) => {
            let type_param = matches!(target, DocTarget::TypeParam(_));
            let list_kinds: &[SyntaxKind] = if type_param {
                &[SyntaxKind::TYPE_PARAM_LIST]
            } else {
                &[SyntaxKind::PARAM_LIST]
            };
            let decl_name = decl
                .children()
                .filter(|child| list_kinds.contains(&child.kind()))
                .flat_map(|list| list.descendants().filter_map(ast::Name::cast))
                .find(|n| n.text() == name.as_str())?;
            sema.classify_name(file, &decl_name)
        }
    }
}

/// `class` 及其父类型里名为 `name` 的成员。`params` 给出时找方法（含构造器），按形参的
/// 简单类型名匹配，对不上时退回到个数相同的、再退回到同名的第一个。
fn find_member(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    name: &str,
    params: Option<&[String]>,
) -> Option<Definition> {
    let mut classes = vec![class];
    classes.extend(all_supers(db, class).iter().copied());
    for c in classes {
        let Some(data) = class_data(db, c) else {
            continue;
        };
        if params.is_none() {
            if let Some((idx, _)) = data.field_named(name) {
                return Some(Definition::Field(FieldId { class: c, idx }));
            }
        }
        let candidates: Vec<MethodId> = if data.name == name {
            data.constructors()
                .map(|(idx, _)| MethodId { class: c, idx })
                .collect()
        } else {
            data.methods_named(name)
                .map(|(idx, _)| MethodId { class: c, idx })
                .collect()
        };
        if candidates.is_empty() {
            continue;
        }
        let Some(params) = params else {
            return candidates.first().map(|m| Definition::Method(*m));
        };
        let matches_exactly = |method: &MethodId| {
            let sig = method_sig(db, *method);
            sig.params.len() == params.len()
                && sig.params.iter().zip(params).all(|(ty, written)| {
                    let shown = ty.erasure(db, platform).display(db);
                    let simple = strip_generics(&shown);
                    simple == *written || matches!(ty, hir::Ty::TypeParam(_))
                })
        };
        let found = candidates
            .iter()
            .find(|m| matches_exactly(m))
            .or_else(|| {
                candidates
                    .iter()
                    .find(|m| method_sig(db, **m).params.len() == params.len())
            })
            .or(candidates.first());
        return found.map(|m| Definition::Method(*m));
    }
    None
}

/// `java.util.List<String>[]` → `List[]`
fn strip_generics(shown: &str) -> String {
    let mut res = String::new();
    let mut depth = 0;
    for c in shown.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            _ if depth == 0 => res.push(c),
            _ => {}
        }
    }
    let dims = res.matches("[]").count();
    let base = res.trim_end_matches("[]");
    let simple = base.rsplit(['.', '$']).next().unwrap_or(base);
    format!("{simple}{}", "[]".repeat(dims))
}

/// A resolved source link in the already rendered hover documentation.
/// Offsets refer to the Markdown string, not the Java source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverDocLink {
    pub label: std::ops::Range<usize>,
    pub file_id: base_db::FileId,
    pub offset: TextSize,
}

fn strict_doc_type(db: &dyn Db, scope: &hir::TypeScope, path: &str) -> Option<hir::TypeNs> {
    let parts: Vec<_> = path.split('.').map(str::to_owned).collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.chars().all(is_ident_char))
    {
        return None;
    }
    hir::resolve_type_path(db, scope, &parts)
}

fn strict_doc_param(db: &dyn Db, scope: &hir::TypeScope, parameter: &str) -> Option<hir::Ty> {
    use hir::{PrimitiveType as P, Ty, TypeNs};
    if parameter.contains(['<', '>']) {
        let param = generic_doc_param(parameter)?;
        let ty = hir::lower_type_ref(db, scope, &hir::lower_param_type(&param));
        return (!ty.contains_unknown()).then_some(ty);
    }
    let mut words = parameter.split_whitespace();
    let mut word = words.next()?;
    // Javadoc also permits a parameter name. Do not guess if the written
    // type itself is incomplete (e.g. a separated array suffix).
    if let Some(name) = words.next() {
        if !name.chars().all(is_ident_char) || words.next().is_some() {
            return None;
        }
    }
    let mut dims = 0;
    if let Some(base) = word.strip_suffix("...") {
        word = base;
        dims += 1;
    }
    while let Some(base) = word.strip_suffix("[]") {
        word = base;
        dims += 1;
    }
    let mut ty = match word {
        "boolean" => Ty::Primitive(P::Boolean),
        "byte" => Ty::Primitive(P::Byte),
        "short" => Ty::Primitive(P::Short),
        "char" => Ty::Primitive(P::Char),
        "int" => Ty::Primitive(P::Int),
        "long" => Ty::Primitive(P::Long),
        "float" => Ty::Primitive(P::Float),
        "double" => Ty::Primitive(P::Double),
        _ => match strict_doc_type(db, scope, word)? {
            TypeNs::Class(class) => Ty::class(class),
            TypeNs::TypeParam(param) => Ty::TypeParam(param),
        },
    };
    for _ in 0..dims {
        ty = Ty::array(ty);
    }
    Some(ty)
}

// Unlike interactive definition lookup, never manufacture a hyperlink using
// the same-arity or first-overload fallback when the written reference does
// not resolve. Compare erased, resolved type identities, not simple names.
fn find_exact_doc_member(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    name: &str,
    params: Option<&[hir::Ty]>,
) -> Option<Definition> {
    let constructor = class_data(db, class).is_some_and(|data| data.name == name);
    let mut classes = vec![class];
    // Constructors belong to their owner and are never inherited.
    if !constructor {
        classes.extend(all_supers(db, class).iter().copied());
    }
    for c in classes {
        let Some(data) = class_data(db, c) else {
            continue;
        };
        if params.is_none() {
            if let Some((idx, _)) = data.field_named(name) {
                return Some(Definition::Field(FieldId { class: c, idx }));
            }
        }
        let candidates: Vec<_> = if constructor {
            data.constructors()
                .map(|(idx, _)| MethodId { class: c, idx })
                .collect()
        } else {
            data.methods_named(name)
                .map(|(idx, _)| MethodId { class: c, idx })
                .collect()
        };
        let mut matches = candidates.into_iter().filter(|method| {
            params.is_none_or(|params| {
                let sig = method_sig(db, *method);
                sig.params.len() == params.len()
                    && sig.params.iter().zip(params).all(|(actual, expected)| {
                        let actual = actual.erasure(db, platform);
                        let expected = expected.erasure(db, platform);
                        !actual.is_unknown() && !expected.is_unknown() && actual == expected
                    })
            })
        });
        if let Some(method) = matches.next() {
            return matches
                .next()
                .is_none()
                .then_some(Definition::Method(method));
        }
    }
    None
}

fn exact_doc_reference(
    db: &dyn Db,
    file: SourceFile,
    token: &SyntaxToken,
    reference: &str,
) -> Option<Definition> {
    // A module-qualified reference needs module-aware resolution; the current
    // type scope alone is insufficient to prove its destination.
    if reference.contains('/') {
        return None;
    }
    let sema = Semantics::new(db);
    let scope = sema.type_scope(file, &doc_scope_node(token)?);
    let Some((owner, member)) = reference.split_once('#') else {
        return Some(match strict_doc_type(db, &scope, reference)? {
            hir::TypeNs::Class(class) => Definition::Class(class),
            hir::TypeNs::TypeParam(param) => Definition::TypeParam(param),
        });
    };
    let (name, params) = if let Some((name, rest)) = member.split_once('(') {
        let rest = rest.strip_suffix(')')?;
        let params = if rest.trim().is_empty() {
            Vec::new()
        } else {
            parameter_parts(rest)?
                .into_iter()
                .map(|(_, param)| strict_doc_param(db, &scope, param))
                .collect::<Option<Vec<_>>>()?
        };
        (name, Some(params))
    } else {
        (member, None)
    };
    if name.is_empty() || !name.chars().all(is_ident_char) {
        return None;
    }
    let class = if owner.is_empty() {
        scope.class?
    } else {
        match strict_doc_type(db, &scope, owner)? {
            hir::TypeNs::Class(class) => class,
            _ => return None,
        }
    };
    // An explicit owner (or the documented class) is required; avoid guessing
    // an outer class when a closer declaration is ambiguous.
    find_exact_doc_member(
        db,
        hir::Platform::of_file(db, file),
        class,
        name,
        params.as_deref(),
    )
}

// Check the position before the inline-code label. Adding a Markdown link in
// a code block/span or in an existing link would change the rendered text.
fn prose_position(markdown: &str, offset: usize) -> bool {
    let mut position = 0;
    let mut ticks = None;
    let mut brackets = 0usize;
    for (line, code) in markdown
        .split_inclusive('\n')
        .zip(crate::javadoc::markdown_code_lines(markdown))
    {
        let end = position + line.len();
        if code || line.trim().is_empty() {
            ticks = None;
            brackets = 0;
        }
        if !code {
            let prefix = &line.as_bytes()[..offset.saturating_sub(position).min(line.len())];
            let mut i = 0;
            while i < prefix.len() {
                match prefix[i] {
                    b'`' => {
                        let count = prefix[i..].iter().take_while(|&&c| c == b'`').count();
                        if ticks == Some(count) {
                            ticks = None;
                        } else if ticks.is_none() {
                            ticks = Some(count);
                        }
                        i += count;
                        continue;
                    }
                    b'\\' if ticks.is_none() => {
                        i += 2;
                        continue;
                    }
                    b'[' if ticks.is_none() => brackets += 1,
                    b']' if ticks.is_none() => brackets = brackets.saturating_sub(1),
                    _ => {}
                }
                i += 1;
            }
        }
        if offset < end {
            return !code
                && ticks.is_none()
                && brackets == 0
                && !markdown[..offset].ends_with(['!', '\\']);
        }
        position = end;
    }
    false
}

/// Resolved links in a direct block Javadoc comment. Use private markers
/// during an additional render pass to obtain exact label ranges, rather
/// than searching for label text that may occur in code or elsewhere.
/// The marker-free rendering must match the normal docs byte for byte.
pub fn hover_doc_links(
    db: &dyn Db,
    file: SourceFile,
    token: &SyntaxToken,
    plain: &str,
) -> Vec<HoverDocLink> {
    const START: char = '\u{E001}';
    const END: char = '\u{E002}';
    let raw = token.text();
    if raw.contains([START, END]) || !raw.starts_with("/**") {
        return Vec::new();
    }
    let mut refs = Vec::new();
    let mut cursor = 0;
    while let Some(at) = raw[cursor..].find("{@") {
        let start = cursor + at;
        let inner_start = start + 2;
        let Some(end) = crate::javadoc::inline_tag_end(&raw[inner_start..]) else {
            break;
        };
        cursor = inner_start + end + 1;
        let inner = &raw[inner_start..cursor - 1];
        let Some(tag_end) = inner.find(char::is_whitespace) else {
            continue;
        };
        if !matches!(&inner[..tag_end], "link" | "linkplain") {
            continue;
        }
        let content = &inner[tag_end..];
        let reference_start = inner_start + tag_end + content.len() - content.trim_start().len();
        let reference_end = reference_end(raw, reference_start).min(cursor - 1);
        if reference_end <= reference_start
            || !raw[reference_end..cursor - 1]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        {
            continue;
        }
        let Some(def) = exact_doc_reference(db, file, token, &raw[reference_start..reference_end])
        else {
            continue;
        };
        let Some(source) = def.source(db) else {
            continue;
        };
        let file_id = source.file.file_id(db);
        if !base_db::file_entry(db, file_id)
            .is_some_and(|e| matches!(e.kind, base_db::FileKind::Workspace { .. }))
        {
            continue;
        }
        refs.push((start..cursor, file_id, source.focus_range.start()));
    }
    if refs.is_empty() {
        return Vec::new();
    }

    let mut marked = String::with_capacity(raw.len());
    let mut cursor = 0;
    for (id, (range, _, _)) in refs.iter().enumerate() {
        marked.push_str(&raw[cursor..range.start]);
        marked.push_str(&format!("{START}s{id}{END}"));
        marked.push_str(&raw[range.clone()]);
        marked.push_str(&format!("{START}e{id}{END}"));
        cursor = range.end;
    }
    marked.push_str(&raw[cursor..]);
    let rendered = crate::javadoc::javadoc_to_markdown(&marked);
    let mut clean = String::with_capacity(plain.len());
    let mut links = Vec::new();
    let mut rest = rendered.as_str();
    let mut pending = None;
    while let Some(at) = rest.find(START) {
        clean.push_str(&rest[..at]);
        rest = &rest[at + START.len_utf8()..];
        let Some(end) = rest.find(END) else {
            return Vec::new();
        };
        let marker = &rest[..end];
        rest = &rest[end + END.len_utf8()..];
        if let Some(id) = marker
            .strip_prefix('s')
            .and_then(|s| s.parse::<usize>().ok())
        {
            if pending.replace((id, clean.len())).is_some() {
                return Vec::new();
            }
        } else if let Some(id) = marker
            .strip_prefix('e')
            .and_then(|s| s.parse::<usize>().ok())
        {
            let Some((open, start)) = pending.take() else {
                return Vec::new();
            };
            if open != id || id >= refs.len() {
                return Vec::new();
            }
            let (_, file_id, offset) = &refs[id];
            links.push(HoverDocLink {
                label: start..clean.len(),
                file_id: *file_id,
                offset: *offset,
            });
        } else {
            return Vec::new();
        }
    }
    clean.push_str(rest);
    if pending.is_some() || links.len() != refs.len() || clean != plain {
        return Vec::new();
    }
    links.retain(|link| {
        let label = &plain[link.label.clone()];
        let inline_code = label
            .strip_prefix('`')
            .and_then(|label| label.strip_suffix('`'));
        inline_code.is_some_and(|label| !label.is_empty() && !label.contains(['`', '\n']))
            && prose_position(plain, link.label.start)
    });
    links
}

/// 光标在文档注释里的一个引用名字上时，它的范围和解析结果。
pub fn definition_at(
    db: &dyn Db,
    file: SourceFile,
    root: &SyntaxNode,
    offset: TextSize,
) -> Option<(TextRange, Definition)> {
    let token = root
        .token_at_offset(offset)
        .find(|t| t.kind() == SyntaxKind::DOC_COMMENT)?;
    let segment = doc_segments(&token)
        .into_iter()
        .find(|s| s.range.contains_inclusive(offset))?;
    let def = resolve_segment(db, file, &token, &segment.target)?;
    Some((segment.range, def))
}

/// 光标是否在文档注释里（在注释里时代码里的名字查找不适用）。
pub fn in_doc_comment(root: &SyntaxNode, offset: TextSize) -> bool {
    root.token_at_offset(offset).any(|t| {
        let range = t.text_range();
        t.kind() == SyntaxKind::DOC_COMMENT && range.start() < offset && offset < range.end()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<(String, DocTarget)> {
        parse_segments(text)
            .into_iter()
            .map(|(s, len, target)| (text[s..s + len].to_owned(), target))
            .collect()
    }

    #[test]
    fn parses_links_and_tags() {
        let text = "/**\n * See {@link java.util.List#get(int) get} and {@link #run}.\n * @param <T> the type\n * @param count how many\n * @throws IllegalStateException when\n * @see Map.Entry#getKey()\n * @see \"Book\"\n * mail me @param not a tag\n */";
        let got = names(text);
        let shown: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            shown,
            [
                "java",
                "util",
                "List",
                "int",
                "get",
                "run",
                "T",
                "count",
                "IllegalStateException",
                "Map",
                "Entry",
                "getKey"
            ]
        );
        assert_eq!(
            got[4].1,
            DocTarget::Member {
                ty: vec!["java".into(), "util".into(), "List".into()],
                name: "get".into(),
                params: Some(vec!["int".into()]),
            }
        );
        assert_eq!(
            got[5].1,
            DocTarget::Member {
                ty: vec![],
                name: "run".into(),
                params: None,
            }
        );
        assert_eq!(got[6].1, DocTarget::TypeParam("T".into()));
        assert_eq!(got[7].1, DocTarget::Param("count".into()));
    }

    /// #662：参数列表在换行处被截断时，结尾可能是多字节字符，不能把它当成 `)` 从中间切开。
    #[test]
    fn params_cut_at_a_multibyte_character() {
        let got = names("/**\n * {@link #run(汉\n * more}\n */");
        assert_eq!(
            got.last().unwrap().1,
            DocTarget::Member {
                ty: vec![],
                name: "run".into(),
                params: Some(vec!["汉".into()]),
            }
        );
    }

    #[test]
    fn parameterized_member_references_preserve_top_level_arity_and_type_segments() {
        let got = names("/** {@link #take(java.util.Map<java.lang.String, java.util.List<Thing>>[] items, int count)} */");
        assert_eq!(
            got.last().unwrap().1,
            DocTarget::Member {
                ty: vec![],
                name: "take".into(),
                params: Some(vec![
                    "java.util.Map<java.lang.String, java.util.List<Thing>>[] items".into(),
                    "int count".into()
                ]),
            },
        );
        assert!(got.contains(&("Thing".into(), DocTarget::Type(vec!["Thing".into()]))));
        assert!(got.contains(&(
            "Map".into(),
            DocTarget::Type(vec!["java".into(), "util".into(), "Map".into()])
        )));
        let malformed = names(
            "/** {@link #take(Map<String, 汉
 * more} */",
        );
        assert!(!malformed
            .iter()
            .any(|(_, target)| matches!(target, DocTarget::Member { .. })));
        let varargs = names("/** {@link #take(List<String>... rest)} */");
        assert_eq!(
            varargs.last().unwrap().1,
            DocTarget::Member {
                ty: vec![],
                name: "take".into(),
                params: Some(vec!["List<String>... rest".into()])
            }
        );
    }

    #[test]
    fn incomplete_generic_parameter_lists_do_not_guess_a_member() {
        for text in [
            "/** {@link #take(List<String>,)} */",
            "/** {@link #take(,List<String>)} */",
            "/** {@link #take(List<String> name\n * more} */",
        ] {
            assert!(
                !names(text)
                    .iter()
                    .any(|(_, target)| matches!(target, DocTarget::Member { .. })),
                "{text}",
            );
        }
    }

    #[test]
    fn varargs_and_spaces_in_params() {
        let got = names("/** {@link #m(String[], java.lang.Object... rest)} */");
        let member = got.last().unwrap();
        assert_eq!(
            member.1,
            DocTarget::Member {
                ty: vec![],
                name: "m".into(),
                params: Some(vec!["String[]".into(), "Object[]".into()]),
            }
        );
        assert_eq!(
            strip_generics("java.util.List<java.lang.String>[]"),
            "List[]"
        );
        assert_eq!(normalize_param("java.lang.Object..."), "Object[]");
    }
}
