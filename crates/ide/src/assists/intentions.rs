//! 小型的代码改写（意图操作）：加花括号、拆分 / 合并声明、翻转比较、三元表达式和 if 互转、
//! lambda 和方法引用互转、转成增强 for、switch 转成 `->` 形式、给构造器形参创建字段。
//!
//! 都只改当前文件，大多只看语法；要语义的（方法引用、增强 for 的元素类型）在拿不准时不提供。

use hir::{class_data, Definition, Ty};
use ide_db::TextEdit;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize,
};

use super::{fixes::import_for, Assist, AssistCtx, AssistKind};

fn cursor_token(ctx: &AssistCtx<'_>) -> Option<SyntaxToken> {
    match ctx.root.token_at_offset(ctx.range.start()) {
        syntax::TokenAtOffset::None => None,
        syntax::TokenAtOffset::Single(t) => Some(t),
        // 两个 token 的交界处：优先非空白的那个
        syntax::TokenAtOffset::Between(left, right) => {
            if right.kind().is_trivia() {
                Some(left)
            } else {
                Some(right)
            }
        }
    }
}

/// 节点之前最后一个非空白、非注释的 token。
fn prev_significant(node: &SyntaxNode) -> Option<SyntaxToken> {
    let mut token = node.first_token()?.prev_token();
    while let Some(t) = token {
        if !t.kind().is_trivia() {
            return Some(t);
        }
        token = t.prev_token();
    }
    None
}

/// `if` / `else` / `for` / `while` / `do` 的不带花括号的分支：加上花括号。
pub(super) fn add_braces(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(stmt) = token.parent_ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::IF_STMT
                | SyntaxKind::FOR_STMT
                | SyntaxKind::FOREACH_STMT
                | SyntaxKind::WHILE_STMT
                | SyntaxKind::DO_WHILE_STMT
        )
    }) else {
        return;
    };
    let bodies: Vec<ast::Stmt> = match stmt.kind() {
        SyntaxKind::IF_STMT => {
            let it = ast::IfStmt::cast(stmt.clone()).unwrap();
            let mut res: Vec<ast::Stmt> = it.then_branch().into_iter().collect();
            // `else if` 不加
            if let Some(other) = it.else_branch() {
                if !matches!(other, ast::Stmt::IfStmt(_)) {
                    res.push(other);
                }
            }
            res
        }
        SyntaxKind::FOR_STMT => ast::ForStmt::cast(stmt.clone())
            .and_then(|it| it.body())
            .into_iter()
            .collect(),
        SyntaxKind::FOREACH_STMT => ast::ForeachStmt::cast(stmt.clone())
            .and_then(|it| it.body())
            .into_iter()
            .collect(),
        SyntaxKind::WHILE_STMT => ast::WhileStmt::cast(stmt.clone())
            .and_then(|it| it.body())
            .into_iter()
            .collect(),
        _ => ast::DoWhileStmt::cast(stmt.clone())
            .and_then(|it| it.body())
            .into_iter()
            .collect(),
    };
    let unbraced: Vec<ast::Stmt> = bodies
        .into_iter()
        .filter(|b| !matches!(b, ast::Stmt::Block(_) | ast::Stmt::EmptyStmt(_)))
        .collect();
    if unbraced.is_empty() {
        return;
    }
    // 光标在语句头上或者在某个不带花括号的分支里
    let offset = ctx.range.start();
    let in_body = unbraced
        .iter()
        .any(|b| b.syntax().text_range().contains_inclusive(offset));
    let header_end = unbraced[0].syntax().text_range().start();
    if !in_body && offset > header_end {
        // 光标在 `else` 关键字上也算
        let on_else = token.kind() == SyntaxKind::ELSE_KW;
        if !on_else {
            return;
        }
    }
    let indent = ctx.indent_at(stmt.text_range().start());
    let mut edits = Vec::new();
    for body in &unbraced {
        let Some(prev) = prev_significant(body.syntax()) else {
            return;
        };
        let text = body.syntax().text().to_string();
        // 后面紧跟着 `else` / `while` 时把它们接到右花括号的同一行
        let mut end = body.syntax().text_range().end();
        let mut tail = "";
        let mut next = body.syntax().last_token().and_then(|t| t.next_token());
        while let Some(t) = next.clone().filter(|t| t.kind().is_trivia()) {
            if t.kind() != SyntaxKind::WHITESPACE {
                break;
            }
            next = t.next_token();
        }
        if let Some(t) =
            next.filter(|t| matches!(t.kind(), SyntaxKind::ELSE_KW | SyntaxKind::WHILE_KW))
        {
            end = t.text_range().start();
            tail = " ";
        }
        edits.push(TextEdit::replace(
            TextRange::new(prev.text_range().end(), end),
            format!(" {{\n{indent}    {}\n{indent}}}{tail}", text.trim()),
        ));
    }
    out.push(ctx.assist(
        "add_braces",
        base_db::trs!("加上花括号", "Add braces"),
        AssistKind::RefactorRewrite,
        edits,
    ));
}

/// A final primitive/String initialized with a constant expression is a
/// constant variable; splitting/joining the assignment changes that status.
fn changes_constant_variable(
    ctx: &AssistCtx<'_>,
    decl: &ast::LocalVarDecl,
    declarator: &ast::VariableDeclarator,
    value: &ast::Expr,
) -> bool {
    if declarator.extra_dims() != 0
        || !decl
            .modifier_list()
            .is_some_and(|mods| mods.has(SyntaxKind::FINAL_KW))
    {
        return false;
    }
    let Some(ty) = decl.ty() else {
        return false;
    };
    let ty = ctx.sema.resolve_type(ctx.file, &ty);
    if !(ty.contains_unknown()
        || ty.is_primitive()
        || ty
            .as_class()
            .is_some_and(|class| class.binary_name(ctx.db) == "java/lang/String"))
    {
        return false;
    }
    let Some(body) = ctx.sema.body_of(ctx.file, value.syntax()) else {
        return false;
    };
    // Runtime reads are proven Never by the shared evaluator and remain
    // editable. Unknown (e.g. a depth-limited constant chain) cannot prove
    // that changing initialization is safe, so stay conservative there.
    !matches!(
        hir::strict_expr_constant(ctx.db, &ctx.sema.infer(body), value.syntax()),
        Err(hir::NoConstant::Never)
    )
}

fn declaration_edit_start(ctx: &AssistCtx<'_>, start: TextSize, delimiter: TextSize) -> TextSize {
    let text = &ctx.text[usize::from(start)..usize::from(delimiter)];
    start + TextSize::of(text.trim_end_matches([' ', '\t']))
}

fn declaration_edit_loses_comment(ctx: &AssistCtx<'_>, start: TextSize, end: TextSize) -> bool {
    let text = &ctx.text[usize::from(start)..usize::from(end)];
    text.contains("//") || text.contains("/*")
}

/// `T x = e;` 拆成 `T x;` 和 `x = e;`。
pub(super) fn split_declaration(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(decl) = token.parent_ancestors().find_map(ast::LocalVarDecl::cast) else {
        return;
    };
    // 只在声明的头部（初值之前）提供
    let mut declarators = decl.declarators();
    let (Some(declarator), None) = (declarators.next(), declarators.next()) else {
        return;
    };
    let (Some(name), Some(init), Some(ty)) =
        (declarator.name(), declarator.initializer(), decl.ty())
    else {
        return;
    };
    if ctx.range.start() > init.syntax().text_range().start() {
        return;
    }
    let ty_text = ty.syntax().text().to_string();
    if ty_text == "var"
        || changes_constant_variable(ctx, &decl, &declarator, &init)
        || decl
            .syntax()
            .parent()
            .is_some_and(|p| p.kind() != SyntaxKind::BLOCK)
    {
        return;
    }
    let Some(eq) = declarator
        .syntax()
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| token.kind() == SyntaxKind::EQ)
    else {
        return;
    };
    if declaration_edit_loses_comment(
        ctx,
        eq.text_range().end(),
        init.syntax().text_range().start(),
    ) || declaration_edit_loses_comment(
        ctx,
        init.syntax().text_range().end(),
        decl.syntax().text_range().end(),
    ) {
        return;
    }
    let rhs = if init.syntax().kind() == SyntaxKind::ARRAY_INITIALIZER {
        if declarator.extra_dims() > 0 {
            return;
        }
        format!("new {ty_text} {}", init.syntax().text())
    } else {
        init.syntax().text().to_string()
    };
    let indent = ctx.indent_at(decl.syntax().text_range().start());
    let edit = TextEdit::replace(
        TextRange::new(
            declaration_edit_start(
                ctx,
                name.syntax().text_range().end(),
                eq.text_range().start(),
            ),
            decl.syntax().text_range().end(),
        ),
        format!(";\n{indent}{} = {rhs};", name.text()),
    );
    out.push(ctx.assist(
        "split_declaration",
        base_db::trs!("拆分声明和赋值", "Split declaration and assignment"),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}

/// `T x;` 后面紧跟着 `x = e;`：合并成 `T x = e;`。
pub(super) fn join_declaration(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(decl) = token.parent_ancestors().find_map(ast::LocalVarDecl::cast) else {
        return;
    };
    let mut declarators = decl.declarators();
    let (Some(declarator), None) = (declarators.next(), declarators.next()) else {
        return;
    };
    let Some(name) = declarator.name() else {
        return;
    };
    if declarator.initializer().is_some() {
        return;
    }
    let Some(next) = decl.syntax().next_sibling() else {
        return;
    };
    let Some(assign) = ast::ExprStmt::cast(next.clone()).and_then(|s| s.expr()) else {
        return;
    };
    let ast::Expr::AssignExpr(assign) = assign else {
        return;
    };
    let Some(op) = assign.op_token() else {
        return;
    };
    let is_plain_assign = op.kind() == SyntaxKind::EQ;
    let (Some(ast::Expr::NameExpr(lhs)), Some(rhs)) = (assign.lhs(), assign.rhs()) else {
        return;
    };
    if !is_plain_assign
        || lhs.syntax().text() != name.text().as_str()
        || changes_constant_variable(ctx, &decl, &declarator, &rhs)
    {
        return;
    }
    let Some(lhs_name) = lhs.name_ref() else {
        return;
    };
    let Some(def) = ctx.sema.classify_name(ctx.file, &name) else {
        return;
    };
    if ctx.sema.classify_name_ref(ctx.file, &lhs_name) != Some(def) {
        return;
    }
    let Some(semi) = decl
        .syntax()
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| token.kind() == SyntaxKind::SEMICOLON)
    else {
        return;
    };
    if declaration_edit_loses_comment(
        ctx,
        decl.syntax().text_range().end(),
        next.text_range().start(),
    ) || declaration_edit_loses_comment(
        ctx,
        lhs.syntax().text_range().end(),
        rhs.syntax().text_range().start(),
    ) || declaration_edit_loses_comment(
        ctx,
        rhs.syntax().text_range().end(),
        next.text_range().end(),
    ) {
        return;
    }
    let edit = TextEdit::replace(
        TextRange::new(
            declaration_edit_start(
                ctx,
                name.syntax().text_range().end(),
                semi.text_range().start(),
            ),
            next.text_range().end(),
        ),
        format!(" = {};", rhs.syntax().text()),
    );
    out.push(ctx.assist(
        "join_declaration",
        base_db::trs!("合并声明和赋值", "Join declaration and assignment"),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}

/// 只由字面量和不会抛异常的运算组成：放到哪里先求值都一样。
fn is_constant_operand(expr: &ast::Expr) -> bool {
    expr.syntax().descendants().all(|n| match n.kind() {
        SyntaxKind::LITERAL | SyntaxKind::PAREN_EXPR => true,
        SyntaxKind::BINARY_EXPR => ast::BinaryExpr::cast(n)
            .and_then(|b| b.op_kind())
            .is_some_and(|op| !matches!(op, SyntaxKind::SLASH | SyntaxKind::PERCENT)),
        SyntaxKind::UNARY_EXPR => ast::UnaryExpr::cast(n)
            .and_then(|u| u.op_token())
            .is_some_and(|t| !matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)),
        _ => false,
    })
}

/// 求值既没有副作用也不会抛异常：字面量、基本类型的局部变量 / 字段（`x`、`this.x`）和
/// 除 `/`、`%` 以外的运算。引用类型的名字可能因拆箱抛空指针异常，不算。
fn cannot_fail(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> bool {
    let primitive = |n: &SyntaxNode| {
        ast::Expr::cast(n.clone())
            .and_then(|e| ctx.sema.type_of_expr(ctx.file, &e))
            .is_some_and(|ty| matches!(ty, Ty::Primitive(_)))
    };
    expr.syntax().descendants().all(|n| match n.kind() {
        SyntaxKind::LITERAL | SyntaxKind::PAREN_EXPR | SyntaxKind::NAME_REF => true,
        SyntaxKind::THIS_EXPR => n
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::FIELD_ACCESS),
        SyntaxKind::NAME_EXPR => primitive(&n),
        SyntaxKind::FIELD_ACCESS => {
            ast::FieldAccess::cast(n.clone())
                .and_then(|f| f.receiver())
                .is_some_and(|r| matches!(r, ast::Expr::ThisExpr(_)))
                && primitive(&n)
        }
        SyntaxKind::BINARY_EXPR => ast::BinaryExpr::cast(n)
            .and_then(|b| b.op_kind())
            .is_some_and(|op| !matches!(op, SyntaxKind::SLASH | SyntaxKind::PERCENT)),
        SyntaxKind::UNARY_EXPR => ast::UnaryExpr::cast(n)
            .and_then(|u| u.op_token())
            .is_some_and(|t| !matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)),
        _ => false,
    })
}

/// Only flip calls to the conventional instance `equals(Object)`, not an
/// overload with a different declared parameter (even after substitution).
fn is_object_equals(db: &dyn base_db::Db, method: hir::MethodId) -> bool {
    let sig = hir::method_sig(db, method);
    hir::method_flags(db, method).is_some_and(|flags| !flags.is_static())
        && sig.n_type_params == 0
        && !sig.varargs
        && sig.ret == Ty::BOOLEAN
        && matches!(sig.params.as_slice(), [Ty::Class(class, args)]
            if args.is_empty() && class.binary_name(db) == "java/lang/Object")
}

/// A flipped equals is allowed to change null behavior and evaluation order
/// (that is often why a user requests it), but must still be a valid call to
/// equals(Object). In particular, a bare super cannot become an argument.
fn can_flip_equals(
    ctx: &AssistCtx<'_>,
    call: &ast::MethodCall,
    receiver: &ast::Expr,
    arg: &ast::Expr,
) -> bool {
    if call.type_arg_list().is_some() || matches!(receiver, ast::Expr::SuperExpr(_)) {
        return false;
    }
    // The former argument becomes a standalone receiver expression. The type
    // inferred under the Object invocation target can hide a narrower type
    // for a poly conditional/switch, or an anonymous class's own overload.
    let mut flipped_receiver = arg.clone();
    while let ast::Expr::ParenExpr(paren) = &flipped_receiver {
        let Some(inner) = paren.expr() else {
            return false;
        };
        flipped_receiver = inner;
    }
    if matches!(
        &flipped_receiver,
        ast::Expr::ConditionalExpr(_) | ast::Expr::SwitchExpr(_)
    ) || matches!(&flipped_receiver, ast::Expr::NewExpr(new) if new.body().is_some())
    {
        return false;
    }
    let (Some(receiver_ty), Some(arg_ty)) = (
        ctx.sema.type_of_expr(ctx.file, receiver),
        ctx.sema.type_of_expr(ctx.file, arg),
    ) else {
        return false;
    };
    let reference =
        |ty: &Ty| ty.is_reference() && !ty.contains_unknown() && !matches!(ty, Ty::Null);
    if !reference(&receiver_ty) || !reference(&arg_ty) {
        return false;
    }
    let Some(body) = ctx.sema.body_of(ctx.file, call.syntax()) else {
        return false;
    };
    let infer = ctx.sema.infer(body);
    let Some(info) = call
        .arg_list()
        .and_then(|args| infer.call_info(args.syntax().text_range()))
    else {
        return false;
    };
    if !info.choice_certain || !info.chosen.is_some_and(|m| is_object_equals(ctx.db, m)) {
        return false;
    }
    let platform = hir::Platform::of_file(ctx.db, ctx.file);
    let candidates = hir::lookup_methods(ctx.db, platform, &arg_ty, "equals");
    // The old receiver was typed without an invocation target. In the flipped
    // call, a generic call, diamond creation, or conditional argument can be
    // target-typed by an overload. Don't use its old type to prove that such a
    // one-argument overload cannot win. With no competing overload, the
    // expected Object type imposes no additional type constraint.
    let competes = |candidate: &hir::MethodCandidate| {
        let sig = hir::method_sig(ctx.db, candidate.id);
        !is_object_equals(ctx.db, candidate.id)
            && (sig.params.len() == 1 || (sig.varargs && sig.params.len() == 2))
    };
    if info.candidates.iter().any(competes) || candidates.iter().any(competes) {
        return false;
    }
    let candidates: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| {
            hir::method_flags(ctx.db, candidate.id).is_some_and(|flags| {
                hir::is_accessible_via(
                    ctx.db,
                    flags,
                    candidate.id.class,
                    Some(body.class()),
                    &arg_ty,
                )
            })
        })
        .collect();
    hir::resolve_call(
        ctx.db,
        platform,
        &candidates,
        &[hir::Arg::Ty(receiver_ty)],
        &[],
        &[],
    )
    .is_some_and(|resolved| {
        resolved.applicable
            && resolved.ambiguous.is_none()
            && !resolved.tentative
            && is_object_equals(ctx.db, resolved.method)
    })
}

/// 翻转比较：`a == b` → `b == a`，`a < b` → `b > a`；`a.equals(b)` → `b.equals(a)`。
pub(super) fn flip_binary(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if let Some(binary) = token.parent().and_then(ast::BinaryExpr::cast) {
        let Some(op) = binary.op_token() else {
            return;
        };
        if op.text_range() != token.text_range() {
            return;
        }
        let flipped = match op.text() {
            "==" => "==",
            "!=" => "!=",
            "<" => ">",
            ">" => "<",
            "<=" => ">=",
            ">=" => "<=",
            "&&" => "&&",
            "||" => "||",
            _ => return,
        };
        let (Some(lhs), Some(rhs)) = (binary.lhs(), binary.rhs()) else {
            return;
        };
        // `a == b == c` 这类链只翻转最外层两边的写法会改变结合方式，不提供
        if matches!(rhs, ast::Expr::BinaryExpr(_)) && !matches!(op.text(), "&&" | "||") {
            return;
        }
        // 交换两边会改变求值顺序：`&&` / `||` 还会改变哪一边被短路掉，两边都必须既没有副作用
        // 也不会抛异常；比较运算两边都要没有副作用，或者有一边是常量
        let safe = if matches!(op.text(), "&&" | "||") {
            cannot_fail(ctx, &lhs) && cannot_fail(ctx, &rhs)
        } else {
            (super::refactor::is_pure_argument(&lhs) && super::refactor::is_pure_argument(&rhs))
                || is_constant_operand(&lhs)
                || is_constant_operand(&rhs)
        };
        if !safe {
            return;
        }
        let text = format!("{} {flipped} {}", rhs.syntax().text(), lhs.syntax().text());
        out.push(ctx.assist(
            "flip_binary",
            base_db::tr!("翻转 `{}`", "Flip `{}`", op.text()),
            AssistKind::RefactorRewrite,
            vec![TextEdit::replace(binary.syntax().text_range(), text)],
        ));
        return;
    }
    // `a.equals(b)`
    let Some(call) = token
        .parent()
        .and_then(ast::NameRef::cast)
        .and_then(|n| n.syntax().parent())
        .and_then(ast::MethodCall::cast)
    else {
        return;
    };
    if call.name_ref().map(|n| n.text()).as_deref() != Some("equals") {
        return;
    }
    let (Some(receiver), Some(args)) = (call.receiver(), call.arg_list()) else {
        return;
    };
    let mut args = args.args();
    let (Some(arg), None) = (args.next(), args.next()) else {
        return;
    };
    if !can_flip_equals(ctx, &call, &receiver, &arg) {
        return;
    }
    let arg_text = match &arg {
        ast::Expr::NameExpr(_)
        | ast::Expr::FieldAccess(_)
        | ast::Expr::MethodCall(_)
        | ast::Expr::Literal(_)
        | ast::Expr::ThisExpr(_)
        | ast::Expr::ParenExpr(_) => arg.syntax().text().to_string(),
        _ => format!("({})", arg.syntax().text()),
    };
    out.push(ctx.assist(
        "flip_equals",
        base_db::trs!("翻转 `equals()`", "Flip `equals()`"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(
            call.syntax().text_range(),
            format!("{arg_text}.equals({})", receiver.syntax().text()),
        )],
    ));
}

/// 去掉一层外面的花括号：只有一条语句的块返回那条语句。
fn single_statement(stmt: &ast::Stmt) -> Option<ast::Stmt> {
    match stmt {
        ast::Stmt::Block(block) => {
            let mut stmts = block.statements();
            match (stmts.next(), stmts.next()) {
                (Some(only), None) => Some(only),
                _ => None,
            }
        }
        other => Some(other.clone()),
    }
}

/// The conditional operator may promote differing numeric or boxed operands
/// before the surrounding assignment/return conversion (JLS 15.25). Preserve
/// those conversions by requiring equal known types or ordinary reference
/// operands, including null with a non-unboxable reference.
fn conditional_branches_safe(ctx: &AssistCtx<'_>, a: &ast::Expr, b: &ast::Expr) -> bool {
    let (Some(a), Some(b)) = (
        ctx.sema.type_of_expr(ctx.file, a),
        ctx.sema.type_of_expr(ctx.file, b),
    ) else {
        return false;
    };
    if a.contains_unknown()
        || b.contains_unknown()
        || matches!(a, Ty::Void)
        || matches!(b, Ty::Void)
    {
        return false;
    }
    if a == b {
        return true;
    }
    let ordinary_reference =
        |ty: &Ty| matches!(ty, Ty::Class(..) | Ty::Array(_)) && ty.unboxed(ctx.db).is_none();
    (ordinary_reference(&a) && ordinary_reference(&b))
        || (matches!(a, Ty::Null) && ordinary_reference(&b))
        || (ordinary_reference(&a) && matches!(b, Ty::Null))
}

/// A movable receiver must be a name or a chain of plain field reads.
/// Collect every binding along the chain, and return whether evaluating the
/// chain can throw; evaluating the final field assignment is handled separately.
fn conditional_receiver_bindings(
    ctx: &AssistCtx<'_>,
    receiver: &ast::Expr,
    bindings: &mut Vec<Definition>,
) -> Option<bool> {
    let (def, mut may_throw, dereference) = match receiver {
        ast::Expr::ParenExpr(paren) => {
            return conditional_receiver_bindings(ctx, &paren.expr()?, bindings);
        }
        ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_) => return Some(false),
        ast::Expr::NameExpr(name) => (
            ctx.sema.classify_name_ref(ctx.file, &name.name_ref()?)?,
            false,
            false,
        ),
        ast::Expr::FieldAccess(access) => {
            let may_throw = conditional_receiver_bindings(ctx, &access.receiver()?, bindings)?;
            // An empty path means this/super; a class qualifier does not
            // evaluate an instance either.
            let dereference = bindings
                .last()
                .is_some_and(|def| !matches!(def, Definition::Class(_)));
            (
                ctx.sema.classify_name_ref(ctx.file, &access.name_ref()?)?,
                may_throw,
                dereference,
            )
        }
        _ => return None,
    };
    match &def {
        Definition::Field(field) => {
            let flags = hir::field_flags(ctx.db, *field)?;
            // A volatile read or a static read that triggers another class's
            // initialization is not an ordinary field snapshot.
            if flags.contains(hir::Modifiers::VOLATILE)
                || (flags.is_static()
                    && ctx
                        .sema
                        .body_of(ctx.file, receiver.syntax())
                        .is_none_or(|body| body.class() != field.class))
            {
                return None;
            }
            may_throw |= dereference && !flags.is_static();
        }
        Definition::Local(local) => {
            let inference = hir::infer(ctx.db, local.body);
            if matches!(
                inference.local(local.id).kind,
                hir::LocalKind::LocalClassField | hir::LocalKind::LocalClassMethod
            ) {
                // These are not ordinary local slots, and do not expose the
                // field modifiers needed to rule out a volatile read.
                return None;
            }
        }
        Definition::Class(_) | Definition::Package(_) => {}
        _ => return None,
    }
    bindings.push(def);
    Some(may_throw)
}

fn unparenthesized(mut expr: ast::Expr) -> Option<ast::Expr> {
    while let ast::Expr::ParenExpr(paren) = expr {
        expr = paren.expr()?;
    }
    Some(expr)
}

/// The condition can affect a field receiver through explicit effects or
/// implicit calls (class initialization, converting an object to a string).
fn conditional_changes_receiver(ctx: &AssistCtx<'_>, condition: &ast::Expr) -> bool {
    condition.syntax().descendants().any(|node| {
        if matches!(node.kind(), SyntaxKind::METHOD_CALL | SyntaxKind::NEW_EXPR)
            || super::refactor::write_target(&node).is_some()
        {
            return true;
        }
        let synchronizes_or_initializes = ast::NameRef::cast(node.clone())
            .and_then(|name| ctx.sema.classify_name_ref(ctx.file, &name))
            .is_some_and(|def| match def {
                Definition::Field(field) => hir::field_flags(ctx.db, field).is_some_and(|flags| {
                    // A volatile acquire can publish a different field receiver.
                    flags.contains(hir::Modifiers::VOLATILE)
                        || (flags.is_static()
                            && ctx
                                .sema
                                .body_of(ctx.file, &node)
                                .is_none_or(|body| body.class() != field.class)
                            && hir::field_constant(ctx.db, field).is_none())
                }),
                Definition::Local(local) => {
                    let inference = hir::infer(ctx.db, local.body);
                    matches!(
                        inference.local(local.id).kind,
                        hir::LocalKind::LocalClassField | hir::LocalKind::LocalClassMethod
                    )
                }
                _ => false,
            });
        if synchronizes_or_initializes {
            return true;
        }
        if let Some(binary) = ast::BinaryExpr::cast(node) {
            let is_string = |ty: &Ty| {
                matches!(ty, Ty::Class(class, _) if class.binary_name(ctx.db) == "java/lang/String")
            };
            if binary.op_kind() == Some(SyntaxKind::PLUS)
                && ctx
                    .sema
                    .type_of_expr(ctx.file, &ast::Expr::BinaryExpr(binary.clone()))
                    .is_some_and(|ty| is_string(&ty))
            {
                return [binary.lhs(), binary.rhs()].into_iter().any(|operand| {
                    operand
                        .and_then(|expr| ctx.sema.type_of_expr(ctx.file, &expr))
                        .is_none_or(|ty| {
                            !matches!(ty, Ty::Primitive(_) | Ty::Null)
                                && !is_string(&ty)
                                && ty.unboxed(ctx.db).is_none()
                        })
                });
            }
        }
        false
    })
}

/// In addition to the ordinary non-throwing primitive conditions, allow
/// comparisons of plain reference names (including null checks). A reference
/// equality does not unbox or dereference either operand.
fn conditional_condition_cannot_fail(ctx: &AssistCtx<'_>, condition: &ast::Expr) -> bool {
    if cannot_fail(ctx, condition) {
        return true;
    }
    let Some(ast::Expr::BinaryExpr(binary)) = unparenthesized(condition.clone()) else {
        return false;
    };
    let (Some(lhs), Some(rhs)) = (binary.lhs(), binary.rhs()) else {
        return false;
    };
    if matches!(
        binary.op_kind(),
        Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
    ) {
        return conditional_condition_cannot_fail(ctx, &lhs)
            && conditional_condition_cannot_fail(ctx, &rhs);
    }
    if !matches!(binary.op_kind(), Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ)) {
        return false;
    }
    [lhs, rhs].into_iter().all(|expr| {
        ctx.sema
            .type_of_expr(ctx.file, &expr)
            .is_some_and(|ty| {
                matches!(
                    ty,
                    Ty::Null | Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_)
                )
            })
            && conditional_receiver_bindings(ctx, &expr, &mut Vec::new())
                .is_some_and(|may_throw| !may_throw)
            || matches!(unparenthesized(expr), Some(ast::Expr::Literal(l)) if l.syntax().text() == "null")
    })
}

fn conditional_receiver_stable(
    ctx: &AssistCtx<'_>,
    receiver: &ast::Expr,
    bindings: &[Definition],
    may_throw: bool,
    condition: &ast::Expr,
) -> bool {
    let Some(receiver) = unparenthesized(receiver.clone()) else {
        return false;
    };
    if matches!(receiver, ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_))
        || matches!(bindings.last(), Some(Definition::Class(_)))
    {
        return true;
    }

    // Calls can change fields, but not the reference stored in a local or
    // parameter. A direct local receiver is movable even across an effectful
    // condition, provided the condition never writes that same local.
    if let (ast::Expr::NameExpr(_), [Definition::Local(local)]) = (&receiver, bindings) {
        return !condition.syntax().descendants().any(|node| {
            let Some(target) = super::refactor::write_target(&node) else {
                return false;
            };
            let Some(target) = target.and_then(unparenthesized) else {
                return true;
            };
            let ast::Expr::NameExpr(name) = target else {
                return false;
            };
            name.name_ref()
                .and_then(|name| ctx.sema.classify_name_ref(ctx.file, &name))
                .is_none_or(|def| def == Definition::Local(*local))
        });
    }

    if conditional_changes_receiver(ctx, condition) {
        return false;
    }

    // For a chain such as user.child.name, reading child may throw when
    // user is null. Do not move that dereference across another condition
    // that may throw, even when the condition has no explicit effects.
    !may_throw || conditional_condition_cannot_fail(ctx, condition)
}

/// Moving a conditional across the LHS of an assignment must not change
/// receiver/index evaluation, or when a compound assignment reads its value.
/// Return the bindings of both the receiver and target so identical branch text
/// cannot hide distinct locals (including pattern variables shadowing a field).
fn conditional_assignment_target(
    ctx: &AssistCtx<'_>,
    lhs: &ast::Expr,
    op: SyntaxKind,
    condition: &ast::Expr,
) -> Option<Vec<Definition>> {
    // A pattern introduced by the condition may shadow a simple name from the
    // old LHS in just one of the branches. It also may not be in scope at all
    // when the original branch LHS is moved before the condition.
    if condition
        .syntax()
        .descendants()
        .filter_map(ast::Name::cast)
        .any(|decl| {
            lhs.syntax()
                .descendants()
                .filter_map(ast::NameExpr::cast)
                .filter_map(|name| name.name_ref())
                .any(|name| name.text() == decl.text())
        })
    {
        return None;
    }
    match lhs {
        ast::Expr::ParenExpr(paren) => {
            conditional_assignment_target(ctx, &paren.expr()?, op, condition)
        }
        ast::Expr::NameExpr(name) => {
            let def = ctx.sema.classify_name_ref(ctx.file, &name.name_ref()?)?;
            match &def {
                Definition::Local(_) if op == SyntaxKind::EQ || cannot_fail(ctx, condition) => {
                    Some(vec![def])
                }
                Definition::Field(_) if op == SyntaxKind::EQ => Some(vec![def]),
                _ => None,
            }
        }
        ast::Expr::FieldAccess(access) if op == SyntaxKind::EQ => {
            let receiver = access.receiver()?;
            let mut bindings = Vec::new();
            let may_throw = conditional_receiver_bindings(ctx, &receiver, &mut bindings)?;
            if !conditional_receiver_stable(ctx, &receiver, &bindings, may_throw, condition) {
                return None;
            }
            let def = ctx.sema.classify_name_ref(ctx.file, &access.name_ref()?)?;
            if !matches!(def, Definition::Field(_)) {
                return None;
            }
            bindings.push(def);
            Some(bindings)
        }
        _ => None,
    }
}

/// `return c ? a : b;` / `x = c ? a : b;` / `T x = c ? a : b;` 改成 if / else。
pub(super) fn ternary_to_if(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    // 光标在 `?:` 里，或者在值是 `?:` 的 return / 赋值 / 声明语句上
    let cond = token
        .parent_ancestors()
        .find_map(ast::ConditionalExpr::cast)
        .or_else(|| {
            let stmt = token.parent_ancestors().find(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::RETURN_STMT | SyntaxKind::EXPR_STMT | SyntaxKind::LOCAL_VAR_DECL
                )
            })?;
            let value = match stmt.kind() {
                SyntaxKind::RETURN_STMT => ast::ReturnStmt::cast(stmt)?.expr()?,
                SyntaxKind::EXPR_STMT => match ast::ExprStmt::cast(stmt)?.expr()? {
                    ast::Expr::AssignExpr(a) => a.rhs()?,
                    _ => return None,
                },
                _ => {
                    let decl = ast::LocalVarDecl::cast(stmt)?;
                    let mut declarators = decl.declarators();
                    let declarator = declarators.next()?;
                    declarators.next().is_none().then_some(())?;
                    declarator.initializer()?
                }
            };
            match value {
                ast::Expr::ConditionalExpr(c) => Some(c),
                _ => None,
            }
        });
    let Some(cond) = cond else {
        return;
    };
    let (Some(c), Some(a), Some(b)) = (cond.condition(), cond.then_expr(), cond.else_expr()) else {
        return;
    };
    if !conditional_branches_safe(ctx, &a, &b) {
        return;
    }
    let parent = cond.syntax().parent();
    let Some(parent) = parent else {
        return;
    };
    let indent;
    type MakeStmt = Box<dyn Fn(&str) -> String>;
    let (stmt_range, prefix, make): (TextRange, String, MakeStmt) = match parent.kind() {
        SyntaxKind::RETURN_STMT => {
            indent = ctx.indent_at(parent.text_range().start());
            (
                parent.text_range(),
                String::new(),
                Box::new(|v: &str| format!("return {v};")),
            )
        }
        SyntaxKind::ASSIGN_EXPR => {
            let assign = ast::AssignExpr::cast(parent.clone()).unwrap();
            let Some(stmt) = parent
                .parent()
                .filter(|p| p.kind() == SyntaxKind::EXPR_STMT)
            else {
                return;
            };
            let (Some(lhs), Some(op)) = (assign.lhs(), assign.op_token()) else {
                return;
            };
            if assign.rhs().map(|r| r.syntax().clone()) != Some(cond.syntax().clone()) {
                return;
            }
            if conditional_assignment_target(ctx, &lhs, op.kind(), &c).is_none() {
                return;
            }
            indent = ctx.indent_at(stmt.text_range().start());
            let lhs = lhs.syntax().text().to_string();
            let op = op.text().to_string();
            (
                stmt.text_range(),
                String::new(),
                Box::new(move |v: &str| format!("{lhs} {op} {v};")),
            )
        }
        SyntaxKind::VARIABLE_DECLARATOR => {
            let declarator = ast::VariableDeclarator::cast(parent.clone()).unwrap();
            let Some(decl) = parent.parent().and_then(ast::LocalVarDecl::cast) else {
                return;
            };
            if decl.declarators().count() != 1
                || decl
                    .syntax()
                    .parent()
                    .is_some_and(|p| p.kind() != SyntaxKind::BLOCK)
            {
                return;
            }
            let (Some(name), Some(ty)) = (declarator.name(), decl.ty()) else {
                return;
            };
            if ty.syntax().text() == "var" {
                return;
            }
            indent = ctx.indent_at(decl.syntax().text_range().start());
            let Some(eq) = declarator
                .syntax()
                .children_with_tokens()
                .filter_map(|element| element.into_token())
                .find(|token| token.kind() == SyntaxKind::EQ)
            else {
                return;
            };
            // Retain post-name array dimensions and any annotations/comments.
            let head = ctx.text[usize::from(decl.syntax().text_range().start())
                ..usize::from(eq.text_range().start())]
                .trim_end_matches([' ', '\t'])
                .to_owned();
            let name = name.text().to_string();
            (
                decl.syntax().text_range(),
                format!("{head};\n{indent}"),
                Box::new(move |v: &str| format!("{name} = {v};")),
            )
        }
        _ => return,
    };
    let text = format!(
        "{prefix}if ({}) {{\n{indent}    {}\n{indent}}} else {{\n{indent}    {}\n{indent}}}",
        c.syntax().text(),
        make(&a.syntax().text().to_string()),
        make(&b.syntax().text().to_string()),
    );
    out.push(ctx.assist(
        "ternary_to_if",
        base_db::trs!("把 `?:` 换成 if / else", "Replace `?:` with if / else"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(stmt_range, text)],
    ));
}

/// 两个分支都是 `return x;`（或者给同一个变量赋值）的 if / else 改成 `?:`。
pub(super) fn if_to_ternary(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if token.kind() != SyntaxKind::IF_KW {
        return;
    }
    let Some(if_stmt) = token.parent().and_then(ast::IfStmt::cast) else {
        return;
    };
    let (Some(c), Some(then), Some(other)) = (
        if_stmt.condition(),
        if_stmt.then_branch().as_ref().and_then(single_statement),
        if_stmt.else_branch().as_ref().and_then(single_statement),
    ) else {
        return;
    };
    let wrap = |e: &ast::Expr| match e {
        ast::Expr::ConditionalExpr(_) | ast::Expr::AssignExpr(_) | ast::Expr::LambdaExpr(_) => {
            format!("({})", e.syntax().text())
        }
        _ => e.syntax().text().to_string(),
    };
    let cond_text = match &c {
        ast::Expr::ConditionalExpr(_) | ast::Expr::AssignExpr(_) => {
            format!("({})", c.syntax().text())
        }
        _ => c.syntax().text().to_string(),
    };
    let text = match (&then, &other) {
        (ast::Stmt::ReturnStmt(a), ast::Stmt::ReturnStmt(b)) => {
            let (Some(a), Some(b)) = (a.expr(), b.expr()) else {
                return;
            };
            if !conditional_branches_safe(ctx, &a, &b) {
                return;
            }
            format!("return {cond_text} ? {} : {};", wrap(&a), wrap(&b))
        }
        (ast::Stmt::ExprStmt(a), ast::Stmt::ExprStmt(b)) => {
            let (Some(ast::Expr::AssignExpr(a)), Some(ast::Expr::AssignExpr(b))) =
                (a.expr(), b.expr())
            else {
                return;
            };
            let (Some(la), Some(lb), Some(oa), Some(ob), Some(ra), Some(rb)) = (
                a.lhs(),
                b.lhs(),
                a.op_token(),
                b.op_token(),
                a.rhs(),
                b.rhs(),
            ) else {
                return;
            };
            if la.syntax().text() != lb.syntax().text()
                || oa.text() != ob.text()
                || !conditional_branches_safe(ctx, &ra, &rb)
            {
                return;
            }
            let Some(target) = conditional_assignment_target(ctx, &la, oa.kind(), &c) else {
                return;
            };
            if conditional_assignment_target(ctx, &lb, ob.kind(), &c) != Some(target) {
                return;
            }
            format!(
                "{} {} {cond_text} ? {} : {};",
                la.syntax().text(),
                oa.text(),
                wrap(&ra),
                wrap(&rb)
            )
        }
        _ => return,
    };
    out.push(ctx.assist(
        "if_to_ternary",
        base_db::trs!("把 if / else 换成 `?:`", "Replace if / else with `?:`"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(if_stmt.syntax().text_range(), text)],
    ));
}

fn param_names(lambda: &ast::LambdaExpr) -> Option<Vec<String>> {
    lambda
        .param_list()?
        .params()
        .map(|p| p.name().map(|n| n.text().to_string()))
        .collect()
}

fn mentions_any(node: &SyntaxNode, names: &[String]) -> bool {
    node.descendants()
        .filter_map(ast::NameRef::cast)
        .any(|n| names.iter().any(|p| p == n.text().as_str()))
}

fn args_are(args: &ast::ArgList, names: &[String]) -> bool {
    let args: Vec<ast::Expr> = args.args().collect();
    args.len() == names.len()
        && args.iter().zip(names).all(|(arg, name)| {
            matches!(arg, ast::Expr::NameExpr(n) if n.syntax().text() == name.as_str())
        })
}

/// lambda 的体是单个表达式（或只有一条 `return e;` / `e;` 的块）时取出它。
fn lambda_body_expr(lambda: &ast::LambdaExpr) -> Option<ast::Expr> {
    if let Some(e) = lambda.body_expr() {
        return Some(e);
    }
    let block = lambda.body_block()?;
    let mut stmts = block.statements();
    match (stmts.next()?, stmts.next()) {
        (ast::Stmt::ReturnStmt(r), None) => r.expr(),
        (ast::Stmt::ExprStmt(s), None) => s.expr(),
        _ => None,
    }
}

/// 方法 `name` 在 `class` 里是否同时有 `arity` 个形参的静态和实例重载（这时 `T::m` 有歧义）。
fn ambiguous_method_ref(
    db: &dyn base_db::Db,
    platform: hir::Platform,
    class: hir::ClassId,
    name: &str,
    arity: usize,
) -> bool {
    let mut statics = false;
    let mut instances = false;
    for candidate in hir::all_methods(db, platform, &hir::this_ty(db, class)) {
        let Some(data) = class_data(db, candidate.id.class) else {
            continue;
        };
        let Some(method) = data.methods.get(candidate.id.idx as usize) else {
            continue;
        };
        if method.name != name {
            continue;
        }
        // 静态方法收全部形参，实例方法的第一个形参是接收者
        if method.flags.is_static() && method.params.len() == arity {
            statics = true;
        }
        if !method.flags.is_static() && method.params.len() + 1 == arity {
            instances = true;
        }
    }
    statics && instances
}

/// 简单 lambda 换成方法引用：`x -> foo(x)` → `this::foo`，`s -> s.length()` → `String::length`，
/// `x -> new Foo(x)` → `Foo::new`。
pub(super) fn lambda_to_method_ref(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(lambda) = token.parent_ancestors().find_map(ast::LambdaExpr::cast) else {
        return;
    };
    // 只在 lambda 的形参和箭头上提供，免得嵌套的 lambda 里到处都是
    if lambda
        .arrow_token()
        .is_some_and(|arrow| ctx.range.start() > arrow.text_range().end())
    {
        return;
    }
    let Some(params) = param_names(&lambda) else {
        return;
    };
    let Some(body) = lambda_body_expr(&lambda) else {
        return;
    };
    let db = ctx.db;
    let mut edits = Vec::new();
    let replacement = match &body {
        ast::Expr::NewExpr(new) => {
            if new.body().is_some() || new.qualifier().is_some() {
                return;
            }
            let (Some(ast::Type::ClassType(ty)), Some(args)) = (new.ty(), new.arg_list()) else {
                return;
            };
            if !args_are(&args, &params) {
                return;
            }
            format!("{}::new", ty.segments().join("."))
        }
        ast::Expr::MethodCall(call) => {
            let (Some(name), Some(args)) = (call.name_ref(), call.arg_list()) else {
                return;
            };
            if call.type_arg_list().is_some() {
                return;
            }
            let Some(Definition::Method(method)) = ctx.sema.classify_name_ref(ctx.file, &name)
            else {
                return;
            };
            let Some(method_data) = class_data(db, method.class)
                .and_then(|d| d.methods.get(method.idx as usize).cloned())
            else {
                return;
            };
            match call.receiver() {
                None => {
                    if !args_are(&args, &params) {
                        return;
                    }
                    if method_data.flags.is_static() {
                        let Some(class) = class_data(db, method.class) else {
                            return;
                        };
                        format!("{}::{}", class.name, name.text())
                    } else {
                        format!("this::{}", name.text())
                    }
                }
                Some(receiver) => {
                    let first_is_receiver = matches!(&receiver,
                        ast::Expr::NameExpr(n) if params.first().is_some_and(|p| n.syntax().text() == p.as_str()));
                    if first_is_receiver {
                        // `s -> s.length()`：未绑定接收者的引用，类型取 lambda 第一个形参的类型
                        if !args_are(&args, &params[1..]) || method_data.flags.is_static() {
                            return;
                        }
                        let Some(Ty::Class(class, _)) = ctx.sema.type_of_expr(ctx.file, &receiver)
                        else {
                            return;
                        };
                        if ambiguous_method_ref(
                            db,
                            ctx.platform(),
                            class,
                            name.text().as_str(),
                            params.len(),
                        ) {
                            return;
                        }
                        let Some(data) = class_data(db, class) else {
                            return;
                        };
                        if let Some(import) = import_for(ctx, &Ty::class(class), lambda.syntax()) {
                            edits.push(import);
                        }
                        format!("{}::{}", data.name, name.text())
                    } else {
                        // 接收者在 lambda 外求值一次：只接受没有副作用的写法
                        let simple = match &receiver {
                            ast::Expr::NameExpr(_)
                            | ast::Expr::ThisExpr(_)
                            | ast::Expr::SuperExpr(_) => true,
                            ast::Expr::FieldAccess(f) => f.syntax().descendants().all(|n| {
                                matches!(
                                    n.kind(),
                                    SyntaxKind::FIELD_ACCESS
                                        | SyntaxKind::NAME_EXPR
                                        | SyntaxKind::NAME_REF
                                        | SyntaxKind::THIS_EXPR
                                )
                            }),
                            _ => false,
                        };
                        if !simple
                            || mentions_any(receiver.syntax(), &params)
                            || !args_are(&args, &params)
                        {
                            return;
                        }
                        // `Math.abs(x)` 这种静态调用：同名的实例方法会让 `Math::abs` 有歧义
                        if method_data.flags.is_static()
                            && ambiguous_method_ref(
                                db,
                                ctx.platform(),
                                method.class,
                                name.text().as_str(),
                                params.len(),
                            )
                        {
                            return;
                        }
                        format!("{}::{}", receiver.syntax().text(), name.text())
                    }
                }
            }
        }
        _ => return,
    };
    edits.push(TextEdit::replace(lambda.syntax().text_range(), replacement));
    out.push(ctx.assist(
        "lambda_to_method_ref",
        base_db::trs!(
            "把 lambda 换成方法引用",
            "Replace lambda with method reference"
        ),
        AssistKind::RefactorRewrite,
        edits,
    ));
}

/// A lambda may capture local variables only when they are final or
/// effectively final. Unlike fields, even reassignment after this reference
/// would make the resulting lambda fail to compile.
fn capturable_receiver_local(ctx: &AssistCtx<'_>, local: hir::LocalDef) -> bool {
    let infer = hir::infer(ctx.db, local.body);
    let data = infer.local(local.id);
    if data.kind == hir::LocalKind::LocalClassField {
        return true;
    }
    if data.kind == hir::LocalKind::Local {
        // An explicitly final blank local may have an initialization assignment.
        let declared_final = ctx
            .root
            .covering_element(data.decl_range)
            .ancestors()
            .find_map(ast::VariableDeclarator::cast)
            .and_then(|declarator| declarator.syntax().parent())
            .and_then(ast::LocalVarDecl::cast)
            .and_then(|decl| decl.modifier_list())
            .is_some_and(|mods| {
                mods.keywords()
                    .any(|token| token.kind() == SyntaxKind::FINAL_KW)
            });
        if declared_final {
            return true;
        }
    }
    let refs = ide_db::search::references_in_file(
        ctx.db,
        ctx.file,
        &Definition::Local(local),
        data.name.as_str(),
    );
    !refs.is_empty()
        && refs.iter().all(|reference| {
            if reference.kind.is_write() {
                return false;
            }
            // The reference search sees a parenthesized assignment target as
            // a read. Check its outer expression as well.
            let Some(mut expr) = ctx
                .root
                .covering_element(reference.range)
                .ancestors()
                .find(|node| node.kind() == SyntaxKind::NAME_EXPR)
            else {
                return true;
            };
            while let Some(parent) = expr.parent().filter(|p| p.kind() == SyntaxKind::PAREN_EXPR) {
                expr = parent;
            }
            let Some(parent) = expr.parent() else {
                return true;
            };
            if let Some(assign) = ast::AssignExpr::cast(parent.clone()) {
                return assign.lhs().is_none_or(|lhs| lhs.syntax() != &expr);
            }
            !matches!(
                parent.kind(),
                SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR
            ) || !parent
                .children_with_tokens()
                .filter_map(|it| it.into_token())
                .any(|token| {
                    matches!(
                        token.kind(),
                        SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                    )
                })
        })
}

/// Follow the usual convenience-refactoring behavior for simple reads:
/// names and field accesses remain available even though a bound reference
/// originally null-checks and snapshots its receiver at creation time.
/// Don't defer calls, construction, assignment or increment/decrement, and
/// avoid producing a lambda that captures a non-effectively-final local.
fn simple_bound_receiver(ctx: &AssistCtx<'_>, receiver: &ast::Expr) -> bool {
    let simple =
        |expr: Option<ast::Expr>| expr.is_some_and(|expr| simple_bound_receiver(ctx, &expr));
    match receiver {
        ast::Expr::ThisExpr(_)
        | ast::Expr::SuperExpr(_)
        | ast::Expr::ClassLiteral(_)
        | ast::Expr::Literal(_) => true,
        ast::Expr::NameExpr(name) => match name
            .name_ref()
            .and_then(|name| ctx.sema.classify_name_ref(ctx.file, &name))
        {
            Some(Definition::Local(local)) => capturable_receiver_local(ctx, local),
            Some(Definition::Field(_) | Definition::Class(_) | Definition::Package(_)) => true,
            _ => false,
        },
        ast::Expr::FieldAccess(field) => simple(field.receiver()),
        ast::Expr::ParenExpr(paren) => simple(paren.expr()),
        ast::Expr::ArrayAccess(array) => simple(array.array()) && simple(array.index()),
        ast::Expr::CastExpr(cast) => simple(cast.expr()),
        ast::Expr::UnaryExpr(unary) => {
            unary.op_token().is_some_and(|token| {
                !matches!(
                    token.kind(),
                    SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                )
            }) && simple(unary.operand())
        }
        ast::Expr::BinaryExpr(binary) => simple(binary.lhs()) && simple(binary.rhs()),
        ast::Expr::ConditionalExpr(conditional) => {
            simple(conditional.condition())
                && simple(conditional.then_expr())
                && simple(conditional.else_expr())
        }
        _ => false,
    }
}

fn fresh_lambda_parameter(base: &str, names: &[String], occupied: &[String]) -> String {
    let base = if crate::rename::is_valid_identifier(base) {
        base
    } else {
        "arg"
    };
    let mut name = base.to_owned();
    let mut n = 2;
    while names.contains(&name) || occupied.contains(&name) {
        name = format!("{base}{n}");
        n += 1;
    }
    name
}

/// 方法引用换成 lambda：`String::length` → `s -> s.length()`。
pub(super) fn method_ref_to_lambda(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(method_ref) = token.parent_ancestors().find_map(ast::MethodRef::cast) else {
        return;
    };
    let db = ctx.db;
    let expr = ast::Expr::MethodRef(method_ref.clone());
    let Some(target) = ctx.sema.type_of_expr(ctx.file, &expr) else {
        return;
    };
    let Some(sam) = hir::functional_method(db, ctx.platform(), &target) else {
        return;
    };
    let param_tys = sam.param_tys(db, ctx.platform());
    let arity = param_tys.len();
    // 形参名：按函数式接口方法的形参类型起名，重名时加序号
    let mut occupied = super::refactor::local_names_around(ctx, method_ref.syntax());
    if let Some(receiver) = method_ref.receiver_expr() {
        occupied.extend(
            receiver
                .syntax()
                .descendants()
                .filter_map(ast::NameRef::cast)
                .map(|name| name.text().to_string()),
        );
    }
    if let Some(receiver) = method_ref.receiver_type() {
        occupied.extend(
            receiver
                .syntax()
                .descendants()
                .filter_map(ast::NameRef::cast)
                .map(|name| name.text().to_string()),
        );
    }
    let mut names: Vec<String> = Vec::new();
    for ty in &param_tys {
        let base = super::fixes::name_for_type(&ty.display(db));
        names.push(fresh_lambda_parameter(&base, &names, &occupied));
    }
    let body = if method_ref.is_constructor() {
        let Some(ty) = method_ref.receiver_type() else {
            return;
        };
        if matches!(ty, ast::Type::ArrayType(_)) {
            // `String[][]::new` → `new String[n][]`：长度给第一维，其余的维照写在后面
            let mut element = ty.clone();
            let mut dims = 0;
            while let ast::Type::ArrayType(array) = &element {
                let Some(inner) = array.element() else {
                    return;
                };
                element = inner;
                dims += 1;
            }
            format!(
                "new {}[{}]{}",
                element.syntax().text(),
                names.join(", "),
                "[]".repeat(dims - 1)
            )
        } else {
            format!("new {}({})", ty.syntax().text(), names.join(", "))
        }
    } else {
        let Some(name) = method_ref.name_ref() else {
            return;
        };
        let Some(Definition::Method(method)) = ctx.sema.classify_name_ref(ctx.file, &name) else {
            return;
        };
        let Some(method_data) =
            class_data(db, method.class).and_then(|d| d.methods.get(method.idx as usize).cloned())
        else {
            return;
        };
        let receiver_text = method_ref
            .receiver_expr()
            .map(|e| e.syntax().text().to_string())
            .or_else(|| {
                method_ref
                    .receiver_type()
                    .map(|t| t.syntax().text().to_string())
            });
        let Some(receiver_text) = receiver_text else {
            return;
        };
        // 接收者写的是类型：静态方法照原样调用；实例方法则第一个形参是接收者
        let receiver_is_type = method_ref.receiver_type().is_some()
            || method_ref.receiver_expr().is_some_and(|e| {
                matches!(&e, ast::Expr::NameExpr(n) if n.name_ref().is_some_and(|r| {
                    matches!(ctx.sema.classify_name_ref(ctx.file, &r), Some(Definition::Class(_)))
                })) || matches!(&e, ast::Expr::FieldAccess(_))
                    && ctx.sema.type_of_expr(ctx.file, &e).is_none()
            });
        if !receiver_is_type
            && !method_ref
                .receiver_expr()
                .is_some_and(|receiver| simple_bound_receiver(ctx, &receiver))
        {
            return;
        }
        if receiver_is_type && !method_data.flags.is_static() {
            if arity == 0 {
                return;
            }
            // 接收者形参按接收者的类型起名：`String::length` → `string -> string.length()`
            let receiver_name =
                super::fixes::name_for_type(receiver_text.rsplit('.').next().unwrap_or(""));
            names[0] = fresh_lambda_parameter(&receiver_name, &names[1..], &occupied);
            format!("{}.{}({})", names[0], name.text(), names[1..].join(", "))
        } else {
            format!("{receiver_text}.{}({})", name.text(), names.join(", "))
        }
    };
    out.push(ctx.assist(
        "method_ref_to_lambda",
        base_db::trs!(
            "把方法引用换成 lambda",
            "Replace method reference with lambda"
        ),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(
            method_ref.syntax().text_range(),
            format!(
                "{} -> {body}",
                match arity {
                    1 => names[0].clone(),
                    _ => format!("({})", names.join(", ")),
                }
            ),
        )],
    ));
}

/// 由集合名起元素名：`names` → `name`，`entries` → `entry`，其它的叫 `item`。
fn element_name(collection: &str) -> String {
    let last = collection.rsplit('.').next().unwrap_or(collection);
    if let Some(stem) = last.strip_suffix("ies") {
        if !stem.is_empty() {
            return format!("{stem}y");
        }
    }
    if let Some(stem) = last.strip_suffix('s') {
        if stem.len() > 1 && !stem.ends_with('s') {
            return stem.to_owned();
        }
    }
    "item".to_owned()
}

/// 下标 for 循环改成增强 for：`for (int i = 0; i < a.length; i++)`，体里只以 `a[i]` /
/// `list.get(i)` 的形式用到 `i`。
pub(super) fn convert_to_enhanced_for(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if token.kind() != SyntaxKind::FOR_KW {
        return;
    }
    let Some(for_stmt) = token.parent().and_then(ast::ForStmt::cast) else {
        return;
    };
    let (Some(init), Some(cond), Some(update), Some(body)) = (
        for_stmt.init().and_then(|i| i.local_var_decl()),
        for_stmt.condition(),
        for_stmt.update(),
        for_stmt.body(),
    ) else {
        return;
    };
    // int i = 0
    let mut declarators = init.declarators();
    let (Some(index_decl), None) = (declarators.next(), declarators.next()) else {
        return;
    };
    let (Some(index), Some(start)) = (index_decl.name(), index_decl.initializer()) else {
        return;
    };
    if start.syntax().text() != "0" {
        return;
    }
    let index = index.text().to_string();
    // i++ / ++i / i += 1
    let mut updates = update.exprs();
    let (Some(step), None) = (updates.next(), updates.next()) else {
        return;
    };
    let step_text: String = step
        .syntax()
        .text()
        .to_string()
        .split_whitespace()
        .collect();
    if ![
        format!("{index}++"),
        format!("++{index}"),
        format!("{index}+=1"),
    ]
    .contains(&step_text)
    {
        return;
    }
    // i < a.length / i < list.size()
    let ast::Expr::BinaryExpr(cond) = cond else {
        return;
    };
    if cond.op_token().map(|t| t.text().to_owned()).as_deref() != Some("<")
        || cond.lhs().map(|l| l.syntax().text().to_string()).as_deref() != Some(index.as_str())
    {
        return;
    }
    let Some(bound) = cond.rhs() else {
        return;
    };
    let (collection, is_array) = match &bound {
        ast::Expr::FieldAccess(f) if f.name_ref().is_some_and(|n| n.text() == "length") => {
            (f.receiver(), true)
        }
        ast::Expr::MethodCall(c)
            if c.name_ref().is_some_and(|n| n.text() == "size")
                && c.arg_list().is_some_and(|a| a.args().next().is_none()) =>
        {
            (c.receiver(), false)
        }
        _ => return,
    };
    let Some(collection) = collection else {
        return;
    };
    if !matches!(
        collection,
        ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_)
    ) {
        return;
    }
    let collection_text = collection.syntax().text().to_string();
    // Matching method names is not enough: arbitrary size()/get() APIs
    // may not be iterable, or may iterate in an unrelated order.
    let list_element = if !is_array {
        let Some(ty) = ctx.sema.type_of_expr(ctx.file, &collection) else {
            return;
        };
        let Some(list) = hir::class_by_key(ctx.db, ctx.platform(), "java/util/List") else {
            return;
        };
        let Some(Ty::Class(_, args)) =
            hir::find_super_keeping_raw(ctx.db, ctx.platform(), &ty, list)
        else {
            return;
        };
        match args.as_ref() {
            [element] if !matches!(element, Ty::Wildcard(_)) => Some(element.clone()),
            [] => {
                // A raw List's iteration element and erased get() result
                // are Object, unless a covariant override proves otherwise.
                let Some(object) = hir::class_by_key(ctx.db, ctx.platform(), "java/lang/Object")
                else {
                    return;
                };
                Some(Ty::Class(object, Default::default()))
            }
            _ => return,
        }
    } else {
        None
    };
    // 体里每个 `i` 都必须是 `a[i]` / `list.get(i)` 的下标
    let mut accesses: Vec<SyntaxNode> = Vec::new();
    for name_ref in body.syntax().descendants().filter_map(ast::NameRef::cast) {
        if name_ref.text() != index.as_str() {
            continue;
        }
        let Some(name_expr) = name_ref
            .syntax()
            .parent()
            .filter(|p| p.kind() == SyntaxKind::NAME_EXPR)
        else {
            continue;
        };
        let access = if is_array {
            name_expr
                .parent()
                .and_then(ast::ArrayAccess::cast)
                .and_then(|a| {
                    let ok = a.index().is_some_and(|i| i.syntax() == &name_expr)
                        && a.array()
                            .is_some_and(|arr| arr.syntax().text() == collection_text.as_str());
                    ok.then(|| a.syntax().clone())
                })
        } else {
            name_expr
                .parent()
                .filter(|p| p.kind() == SyntaxKind::ARG_LIST)
                .and_then(|args| args.parent())
                .and_then(ast::MethodCall::cast)
                .and_then(|call| {
                    let ok = call.name_ref().is_some_and(|n| n.text() == "get")
                        && call.arg_list().is_some_and(|a| a.args().count() == 1)
                        && call
                            .receiver()
                            .is_some_and(|r| r.syntax().text() == collection_text.as_str());
                    ok.then(|| call.syntax().clone())
                })
        };
        let Some(access) = access else {
            return;
        };
        // 不能是赋值的左边：`a[i] = x`，也不能自增自减：`a[i]++`
        if access
            .parent()
            .and_then(|p| super::refactor::write_target(&p))
            .flatten()
            .is_some_and(|target| target.syntax() == &access)
        {
            return;
        }
        accesses.push(access);
    }
    // 增强 for 只在开始时取一次集合、每轮开始时取一次元素；体里改写了集合（重新赋值、
    // 改元素、增删元素）时两者看到的不一样，不提供
    let collection_defs: Vec<Definition> = collection
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .filter_map(|r| ctx.sema.classify_name_ref(ctx.file, &r))
        .filter(|d| matches!(d, Definition::Local(_) | Definition::Field(_)))
        .collect();
    let modified = body.syntax().descendants().any(|n| {
        if let Some(target) = super::refactor::write_target(&n) {
            let Some(target) = target else {
                return true;
            };
            // 写的是集合本身（或者它所在的对象）
            let name_ref = match &target {
                ast::Expr::NameExpr(name) => name.name_ref(),
                ast::Expr::FieldAccess(access) => access.name_ref(),
                _ => None,
            };
            if name_ref
                .and_then(|r| ctx.sema.classify_name_ref(ctx.file, &r))
                .is_some_and(|d| collection_defs.contains(&d))
            {
                return true;
            }
            // 写的是数组元素：`a[j] = x`
            return is_array
                && matches!(&target, ast::Expr::ArrayAccess(a)
                    if a.array().is_some_and(|arr| arr.syntax().text() == collection_text.as_str()));
        }
        // 列表上会改变内容的调用：`list.add(x)`、`list.set(j, x)`……
        !is_array
            && ast::MethodCall::cast(n).is_some_and(|call| {
                call.receiver()
                    .is_some_and(|r| r.syntax().text() == collection_text.as_str())
                    && call.name_ref().is_none_or(|name| {
                        !matches!(
                            name.text().as_str(),
                            "get"
                                | "size"
                                | "isEmpty"
                                | "contains"
                                | "containsAll"
                                | "indexOf"
                                | "lastIndexOf"
                                | "equals"
                                | "hashCode"
                                | "toString"
                                | "stream"
                        )
                    })
            })
    });
    if modified {
        return;
    }
    let Some(element_ty) = (if is_array {
        match ctx.sema.type_of_expr(ctx.file, &collection) {
            Some(Ty::Array(elem)) => Some((*elem).clone()),
            _ => None,
        }
    } else {
        accesses
            .first()
            .and_then(|a| ast::Expr::cast(a.clone()))
            .and_then(|e| ctx.sema.type_of_expr(ctx.file, &e))
    }) else {
        return;
    };
    if element_ty.contains_unknown()
        || element_ty.contains_intersection()
        || matches!(element_ty, Ty::Null | Ty::Void)
        || list_element.is_some_and(|element| element != element_ty)
    {
        return;
    }
    // 元素名不能和体里已有的名字冲突
    let mut name = element_name(&collection_text);
    let mut used: Vec<String> = body
        .syntax()
        .descendants()
        .filter_map(|n| {
            ast::Name::cast(n.clone())
                .map(|n| n.text().to_string())
                .or_else(|| ast::NameRef::cast(n).map(|n| n.text().to_string()))
        })
        .collect();
    // The generated local must not shadow an enclosing method or lambda
    // parameter/local, even if that symbol is not referenced inside the loop.
    if let Some(member) = for_stmt.syntax().ancestors().find(|node| {
        node.parent()
            .is_some_and(|parent| parent.kind() == SyntaxKind::CLASS_BODY)
    }) {
        used.extend(
            member
                .descendants()
                .filter_map(ast::Name::cast)
                .map(|name| name.text().to_string()),
        );
    }
    while used.contains(&name) || name == index {
        name.push('_');
    }
    let mut edits = Vec::new();
    if let Some(import) = import_for(ctx, &element_ty, for_stmt.syntax()) {
        edits.push(import);
    }
    let header_end = prev_significant(body.syntax()).map(|t| t.text_range().end());
    let Some(header_end) = header_end else {
        return;
    };
    let for_start = for_stmt.syntax().text_range().start();
    edits.push(TextEdit::replace(
        TextRange::new(for_start, header_end),
        format!(
            "for ({} {name} : {collection_text})",
            element_ty.display(ctx.db)
        ),
    ));
    for access in accesses {
        edits.push(TextEdit::replace(access.text_range(), name.clone()));
    }
    out.push(ctx.assist(
        "convert_to_enhanced_for",
        base_db::trs!("改成增强 for 循环", "Convert to enhanced for loop"),
        AssistKind::RefactorRewrite,
        edits,
    ));
}

/// 体里有没有跳出这个 switch 的 `break`（不在内层的循环 / switch 里、不带标签的）。
fn breaks_out(stmt: &SyntaxNode) -> bool {
    fn walk(node: &SyntaxNode) -> bool {
        for child in node.children() {
            match child.kind() {
                SyntaxKind::BREAK_STMT => {
                    if ast::BreakStmt::cast(child.clone()).is_some_and(|b| b.label().is_none()) {
                        return true;
                    }
                }
                SyntaxKind::FOR_STMT
                | SyntaxKind::FOREACH_STMT
                | SyntaxKind::WHILE_STMT
                | SyntaxKind::DO_WHILE_STMT
                | SyntaxKind::SWITCH_STMT
                | SyntaxKind::SWITCH_EXPR
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::CLASS_BODY => {}
                _ => {
                    if walk(&child) {
                        return true;
                    }
                }
            }
        }
        false
    }
    if stmt.kind() == SyntaxKind::BREAK_STMT {
        return ast::BreakStmt::cast(stmt.clone()).is_some_and(|b| b.label().is_none());
    }
    walk(stmt)
}

fn completes_abruptly(stmt: &ast::Stmt) -> bool {
    matches!(
        stmt,
        ast::Stmt::ReturnStmt(_) | ast::Stmt::ThrowStmt(_) | ast::Stmt::ContinueStmt(_)
    ) || matches!(stmt, ast::Stmt::BreakStmt(b) if b.label().is_some())
}

/// 老式的 `case X:` switch 语句（每组都以 `break` / `return` / `throw` 结束，没有贯穿）改成
/// `case X ->` 形式。
pub(super) fn switch_to_arrow(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if token.kind() != SyntaxKind::SWITCH_KW {
        return;
    }
    let Some(switch) = token.parent().and_then(ast::SwitchStmt::cast) else {
        return;
    };
    // `case X ->` 要 Java 14
    if ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 14) {
        return;
    }
    let Some(block) = switch.block() else {
        return;
    };
    let cases: Vec<ast::SwitchCase> = block.cases().collect();
    if cases.is_empty() || cases.iter().any(|c| c.is_arrow()) {
        return;
    }
    // 按组归并：没有语句的 case 和下一个 case 合在一起
    struct Group {
        labels: Vec<ast::SwitchLabel>,
        stmts: Vec<ast::Stmt>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut pending: Vec<ast::SwitchLabel> = Vec::new();
    for (idx, case) in cases.iter().enumerate() {
        let Some(label) = case.label() else {
            return;
        };
        pending.push(label);
        let stmts: Vec<ast::Stmt> = case.statements().collect();
        if stmts.is_empty() {
            if idx + 1 == cases.len() {
                groups.push(Group {
                    labels: std::mem::take(&mut pending),
                    stmts,
                });
            }
            continue;
        }
        let last = stmts.last().unwrap();
        let is_last_group = idx + 1 == cases.len();
        let mut body = stmts.clone();
        if matches!(last, ast::Stmt::BreakStmt(b) if b.label().is_none()) {
            body.pop();
        } else if !completes_abruptly(last) && !is_last_group {
            // 会贯穿到下一组
            return;
        }
        if body.iter().any(|s| breaks_out(s.syntax())) {
            return;
        }
        groups.push(Group {
            labels: std::mem::take(&mut pending),
            stmts: body,
        });
    }
    // 组里声明的局部变量在原来的写法里对后面的组可见，改写后就不可见了
    for (idx, group) in groups.iter().enumerate() {
        let declared: Vec<String> = group
            .stmts
            .iter()
            .filter_map(|s| match s {
                ast::Stmt::LocalVarDecl(d) => Some(d.declarators()),
                _ => None,
            })
            .flatten()
            .filter_map(|d| d.name().map(|n| n.text().to_string()))
            .collect();
        if !declared.is_empty()
            && groups[idx + 1..]
                .iter()
                .any(|g| g.stmts.iter().any(|s| mentions_any(s.syntax(), &declared)))
        {
            return;
        }
    }
    // `default` 和别的标签合在一起的写法改写后不合法（`case null, default` 除外）
    for group in &groups {
        if group.labels.len() > 1 && group.labels.iter().any(|l| l.is_default()) {
            return;
        }
    }
    let case_indent = ctx.indent_at(cases[0].syntax().text_range().start());
    let inner = format!("{case_indent}    ");
    let mut text = String::from("{\n");
    for group in &groups {
        text.push_str(&case_indent);
        if let [label] = group.labels.as_slice() {
            // A single label may contain both null and default. Its complete
            // AST text also retains comments and guards without reconstruction.
            text.push_str(label.syntax().text().to_string().trim());
        } else {
            let mut items: Vec<String> = Vec::new();
            for label in &group.labels {
                for e in label.exprs() {
                    items.push(e.syntax().text().to_string());
                }
                for p in label.patterns() {
                    items.push(p.syntax().text().to_string());
                }
            }
            text.push_str("case ");
            text.push_str(&items.join(", "));
            if let Some(guard) = group.labels.last().and_then(|l| l.guard()) {
                text.push(' ');
                text.push_str(&guard.syntax().text().to_string());
            }
        }
        text.push_str(" -> ");
        match group.stmts.as_slice() {
            [] => text.push_str("{}\n"),
            [only @ (ast::Stmt::ExprStmt(_) | ast::Stmt::ThrowStmt(_))] => {
                text.push_str(&only.syntax().text().to_string());
                text.push('\n');
            }
            [only @ ast::Stmt::Block(_)] => {
                text.push_str(&only.syntax().text().to_string());
                text.push('\n');
            }
            stmts => {
                text.push_str("{\n");
                let start = stmts[0].syntax().text_range().start();
                let end = stmts.last().unwrap().syntax().text_range().end();
                let line_start = ctx.text[..usize::from(start)]
                    .rfind('\n')
                    .map_or(0, |i| i + 1);
                // If the case label and first statement share a line, the
                // whole line prefix is not part of the statement span.
                let prefix = &ctx.text[line_start..usize::from(start)];
                let body_start = if prefix.trim().is_empty() {
                    line_start
                } else {
                    usize::from(start)
                };
                let original = &ctx.text[body_start..usize::from(end)];
                let old_indent: String = prefix
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                for line in original.lines() {
                    if line.trim().is_empty() {
                        text.push('\n');
                        continue;
                    }
                    let stripped = line
                        .strip_prefix(old_indent.as_str())
                        .unwrap_or(line.trim_start());
                    text.push_str(&inner);
                    text.push_str(stripped);
                    text.push('\n');
                }
                text.push_str(&case_indent);
                text.push_str("}\n");
            }
        }
    }
    let close_indent = ctx.indent_at(switch.syntax().text_range().start());
    text.push_str(&close_indent);
    text.push('}');
    out.push(ctx.assist(
        "switch_to_arrow",
        base_db::trs!("改成 `->` 形式的 switch", "Convert to `->` switch"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(block.syntax().text_range(), text)],
    ));
}

/// 构造器形参还没有对应的字段：创建字段并在构造器里赋值。
pub(super) fn field_from_parameter(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(param) = token.parent_ancestors().find_map(ast::Param::cast) else {
        return;
    };
    let Some(ctor) = param
        .syntax()
        .parent()
        .and_then(|list| list.parent())
        .and_then(ast::ConstructorDecl::cast)
    else {
        return;
    };
    let (Some(name), Some(ty), Some(body)) = (param.name(), param.ty(), ctor.body()) else {
        return;
    };
    let Some(class_decl) = ctor.syntax().ancestors().find_map(ast::TypeDecl::cast) else {
        return;
    };
    if class_decl.syntax().kind() == SyntaxKind::RECORD_DECL {
        return;
    }
    let name = name.text().to_string();
    // 已经有同名字段，或者构造器里已经赋给了某个字段
    let fields = super::fields_of(&class_decl);
    if fields.iter().any(|f| f.name == name) {
        return;
    }
    if body
        .syntax()
        .descendants()
        .filter_map(ast::AssignExpr::cast)
        .any(|a| a.rhs().is_some_and(|r| r.syntax().text() == name.as_str()))
    {
        return;
    }
    let mut ty_text = ty.syntax().text().to_string();
    if param.is_varargs() {
        ty_text = format!("{}[]", ty_text.trim_end_matches("..."));
    }
    let Some(class_body) = class_decl.body() else {
        return;
    };
    // A final field must be initialized on every normal constructor exit.
    // Multiple constructors and early returns still allow a mutable field.
    let has_early_return = body
        .syntax()
        .descendants()
        .filter_map(ast::ReturnStmt::cast)
        .any(|ret| {
            !ret.syntax()
                .ancestors()
                .skip(1)
                .take_while(|node| node != body.syntax())
                .any(|node| {
                    matches!(
                        node.kind(),
                        SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                    )
                })
        });
    let completion = hir::can_complete_normally(&ast::Stmt::Block(body.clone()));
    if completion == Some(false) && !has_early_return {
        return;
    }
    let is_final = !has_early_return
        && class_body
            .members()
            .filter(|member| matches!(member, ast::Member::ConstructorDecl(_)))
            .count()
            == 1;
    // A constructor's own type parameters are not in scope on a field.
    if let Some(params) = ctor.type_param_list() {
        for type_param in params.type_params() {
            let Some(param_name) = type_param.name() else {
                return;
            };
            let def = ctx.sema.classify_name(ctx.file, &param_name);
            if ty
                .syntax()
                .descendants()
                .filter_map(ast::NameRef::cast)
                .any(|reference| {
                    reference.text() == param_name.text()
                        && (ctx.sema.classify_name_ref(ctx.file, &reference).is_none()
                            || ctx.sema.classify_name_ref(ctx.file, &reference) == def)
                })
            {
                return;
            }
        }
    }
    // Adding a field must not hide a field visible through the existing
    // hierarchy, or redirect a known unqualified field reference.
    let Some(class) = ctx.sema.enclosing_class(ctx.file, ctor.syntax()) else {
        return;
    };
    if !hir::all_fields_matching(
        ctx.db,
        ctx.platform(),
        &hir::this_ty(ctx.db, class),
        |field| field == name,
    )
    .is_empty()
        || class_body
            .syntax()
            .descendants()
            .filter_map(ast::NameExpr::cast)
            .any(|expr| {
                expr.name_ref().is_some_and(|reference| {
                    reference.text() == name.as_str()
                        && matches!(
                            ctx.sema.classify_name_ref(ctx.file, &reference),
                            Some(Definition::Field(_))
                        )
                })
            })
    {
        return;
    }
    let class_indent = ctx.indent_at(class_decl.syntax().text_range().start());
    let member_indent = format!("{class_indent}    ");
    // 字段放在已有字段的后面；没有字段时放在类体开头
    let last_field = class_body
        .members()
        .filter(|m| matches!(m, ast::Member::FieldDecl(_)))
        .last();
    // Post-name array dimensions belong to the parameter's declared type.
    let dims = if param.extra_dims() > 0 {
        let Some(param_name) = param.name() else {
            return;
        };
        &ctx.text[usize::from(param_name.syntax().text_range().end())
            ..usize::from(param.syntax().text_range().end())]
    } else {
        ""
    };
    let final_modifier = if is_final { "final " } else { "" };
    let field_line = format!("private {final_modifier}{ty_text} {name}{dims};");
    let field_edit = match last_field {
        Some(field) => TextEdit::insert(
            field.syntax().text_range().end(),
            format!("\n{member_indent}{field_line}"),
        ),
        None => {
            let Some(open) = class_body
                .syntax()
                .first_token()
                .filter(|t| t.kind() == SyntaxKind::L_CURLY)
            else {
                return;
            };
            TextEdit::insert(
                open.text_range().end(),
                format!("\n{member_indent}{field_line}\n"),
            )
        }
    };
    // 赋值放在构造器体的最后
    let Some(close) = body.r_curly_token() else {
        return;
    };
    let ctor_indent = ctx.indent_at(ctor.syntax().text_range().start());
    let stmt_indent = format!("{ctor_indent}    ");
    let close_start = usize::from(close.text_range().start());
    let line_start = ctx.text[..close_start].rfind('\n').map_or(0, |i| i + 1);
    let assign = format!("this.{name} = {name};");
    let assign_edit = if has_early_return || completion.is_none() {
        // Any constructor return may bypass an appended assignment, and
        // completion analysis is intentionally conservative for complex bodies.
        // Initialize before the body, but after any explicit this()/super().
        let statements: Vec<_> = body.statements().collect();
        let after_invocation = statements
            .iter()
            .position(|stmt| {
                matches!(stmt, ast::Stmt::ExprStmt(expr)
                    if matches!(expr.expr(), Some(ast::Expr::ExplicitConstructorCall(_))))
            })
            .map_or(0, |idx| idx + 1);
        let Some(first) = statements.get(after_invocation) else {
            return;
        };
        let start = usize::from(first.syntax().text_range().start());
        let line = ctx.text[..start].rfind('\n').map_or(0, |i| i + 1);
        if line > 0 && ctx.text[line..start].trim().is_empty() {
            TextEdit::insert(
                TextSize::from(line as u32),
                format!("{stmt_indent}{assign}\n"),
            )
        } else {
            TextEdit::insert(first.syntax().text_range().start(), format!("{assign} "))
        }
    } else if ctx.text[line_start..close_start].trim().is_empty() && line_start > 0 {
        TextEdit::insert(
            TextSize::from(line_start as u32),
            format!("{stmt_indent}{assign}\n"),
        )
    } else {
        TextEdit::insert(
            close.text_range().start(),
            format!("\n{stmt_indent}{assign}\n{ctor_indent}"),
        )
    };
    out.push(ctx.assist(
        "field_from_parameter",
        base_db::tr!(
            "为形参 `{name}` 创建字段",
            "Create field for parameter `{name}`"
        ),
        AssistKind::QuickFix,
        vec![field_edit, assign_edit],
    ));
}

// ---------------------------------------------------------------------------
// De Morgan
// ---------------------------------------------------------------------------

/// 把同一个运算符连起来的操作数摊平：`a && b && c` → `[a, b, c]`。
fn flatten_chain(expr: &ast::Expr, op: SyntaxKind, out: &mut Vec<ast::Expr>) {
    match expr {
        ast::Expr::BinaryExpr(binary) if binary.op_kind() == Some(op) => {
            if let (Some(lhs), Some(rhs)) = (binary.lhs(), binary.rhs()) {
                flatten_chain(&lhs, op, out);
                flatten_chain(&rhs, op, out);
            } else {
                out.push(expr.clone());
            }
        }
        _ => out.push(expr.clone()),
    }
}

/// 取反一个操作数，结果要接到 `joiner` 连起来的表达式里。
fn negate_operand(ctx: &AssistCtx<'_>, expr: &ast::Expr, joiner: SyntaxKind) -> String {
    let text = super::refactor::negate(&ctx.sema, ctx.file, expr);
    // `!(a || b)` 取反得到 `a || b`，接到 `&&` 里要保留括号
    if let ast::Expr::UnaryExpr(unary) = expr {
        if let Some(ast::Expr::ParenExpr(paren)) = unary.operand() {
            let loose = paren
                .expr()
                .is_some_and(|inner| match inner.syntax().kind() {
                    SyntaxKind::BINARY_EXPR => {
                        let op =
                            ast::BinaryExpr::cast(inner.syntax().clone()).and_then(|b| b.op_kind());
                        op == Some(SyntaxKind::PIPE_PIPE) && joiner == SyntaxKind::AMP_AMP
                    }
                    SyntaxKind::CONDITIONAL_EXPR
                    | SyntaxKind::ASSIGN_EXPR
                    | SyntaxKind::LAMBDA_EXPR => true,
                    _ => false,
                });
            if loose {
                return format!("({text})");
            }
        }
    }
    text
}

/// `a && b` → `!(!a || !b)`，`!(a && b)` → `!a || !b`（`||` 同理）。光标在运算符上。
pub(super) fn demorgan(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let (op, other, other_text) = match token.kind() {
        SyntaxKind::AMP_AMP => (SyntaxKind::AMP_AMP, SyntaxKind::PIPE_PIPE, "||"),
        SyntaxKind::PIPE_PIPE => (SyntaxKind::PIPE_PIPE, SyntaxKind::AMP_AMP, "&&"),
        _ => return,
    };
    let Some(mut top) = token.parent().and_then(ast::BinaryExpr::cast) else {
        return;
    };
    // 整条 `a && b && c`
    while let Some(parent) = top
        .syntax()
        .parent()
        .and_then(ast::BinaryExpr::cast)
        .filter(|p| p.op_kind() == Some(op))
    {
        top = parent;
    }
    let mut operands = Vec::new();
    flatten_chain(&ast::Expr::BinaryExpr(top.clone()), op, &mut operands);
    if operands.len() < 2 {
        return;
    }
    let joined = operands
        .iter()
        .map(|e| negate_operand(ctx, e, other))
        .collect::<Vec<_>>()
        .join(&format!(" {other_text} "));
    // 外面是 `!(…)`：去掉这层取反
    let negation = top
        .syntax()
        .parent()
        .filter(|p| p.kind() == SyntaxKind::PAREN_EXPR)
        .and_then(|p| p.parent())
        .and_then(ast::UnaryExpr::cast)
        .filter(|u| u.op_token().is_some_and(|t| t.kind() == SyntaxKind::BANG));
    let edit = match negation {
        Some(unary) => {
            let needs_parens = unary.syntax().parent().is_some_and(|p| match p.kind() {
                SyntaxKind::BINARY_EXPR => {
                    ast::BinaryExpr::cast(p).and_then(|b| b.op_kind()) != Some(other)
                }
                SyntaxKind::UNARY_EXPR
                | SyntaxKind::CAST_EXPR
                | SyntaxKind::INSTANCEOF_EXPR
                | SyntaxKind::FIELD_ACCESS
                | SyntaxKind::METHOD_CALL
                | SyntaxKind::ARRAY_ACCESS => true,
                _ => false,
            });
            let text = if needs_parens {
                format!("({joined})")
            } else {
                joined
            };
            TextEdit::replace(unary.syntax().text_range(), text)
        }
        None => TextEdit::replace(top.syntax().text_range(), format!("!({joined})")),
    };
    out.push(ctx.assist(
        "demorgan",
        base_db::tr!(
            "把 `{}` 换成 `{other_text}`",
            "Replace `{}` with `{other_text}`",
            token.text()
        ),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}

// ---------------------------------------------------------------------------
// 删除多余的 else
// ---------------------------------------------------------------------------

/// 语句（或块的最后一条语句）是 `return` / `throw` / `break` / `continue`。
fn ends_abruptly(stmt: &ast::Stmt) -> bool {
    match stmt {
        ast::Stmt::Block(block) => block.statements().last().is_some_and(|s| ends_abruptly(&s)),
        ast::Stmt::ReturnStmt(_)
        | ast::Stmt::ThrowStmt(_)
        | ast::Stmt::BreakStmt(_)
        | ast::Stmt::ContinueStmt(_) => true,
        _ => false,
    }
}

/// 去掉每行开头的一级缩进（四个空格或一个制表符）。
fn dedent_line(line: &str) -> &str {
    line.strip_prefix("    ")
        .or_else(|| line.strip_prefix('\t'))
        .unwrap_or(line)
}

/// `if (c) { …; return; } else { B }` → `if (c) { …; return; } B`。光标在 `else` 上。
pub(super) fn remove_redundant_else(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if token.kind() != SyntaxKind::ELSE_KW {
        return;
    }
    let Some(if_stmt) = token.parent().and_then(ast::IfStmt::cast) else {
        return;
    };
    let Some(block) = if_stmt
        .syntax()
        .parent()
        .filter(|p| p.kind() == SyntaxKind::BLOCK)
    else {
        return;
    };
    let (Some(then_branch), Some(else_branch)) = (if_stmt.then_branch(), if_stmt.else_branch())
    else {
        return;
    };
    if !ends_abruptly(&then_branch) {
        return;
    }
    // then 和 else 之间的注释会丢，不提供
    let between = TextRange::new(
        then_branch.syntax().text_range().end(),
        else_branch.syntax().text_range().start(),
    );
    let has_comment = if_stmt
        .syntax()
        .descendants_with_tokens()
        .filter_map(|e| e.into_token())
        .any(|t| {
            t.kind().is_trivia()
                && t.kind() != SyntaxKind::WHITESPACE
                && between.contains_range(t.text_range())
        });
    if has_comment {
        return;
    }
    // else 块里声明的名字移到外层后不能和后面的声明冲突
    if let ast::Stmt::Block(else_block) = &else_branch {
        let declared: Vec<String> = else_block
            .statements()
            .filter_map(|s| ast::LocalVarDecl::cast(s.syntax().clone()))
            .flat_map(|d| {
                d.declarators()
                    .filter_map(|v| v.name())
                    .map(|n| n.text().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        if !declared.is_empty() {
            // 后面的声明会重复，后面对同名字段的引用会改指向这个局部变量
            let later = block
                .children()
                .filter(|c| c.text_range().start() >= if_stmt.syntax().text_range().end())
                .flat_map(|c| c.descendants().collect::<Vec<_>>())
                .any(|n| {
                    let text = ast::Name::cast(n.clone())
                        .map(|n| n.text().to_string())
                        .or_else(|| ast::NameRef::cast(n).map(|r| r.text().to_string()));
                    text.is_some_and(|t| declared.contains(&t))
                });
            if later {
                return;
            }
            // 移到外层后作用域变大，可能和外层已有的同名局部变量、形参重复：不细分作用域，
            // 所在方法里 else 块之外有同名的局部变量就不提供
            let else_range = else_block.syntax().text_range();
            let member = if_stmt.syntax().ancestors().find(|n| {
                n.parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::CLASS_BODY)
            });
            let earlier = member.is_none_or(|member| {
                member
                    .descendants()
                    .filter_map(ast::Name::cast)
                    .filter(|n| !else_range.contains_range(n.syntax().text_range()))
                    .filter(|n| declared.iter().any(|d| n.text() == d.as_str()))
                    .any(|n| {
                        matches!(
                            ctx.sema.classify_name(ctx.file, &n),
                            Some(Definition::Local(_))
                        )
                    })
            });
            if earlier {
                return;
            }
        }
    }
    let indent = ctx.indent_at(if_stmt.syntax().text_range().start());
    let replacement = match &else_branch {
        ast::Stmt::Block(else_block) => {
            let text = else_block.syntax().text().to_string();
            let inner = text
                .strip_prefix('{')
                .and_then(|t| t.strip_suffix('}'))
                .unwrap_or("");
            let lines: Vec<&str> = inner.lines().collect();
            let first = lines.iter().position(|l| !l.trim().is_empty());
            let last = lines.iter().rposition(|l| !l.trim().is_empty());
            // Retain a standalone block when flattening would extend a local
            // type's scope, or when statements start on the opening-brace
            // line and continue below it. Removing just else preserves every
            // statement and the original lexical scope and indentation.
            let keep_block = else_block
                .syntax()
                .children()
                .any(|node| ast::TypeDecl::cast(node).is_some())
                || matches!((first, last), (Some(0), Some(last)) if last > 0);
            match (first, last) {
                _ if keep_block => format!("\n{indent}{text}"),
                (Some(first), Some(last)) if lines.len() > 1 && first > 0 => lines[first..=last]
                    .iter()
                    .map(|l| format!("\n{}", dedent_line(l.trim_end())))
                    .collect::<String>(),
                // `else { foo(); }` 写在一行里
                (Some(first), Some(_)) => format!("\n{indent}{}", lines[first].trim()),
                _ => String::new(),
            }
        }
        other => format!("\n{indent}{}", other.syntax().text()),
    };
    let edit = TextEdit::replace(
        TextRange::new(
            then_branch.syntax().text_range().end(),
            else_branch.syntax().text_range().end(),
        ),
        replacement,
    );
    out.push(ctx.assist(
        "remove_redundant_else",
        base_db::trs!("删除多余的 else", "Remove redundant else"),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}

// ---------------------------------------------------------------------------
// 显式类型 → var
// ---------------------------------------------------------------------------

/// 初值的类型要靠目标类型推断（菱形、泛型方法、条件表达式、lambda 等）时换成 `var` 会改变类型。
pub(super) fn initializer_is_standalone(ctx: &AssistCtx<'_>, init: &ast::Expr) -> bool {
    match init.syntax().kind() {
        SyntaxKind::LAMBDA_EXPR
        | SyntaxKind::METHOD_REF
        | SyntaxKind::ARRAY_INITIALIZER
        | SyntaxKind::CONDITIONAL_EXPR
        | SyntaxKind::SWITCH_EXPR => false,
        SyntaxKind::LITERAL => init.syntax().text() != "null",
        SyntaxKind::NEW_EXPR => {
            let Some(new) = ast::NewExpr::cast(init.syntax().clone()) else {
                return false;
            };
            new.body().is_none()
                && new.ty().is_some_and(|t| {
                    // The diamond is an empty type argument list, even
                    // when its delimiters contain whitespace or comments.
                    !t.syntax()
                        .descendants()
                        .filter_map(ast::TypeArgList::cast)
                        .any(|args| args.args().next().is_none())
                })
        }
        SyntaxKind::METHOD_CALL => {
            let Some(call) = ast::MethodCall::cast(init.syntax().clone()) else {
                return false;
            };
            if call.type_arg_list().is_some() {
                return true;
            }
            let Some(name) = call.name_ref() else {
                return false;
            };
            match ctx.sema.classify_name_ref(ctx.file, &name) {
                Some(Definition::Method(method)) => class_data(ctx.db, method.class)
                    .and_then(|d| {
                        d.methods
                            .get(method.idx as usize)
                            .map(|m| m.type_params.is_empty())
                    })
                    .unwrap_or(false),
                _ => false,
            }
        }
        SyntaxKind::PAREN_EXPR => ast::ParenExpr::cast(init.syntax().clone())
            .and_then(|p| p.expr())
            .is_some_and(|e| initializer_is_standalone(ctx, &e)),
        _ => true,
    }
}

/// `ArrayList<String> list = new ArrayList<String>();` → `var list = …`。只在初值的类型和声明的
/// 类型完全一样时提供。
pub(super) fn replace_type_with_var(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    if ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 10) {
        return;
    }
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    let Some(decl) = token.parent_ancestors().find_map(ast::LocalVarDecl::cast) else {
        return;
    };
    if !decl
        .syntax()
        .parent()
        .is_some_and(|p| matches!(p.kind(), SyntaxKind::BLOCK | SyntaxKind::FOR_STMT))
    {
        return;
    }
    let mut declarators = decl.declarators();
    let (Some(declarator), None) = (declarators.next(), declarators.next()) else {
        return;
    };
    let (Some(ty), Some(init)) = (decl.ty(), declarator.initializer()) else {
        return;
    };
    if ctx.range.start() > init.syntax().text_range().start()
        || declarator.extra_dims() > 0
        || ty.syntax().text() == "var"
    {
        return;
    }
    if !initializer_is_standalone(ctx, &init) {
        return;
    }
    // Replacing the explicit type would delete nested type annotations.
    // A leading type-use annotation is also not necessarily a legal
    // declaration annotation on var. Preserve known local-only annotations.
    if ty
        .syntax()
        .descendants()
        .any(|node| ast::Annotation::cast(node).is_some())
        || decl.modifier_list().is_some_and(|mods| {
            mods.annotations().any(|annotation| {
                let Some(name) = annotation.name().and_then(|name| name.name_ref()) else {
                    return true;
                };
                let Some(Definition::Class(class)) = ctx.sema.classify_name_ref(ctx.file, &name)
                else {
                    return true;
                };
                class_data(ctx.db, class).is_none_or(|data| {
                    let targets = data.annotation_targets();
                    targets.intersects(hir::AnnotationTargets::TYPE_USE)
                        || !targets.intersects(hir::AnnotationTargets::LOCAL_VARIABLE)
                })
            })
        })
    {
        return;
    }
    let declared = ctx.sema.resolve_type(ctx.file, &ty);
    let Some(actual) = ctx.sema.type_of_expr(ctx.file, &init) else {
        return;
    };
    if declared.contains_unknown()
        || actual != declared
        || matches!(actual, Ty::Null | Ty::Void | Ty::Intersection(_))
    {
        return;
    }
    out.push(ctx.assist(
        "replace_type_with_var",
        base_db::trs!("把显式类型替换为 var", "Replace explicit type with var"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(ty.syntax().text_range(), "var")],
    ));
}

// ---------------------------------------------------------------------------
// switch 语句 → switch 表达式
// ---------------------------------------------------------------------------

/// `case` 后面的标签文本（`case A, B` / `default`，带上 guard）。
fn case_head(labels: &[ast::SwitchLabel]) -> String {
    if labels.iter().any(|l| l.is_default()) {
        return "default".to_owned();
    }
    let mut items: Vec<String> = Vec::new();
    for label in labels {
        for e in label.exprs() {
            items.push(e.syntax().text().to_string());
        }
        for p in label.patterns() {
            items.push(p.syntax().text().to_string());
        }
    }
    let mut text = format!("case {}", items.join(", "));
    if let Some(guard) = labels.last().and_then(|l| l.guard()) {
        text.push(' ');
        text.push_str(&guard.syntax().text().to_string());
    }
    text
}

/// 每个分支的结果：给同一个变量赋值、返回，或者抛异常。
enum Arm {
    Assign { target: ast::Expr, value: ast::Expr },
    Return(ast::Expr),
    Throw(ast::Stmt),
}

fn classify_arm(stmts: &[ast::Stmt]) -> Option<Arm> {
    let stmt = match stmts {
        [ast::Stmt::Block(block)] => {
            let inner: Vec<ast::Stmt> = block.statements().collect();
            return classify_arm(&inner);
        }
        [only] => only,
        _ => return None,
    };
    match stmt {
        ast::Stmt::ExprStmt(expr_stmt) => {
            let ast::Expr::AssignExpr(assign) = expr_stmt.expr()? else {
                return None;
            };
            if assign.op_token()?.kind() != SyntaxKind::EQ {
                return None;
            }
            let target = assign.lhs()?;
            if !matches!(target, ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_)) {
                return None;
            }
            Some(Arm::Assign {
                target,
                value: assign.rhs()?,
            })
        }
        ast::Stmt::ReturnStmt(ret) => Some(Arm::Return(ret.expr()?)),
        ast::Stmt::ThrowStmt(_) => Some(Arm::Throw(stmt.clone())),
        _ => None,
    }
}

/// The assignment target is moved before evaluation of the switch selector.
fn switch_assignment_binding(
    ctx: &AssistCtx<'_>,
    switch: &ast::SwitchStmt,
    target: &ast::Expr,
) -> Option<Definition> {
    let def = match target {
        ast::Expr::NameExpr(name) => ctx.sema.classify_name_ref(ctx.file, &name.name_ref()?)?,
        ast::Expr::FieldAccess(access) => {
            let receiver = access.receiver()?;
            let stable = matches!(receiver, ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_))
                || match &receiver {
                    ast::Expr::NameExpr(name) => name.name_ref(),
                    ast::Expr::FieldAccess(access) => access.name_ref(),
                    _ => None,
                }
                .is_some_and(|name| {
                    matches!(
                        ctx.sema.classify_name_ref(ctx.file, &name),
                        Some(Definition::Class(_))
                    )
                });
            if !stable {
                return None;
            }
            ctx.sema.classify_name_ref(ctx.file, &access.name_ref()?)?
        }
        _ => return None,
    };
    match &def {
        Definition::Field(_) => Some(def),
        Definition::Local(_) => {
            // A pattern variable declared by a case is not in scope at the
            // rewritten assignment outside the switch.
            let source = def.source(ctx.db)?;
            (!switch
                .syntax()
                .text_range()
                .contains_range(source.full_range))
            .then_some(def)
        }
        _ => None,
    }
}

/// 每个分支都给同一个变量赋值（或者都 `return` 一个值）、带 `default` 的 switch 语句改成
/// `x = switch (…) { case A -> 1; … };` / `return switch (…) { … };`。前面紧挨着没有初值的
/// `T x;` 时合并成 `T x = switch …`。
pub(super) fn switch_to_expression(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    if ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 14) {
        return;
    }
    let Some(token) = cursor_token(ctx) else {
        return;
    };
    if token.kind() != SyntaxKind::SWITCH_KW {
        return;
    }
    let Some(switch) = token.parent().and_then(ast::SwitchStmt::cast) else {
        return;
    };
    let Some(block) = switch.block() else {
        return;
    };
    let cases: Vec<ast::SwitchCase> = block.cases().collect();
    if cases.is_empty() {
        return;
    }
    let arrow = cases[0].is_arrow();
    if cases.iter().any(|c| c.is_arrow() != arrow) {
        return;
    }
    // 按组归并，去掉结尾的 break
    let mut groups: Vec<(Vec<ast::SwitchLabel>, Arm)> = Vec::new();
    let mut pending: Vec<ast::SwitchLabel> = Vec::new();
    for (idx, case) in cases.iter().enumerate() {
        let Some(label) = case.label() else {
            return;
        };
        pending.push(label);
        let mut stmts: Vec<ast::Stmt> = case.statements().collect();
        if stmts.is_empty() {
            if arrow || idx + 1 == cases.len() {
                return;
            }
            continue;
        }
        if !arrow {
            let last = stmts.last().unwrap();
            if matches!(last, ast::Stmt::BreakStmt(b) if b.label().is_none()) {
                stmts.pop();
            } else if !matches!(last, ast::Stmt::ReturnStmt(_) | ast::Stmt::ThrowStmt(_))
                && idx + 1 != cases.len()
            {
                return;
            }
        }
        let Some(arm) = classify_arm(&stmts) else {
            return;
        };
        groups.push((std::mem::take(&mut pending), arm));
    }
    if !groups
        .iter()
        .any(|(labels, _)| labels.iter().any(|l| l.is_default()))
    {
        return;
    }
    if groups
        .iter()
        .any(|(labels, _)| labels.len() > 1 && labels.iter().any(|l| l.is_default()))
    {
        return;
    }
    // 所有分支的形式一致
    let mut target: Option<(String, Definition)> = None;
    let mut returns = false;
    let mut assigns = false;
    for (_, arm) in &groups {
        match arm {
            Arm::Assign { target: t, .. } => {
                assigns = true;
                let Some(binding) = switch_assignment_binding(ctx, &switch, t) else {
                    return;
                };
                let candidate = (t.syntax().text().to_string(), binding);
                if target.get_or_insert_with(|| candidate.clone()) != &candidate {
                    return;
                }
            }
            Arm::Return(_) => returns = true,
            Arm::Throw(_) => {}
        }
    }
    if returns == assigns {
        return;
    }
    // 老式写法里的 `return` 在 switch 外面的方法里；改成表达式后语义一样
    let Some(switch_kw_end) = switch
        .syntax()
        .children_with_tokens()
        .find(|e| e.kind() == SyntaxKind::SWITCH_KW)
        .map(|e| e.text_range().end())
    else {
        return;
    };
    let selector = ctx.text
        [usize::from(switch_kw_end)..usize::from(block.syntax().text_range().start())]
        .trim()
        .to_owned();
    let case_indent = ctx.indent_at(cases[0].syntax().text_range().start());
    let close_indent = ctx.indent_at(switch.syntax().text_range().start());
    let mut body = String::from("{\n");
    for (labels, arm) in &groups {
        body.push_str(&case_indent);
        body.push_str(&case_head(labels));
        body.push_str(" -> ");
        match arm {
            Arm::Assign { value, .. } | Arm::Return(value) => {
                body.push_str(&value.syntax().text().to_string());
                body.push(';');
            }
            Arm::Throw(stmt) => body.push_str(&stmt.syntax().text().to_string()),
        }
        body.push('\n');
    }
    body.push_str(&close_indent);
    body.push('}');
    let switch_range = switch.syntax().text_range();
    let edit = if returns {
        TextEdit::replace(switch_range, format!("return switch {selector} {body};"))
    } else {
        let Some((target, _binding)) = target else {
            return;
        };
        // 前面紧挨着 `T x;`：合并
        let previous = switch
            .syntax()
            .prev_sibling()
            .and_then(ast::LocalVarDecl::cast)
            .filter(|decl| {
                let mut declarators = decl.declarators();
                matches!(
                    (declarators.next(), declarators.next()),
                    (Some(d), None) if d.initializer().is_none()
                        && d.extra_dims() == 0
                        && d.name().is_some_and(|n| n.text() == target.as_str())
                )
            });
        match previous {
            Some(decl) => {
                let head = ctx.text[usize::from(decl.syntax().text_range().start())
                    ..usize::from(decl.syntax().text_range().end())]
                    .trim_end_matches(';')
                    .trim_end()
                    .to_owned();
                TextEdit::replace(
                    TextRange::new(decl.syntax().text_range().start(), switch_range.end()),
                    format!("{head} = switch {selector} {body};"),
                )
            }
            None => TextEdit::replace(
                switch_range,
                format!("{target} = switch {selector} {body};"),
            ),
        }
    };
    out.push(ctx.assist(
        "switch_to_expression",
        base_db::trs!("改成 switch 表达式", "Convert to switch expression"),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}
