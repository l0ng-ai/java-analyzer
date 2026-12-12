//! 声明上 javac 在语法分析或进入类时就拒绝、分析器的语法树照样接受的写法：重复的修饰符、没有返回
//! 类型的方法（名字和所在类型不同的“构造器”）、方法和记录头参数表末尾多余的逗号、不在最后的变长
//! 参数，以及类里既没有方法体也不是 abstract / native 的方法、有方法体的 native 方法。

use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn declaration_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    // 分词器可能和 javac 翻译得不一样的文件里，注释可能被当成代码
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(view.db, view.file)
    {
        return;
    }
    let mut push = |range, code, message| {
        out.push(Diagnostic {
            range,
            message,
            severity: Severity::Error,
            code,
            unused: false,
        })
    };
    for node in view.nodes() {
        match node.kind() {
            SyntaxKind::MODIFIER_LIST => {
                let mut seen = FxHashSet::default();
                let tokens = node.children_with_tokens().filter_map(|e| e.into_token());
                for token in tokens.filter(|t| !t.kind().is_trivia()) {
                    if !seen.insert(token.kind()) {
                        push(
                            token.text_range(),
                            DiagnosticCode::IllegalModifiers,
                            base_db::tr!("重复的修饰符", "repeated modifier"),
                        );
                    }
                }
            }
            SyntaxKind::PARAM_LIST => {
                let declares = node.parent().is_some_and(|p| {
                    matches!(
                        p.kind(),
                        SyntaxKind::METHOD_DECL
                            | SyntaxKind::CONSTRUCTOR_DECL
                            | SyntaxKind::RECORD_DECL
                    )
                });
                if !declares {
                    continue;
                }
                if let Some(comma) = trailing_comma(&node) {
                    push(
                        comma,
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "参数表末尾不能有逗号",
                            "illegal start of type: trailing comma in a parameter list"
                        ),
                    );
                }
                let params: Vec<_> = node.children().filter_map(ast::Param::cast).collect();
                let Some((_, init)) = params.split_last() else {
                    continue;
                };
                for param in init.iter().filter(|p| p.is_varargs()) {
                    push(
                        param.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "变长参数必须是最后一个参数",
                            "varargs parameter must be the last parameter"
                        ),
                    );
                }
            }
            SyntaxKind::CONSTRUCTOR_DECL => {
                let Some(name) = node.children().find_map(ast::Name::cast) else {
                    continue;
                };
                let Some(owner) = owner(&node) else {
                    continue;
                };
                // 接口和注解类型不能声明构造器（javac: <identifier> expected）
                if matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::trs!(
                            "接口不能声明构造器",
                            "interface cannot declare a constructor"
                        )
                        .to_owned(),
                    );
                    continue;
                }
                // 匿名类没有构造器；具名类型里只有和类型同名的才是构造器
                let owner_name = owner.children().find_map(ast::Name::cast);
                let anonymous = matches!(
                    owner.kind(),
                    SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
                );
                if anonymous
                    || owner_name.is_some_and(|o| {
                        // 非 ASCII 的名字可能按别的编码读，还可能带 javac 忽略的格式字符
                        o.text().is_ascii() && name.text().is_ascii() && o.text() != name.text()
                    })
                {
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "方法声明无效：需要返回类型",
                            "invalid method declaration; return type required"
                        ),
                    );
                }
            }
            SyntaxKind::FIELD_DECL => {
                let Some(owner) = owner(&node) else {
                    continue;
                };
                if !matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    continue;
                }
                let Some(field) = ast::FieldDecl::cast(node.clone()) else {
                    continue;
                };
                // 接口字段隐式 public static final，必须带初值（javac: = expected）
                for declarator in field.declarators() {
                    if declarator.initializer().is_some() {
                        continue;
                    }
                    let Some(name) = declarator.name() else {
                        continue;
                    };
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::trs!("接口字段必须有初值", "= expected").to_owned(),
                    );
                }
            }
            SyntaxKind::METHOD_DECL => {
                let Some(method) = ast::MethodDecl::cast(node.clone()) else {
                    continue;
                };
                let (Some(name), Some(owner)) = (method.name(), owner(&node)) else {
                    continue;
                };
                // 接口和注解里的方法另有规则
                if matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    continue;
                }
                let list = method.modifier_list();
                let has = |kind| list.as_ref().is_some_and(|l| l.has(kind));
                let range = name.syntax().text_range();
                if method.body().is_none()
                    && !has(SyntaxKind::ABSTRACT_KW)
                    && !has(SyntaxKind::NATIVE_KW)
                {
                    push(
                        range,
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "缺少方法体，或者声明为 abstract",
                            "missing method body, or declare abstract"
                        ),
                    );
                } else if method.body().is_some()
                    && has(SyntaxKind::NATIVE_KW)
                    // 记录里根本不能有 native 方法，javac 报的是修饰符不允许
                    && owner.kind() != SyntaxKind::RECORD_DECL
                {
                    push(
                        range,
                        DiagnosticCode::IllegalModifiers,
                        base_db::tr!(
                            "native 方法不能有方法体",
                            "native methods cannot have a body"
                        ),
                    );
                }
            }
            _ => {}
        }
    }
}

/// 成员所在的类型声明，匿名类是 `new` 表达式或枚举常量。
fn owner(member: &SyntaxNode) -> Option<SyntaxNode> {
    member
        .parent()
        .filter(|p| p.kind() == SyntaxKind::CLASS_BODY)?
        .parent()
}

fn trailing_comma(list: &SyntaxNode) -> Option<TextRange> {
    let mut tokens = list
        .children_with_tokens()
        .filter(|e| !e.kind().is_trivia())
        .collect::<Vec<_>>()
        .into_iter()
        .rev();
    if tokens.next()?.kind() != SyntaxKind::R_PAREN {
        return None;
    }
    let last = tokens.next()?;
    (last.kind() == SyntaxKind::COMMA).then(|| last.text_range())
}
