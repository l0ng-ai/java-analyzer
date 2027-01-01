//! 带限定符的菱形匿名类（`outer.new Inner<>() {…}`）：父类要推断才知道，没有登记成类。
//! 按文件找出它们的父类型和声明的方法，供"跳转到实现"、类型层级和重命名使用。

use std::sync::Arc;

use base_db::{Db, SourceFile, WindowScope};
use hir::{ClassId, Semantics};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    TextRange,
};

/// 菱形匿名类里声明的一个方法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiamondMethod {
    pub name: SmolStr,
    pub arity: usize,
    pub name_range: TextRange,
    pub full_range: TextRange,
}

/// 一个菱形匿名类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiamondAnonymous {
    pub super_class: ClassId,
    /// `new` 表达式里的类型（`Comparator<>`）
    pub ty_range: TextRange,
    /// 整个 `new` 表达式
    pub full_range: TextRange,
    /// `new Comparator<>() {…}`
    pub label: SmolStr,
    pub methods: Vec<DiamondMethod>,
}

/// `<>` 后面是不是 `(…) {`。`rest` 从 `<>` 之后开始；代码没写完时返回 `None`。
fn diamond_has_body(rest: &str) -> Option<bool> {
    let bytes = rest.as_bytes();
    let mut depth = 0;
    let mut closed = false;
    let mut i = 0;
    loop {
        match *bytes.get(i)? {
            b if b.is_ascii_whitespace() => {}
            b'/' if bytes.get(i + 1) == Some(&b'/') => i += rest[i..].find(['\n', '\r'])?,
            b'/' if bytes.get(i + 1) == Some(&b'*') => i += rest[i + 2..].find("*/")? + 3,
            // 实参列表之后，或者没有实参列表（正在编辑的 `new Job<> {`，语法树仍有类体）
            b if closed || depth == 0 && b != b'(' => return Some(b == b'{'),
            // 实参里的 `{` 是块、数组、匿名类，或者漏写 `)` 的类体：交给语法树
            b'{' => return None,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                closed = depth == 0;
            }
            quote @ (b'"' | b'\'') => {
                let end: &[u8] = match quote {
                    b'"' if bytes[i..].starts_with(b"\"\"\"") => b"\"\"\"",
                    b'"' => b"\"",
                    _ => b"'",
                };
                i += end.len();
                while !bytes.get(i..)?.starts_with(end) {
                    i += if *bytes.get(i)? == b'\\' { 2 } else { 1 };
                }
                i += end.len() - 1;
            }
            _ => {}
        }
        i += 1;
    }
}

/// 文本里有没有 `x.new`（点后面可以有空白和注释）。
fn has_qualified_new(text: &str) -> bool {
    text.match_indices("new").any(|(at, _)| {
        let before = text[..at].trim_end();
        before.ends_with(['.', '/'])
    })
}

/// 文本里有没有 `x.new` 和 `<>(…) {`：绝大多数文件没有，不必解析。
#[salsa::tracked(returns(copy))]
fn has_diamond_body(db: &dyn Db, file: SourceFile) -> bool {
    let text = file.text(db);
    // Unicode 转义可以写成括号、引号或换行，这种文件交给语法树
    let escapes = text.contains("\\u");
    (escapes || has_qualified_new(text))
        && text
            .match_indices("<>")
            .any(|(at, _)| escapes || diamond_has_body(&text[at + 2..]).unwrap_or(true))
}

#[salsa::tracked(returns(clone))]
fn files_with_diamond_bodies(db: &dyn Db, ws: base_db::Workspace) -> Arc<Vec<SourceFile>> {
    let files = ws.files(db).workspace_files().into_iter();
    Arc::new(
        files
            .map(|(_, file)| file)
            .filter(|file| has_diamond_body(db, *file))
            .collect(),
    )
}

/// 文件里的菱形匿名类。
#[salsa::tracked(returns(clone))]
pub fn diamond_anonymous_classes(db: &dyn Db, file: SourceFile) -> Arc<Vec<DiamondAnonymous>> {
    if !has_diamond_body(db, file) {
        return Arc::default();
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut res = Vec::new();
    for new in root.descendants().filter_map(ast::NewExpr::cast) {
        let (Some(ty), Some(body)) = (new.ty(), new.body()) else {
            continue;
        };
        let ty_text = ty.syntax().text().to_string();
        if !ty_text.ends_with("<>") || sema.anonymous_class_of_body(file, body.syntax()).is_some() {
            continue;
        }
        let hir::Ty::Class(super_class, _) = sema.resolve_type(file, &ty) else {
            continue;
        };
        let methods = body
            .syntax()
            .children()
            .filter_map(ast::MethodDecl::cast)
            .filter_map(|m| {
                let name = m.name()?;
                Some(DiamondMethod {
                    name: name.text(),
                    arity: m.param_list().map_or(0, |p| p.params().count()),
                    name_range: name.syntax().text_range(),
                    full_range: m.syntax().text_range(),
                })
            })
            .collect();
        let label: String = ty_text.split_whitespace().collect::<Vec<_>>().join(" ");
        res.push(DiamondAnonymous {
            super_class,
            ty_range: ty.syntax().text_range(),
            full_range: new.syntax().text_range(),
            label: SmolStr::new(format!("new {label}() {{…}}")),
            methods,
        });
    }
    Arc::new(res)
}

/// `scope` 里父类型满足 `accept` 的菱形匿名类。`words` 非空时只看文本里出现了其中某个词的文件
/// （找覆写时传方法名，先按文本筛掉绝大多数文件）。
pub fn find_diamond_anonymous(
    db: &dyn Db,
    scope: WindowScope,
    words: &[&str],
    mut accept: impl FnMut(ClassId) -> bool,
) -> Vec<(SourceFile, DiamondAnonymous)> {
    let mut res = Vec::new();
    for &file in files_with_diamond_bodies(db, base_db::workspace(db)).iter() {
        db.unwind_if_revision_cancelled();
        let text = file.text(db);
        if !(words.is_empty() || words.iter().any(|w| text.contains(w)))
            || !scope.has_file(db, file.file_id(db))
        {
            continue;
        }
        for anon in diamond_anonymous_classes(db, file).iter() {
            if accept(anon.super_class) {
                res.push((file, anon.clone()));
            }
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::{diamond_has_body, has_qualified_new};

    #[test]
    fn qualified_new_scan() {
        for (text, expected) in [
            ("a.new B<>() {}", true),
            ("f()\n  . new B<>() {}", true),
            ("a./* b */new B<>() {}", true),
            ("x = new B<>() {}; renew();", false),
        ] {
            assert_eq!(has_qualified_new(text), expected, "{text}");
        }
    }

    #[test]
    fn diamond_body_scan() {
        for (rest, expected) in [
            ("() {}", Some(true)),
            ("();", Some(false)),
            (" ( a, (b) ) \n {", Some(true)),
            ("(a).b() {", Some(false)),
            (".class {", Some(false)),
            (r#"(")", '(', "\")") {"#, Some(true)),
            (r#"(')', '\'', '"') {"#, Some(true)),
            ("(\"\"\"\n ) \" \\\"\"\" \"\"\") {", Some(true)),
            ("(/* ) */ x // )\n) /* { */ ;", Some(false)),
            ("(/* ) */ x // )\n) // ;\n {", Some(true)),
            ("(new B<>() {}, a / b) {", None),
            ("( { void run() {} });", None),
            ("(() -> { run(); });", None),
            ("(\"中文)\") {", Some(true)),
            (" {", Some(true)),
            ("(a", None),
            ("() // {", None),
        ] {
            assert_eq!(diamond_has_body(rest), expected, "{rest}");
        }
    }
}
