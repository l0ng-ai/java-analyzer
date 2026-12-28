//! 和字段有关的重构：内联常量、把表达式提取成字段。

use hir::{class_data, Definition, Ty, TypeRef};
use ide_db::{search::find_references, TextEdit};
use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use super::{
    fixes::import_for,
    refactor::{
        group_edits, is_atomic, is_pure_argument, local_names_around, statement_removal_range,
    },
    Assist, AssistCtx, AssistKind,
};
use crate::FileId;

fn node_at(root: &SyntaxNode, range: TextRange) -> Option<SyntaxNode> {
    match root.covering_element(range) {
        NodeOrToken::Node(node) => Some(node),
        NodeOrToken::Token(token) => token.parent(),
    }
}

// Java evaluates an expression-qualified static field access even when the
// field is a compile-time constant (JLS 15.11.1). Only discard qualifiers
// whose evaluation cannot cause observable effects or throw.
fn discardable_constant_qualifier(
    ctx: &AssistCtx<'_>,
    file: base_db::SourceFile,
    mut expr: ast::Expr,
) -> bool {
    while let ast::Expr::ParenExpr(paren) = expr {
        let Some(inner) = paren.expr() else {
            return false;
        };
        expr = inner;
    }
    match expr {
        ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_) => true,
        ast::Expr::NameExpr(name) => name
            .name_ref()
            .and_then(|name| ctx.sema.classify_name_ref(file, &name))
            .is_some_and(|def| matches!(def, Definition::Class(_) | Definition::Local(_))),
        // A qualified type name has no runtime evaluation. Prove every
        // segment is a package or class, rather than dropping a field read.
        ast::Expr::FieldAccess(access) => access.syntax().descendants().all(|node| {
            if ast::Expr::can_cast(node.kind())
                && !matches!(
                    node.kind(),
                    SyntaxKind::FIELD_ACCESS | SyntaxKind::NAME_EXPR
                )
            {
                return false;
            }
            let Some(name) = ast::NameRef::cast(node) else {
                return true;
            };
            matches!(
                ctx.sema.classify_name_ref(file, &name),
                Some(Definition::Class(_) | Definition::Package(_))
            )
        }),
        _ => false,
    }
}

/// `static final` 常量：把所有引用换成它的初值，删掉声明。
///
/// 初值里不能有名字（只由字面量和运算符组成），这样在任何地方展开都表示同样的值；
/// 带名字的初值只在名字都指向 `final` 字段（或类型）、所有引用都位于声明它的类里、
/// 使用处没有同名局部变量时才内联。
pub(super) fn inline_constant(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let db = ctx.db;
    let Some(token) = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start()) else {
        return;
    };
    let Some(parent) = token.parent() else {
        return;
    };
    let def = if let Some(name) = ast::Name::cast(parent.clone()) {
        ctx.sema.classify_name(ctx.file, &name)
    } else if let Some(name_ref) = ast::NameRef::cast(parent) {
        ctx.sema.classify_name_ref(ctx.file, &name_ref)
    } else {
        None
    };
    let Some(Definition::Field(field)) = def else {
        return;
    };
    let Some(data) = class_data(db, field.class) else {
        return;
    };
    let Some(field_data) = data.fields.get(field.idx as usize) else {
        return;
    };
    if !field_data.flags.is_static()
        || !field_data.flags.contains(hir::Modifiers::FINAL)
        || field_data.is_enum_constant()
    {
        return;
    }
    let Some(source) = Definition::Field(field).source(db) else {
        return;
    };
    let decl_file = source.file;
    let decl_file_id: FileId = decl_file.file_id(db);
    let decl_root = base_db::parse(db, decl_file).syntax_node();
    let Some(declarator) = node_at(&decl_root, source.focus_range)
        .and_then(|n| n.ancestors().find_map(ast::VariableDeclarator::cast))
    else {
        return;
    };
    let Some(init) = declarator.initializer() else {
        return;
    };
    let Some(field_decl) = declarator
        .syntax()
        .parent()
        .filter(|p| p.kind() == SyntaxKind::FIELD_DECL)
    else {
        return;
    };
    if field_decl
        .children()
        .filter(|c| c.kind() == SyntaxKind::VARIABLE_DECLARATOR)
        .count()
        != 1
        || init.syntax().kind() == SyntaxKind::ARRAY_INITIALIZER
        || !is_pure_argument(&init)
    {
        return;
    }
    let has_names = init
        .syntax()
        .descendants()
        .any(|n| n.kind() == SyntaxKind::NAME_REF);
    // 初值里的名字必须都是不会变的东西（`final` 字段、类型、包），也不能读数组元素：
    // 读可变字段的初值只在类初始化时求值一次，展开到使用处会读到之后的新值
    let stable = init.syntax().descendants().all(|n| {
        if n.kind() == SyntaxKind::ARRAY_ACCESS {
            return false;
        }
        let Some(name_ref) = ast::NameRef::cast(n) else {
            return true;
        };
        match ctx.sema.classify_name_ref(decl_file, &name_ref) {
            Some(Definition::Field(used)) => {
                hir::field_flags(db, used).is_some_and(|f| f.contains(hir::Modifiers::FINAL))
            }
            Some(Definition::Class(_) | Definition::Package(_)) => true,
            _ => false,
        }
    });
    // A final field need not be a JLS constant variable. Re-evaluating
    // its initializer can create a new boxed/string object, change class
    // initialization, or observe a later value of another final field.
    // Do not conflate an unknown constant with a proven nonconstant.
    if !stable || hir::field_certainly_not_constant(db, field) {
        return;
    }
    // 初值里的简单名在使用处不能被同名的局部变量、形参遮蔽
    let simple_names: Vec<String> = init
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .filter(|r| {
            r.syntax()
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::NAME_EXPR)
        })
        .map(|r| r.text().to_string())
        .collect();
    let init_text = init.syntax().text().to_string();
    // A primitive constant's initializer may have undergone assignment
    // conversion (e.g. long VALUE = 1, char VALUE = 65). Keep the declared
    // type and rounded/narrowed value when substituting it at another use.
    let converted_init = if let TypeRef::Primitive(declared) = &field_data.ty {
        match ctx.sema.type_of_expr(decl_file, &init) {
            Some(Ty::Primitive(actual)) if actual == *declared => None,
            Some(Ty::Primitive(actual))
                if declared.is_numeric()
                    && actual.is_numeric()
                    && hir::field_constant(db, field).is_some() =>
            {
                let operand = if is_atomic(&init) {
                    init_text.clone()
                } else {
                    format!("({init_text})")
                };
                Some(format!("({}) {operand}", declared.name()))
            }
            // Do not guess an assignment conversion from an unknown or
            // runtime-evaluated initializer.
            _ => return,
        }
    } else {
        None
    };
    let references = find_references(db, &Definition::Field(field));
    let decl_text: &str = decl_file.text(db);
    let mut edits: Vec<(FileId, TextEdit)> = vec![(
        decl_file_id,
        TextEdit::replace(
            statement_removal_range(decl_text, field_decl.text_range()),
            "",
        ),
    )];
    for reference in &references {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            return;
        };
        let root = base_db::parse(db, file).syntax_node();
        let text: &str = file.text(db);
        let Some(node) = node_at(&root, reference.range) else {
            return;
        };
        // `import static p.C.NAME;`：删掉这条 import
        if let Some(import) = node
            .ancestors()
            .find(|n| n.kind() == SyntaxKind::IMPORT_DECL)
        {
            edits.push((
                reference.file_id,
                TextEdit::replace(statement_removal_range(text, import.text_range()), ""),
            ));
            continue;
        }
        if has_names && ctx.sema.enclosing_class(file, &node) != Some(field.class) {
            return;
        }
        if !simple_names.is_empty()
            && local_names_around(ctx, &node)
                .iter()
                .any(|local| simple_names.contains(local))
        {
            return;
        }
        // `C.NAME` / `this.NAME` 整个换掉
        let Some(name_ref) = node.ancestors().find_map(ast::NameRef::cast) else {
            return;
        };
        let target = match name_ref.syntax().parent() {
            Some(p) if p.kind() == SyntaxKind::FIELD_ACCESS => p,
            Some(p) if p.kind() == SyntaxKind::NAME_EXPR => p,
            _ => return,
        };
        let Some(target_expr) = ast::Expr::cast(target.clone()) else {
            return;
        };
        if let ast::Expr::FieldAccess(access) = &target_expr {
            if !access
                .receiver()
                .is_some_and(|receiver| discardable_constant_qualifier(ctx, file, receiver))
            {
                return;
            }
        }
        // 被赋值的位置（不应该出现，final）放弃
        if target
            .parent()
            .and_then(ast::AssignExpr::cast)
            .and_then(|a| a.lhs())
            .is_some_and(|lhs| lhs.syntax() == target_expr.syntax())
        {
            return;
        }
        let safe_context = target.parent().is_some_and(|p| {
            matches!(
                p.kind(),
                SyntaxKind::ARG_LIST
                    | SyntaxKind::VARIABLE_DECLARATOR
                    | SyntaxKind::RETURN_STMT
                    | SyntaxKind::PAREN_EXPR
                    | SyntaxKind::ARRAY_INITIALIZER
            )
        });
        // 二元运算里：初值的运算符优先级更高（或相同且在左边）时不用括号
        let binds_tighter = match (&init, target.parent().and_then(ast::BinaryExpr::cast)) {
            (ast::Expr::BinaryExpr(inner), Some(outer)) => {
                match (
                    inner.op_kind().map(precedence),
                    outer.op_kind().map(precedence),
                ) {
                    (Some(i), Some(o)) => {
                        let is_lhs = outer.lhs().is_some_and(|l| l.syntax() == &target);
                        i > o || (i == o && is_lhs)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        let replacement = if let Some(converted) = &converted_init {
            if safe_context {
                converted.clone()
            } else {
                format!("({converted})")
            }
        } else if is_atomic(&init) || safe_context || binds_tighter {
            init_text.clone()
        } else {
            format!("({init_text})")
        };
        edits.push((
            reference.file_id,
            TextEdit::replace(target.text_range(), replacement),
        ));
    }
    let name = field_data.name.to_string();
    out.push(Assist {
        id: "inline_constant",
        label: base_db::tr!("内联常量 {name}", "Inline constant {name}"),
        kind: AssistKind::RefactorInline,
        change: group_edits(edits),
    });
}

/// 二元运算符的优先级，越大结合得越紧。
fn precedence(op: SyntaxKind) -> u8 {
    match op {
        SyntaxKind::PIPE_PIPE => 1,
        SyntaxKind::AMP_AMP => 2,
        SyntaxKind::PIPE => 3,
        SyntaxKind::CARET => 4,
        SyntaxKind::AMP => 5,
        SyntaxKind::EQ_EQ | SyntaxKind::NEQ => 6,
        SyntaxKind::LT | SyntaxKind::GT | SyntaxKind::LT_EQ | SyntaxKind::GT_EQ => 7,
        SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR => 8,
        SyntaxKind::PLUS | SyntaxKind::MINUS => 9,
        SyntaxKind::STAR | SyntaxKind::SLASH | SyntaxKind::PERCENT => 10,
        _ => 0,
    }
}

/// 在类体里插入一个字段：放在已有字段后面，没有字段时放在类体开头。
fn insert_field(ctx: &AssistCtx<'_>, class_decl: &ast::TypeDecl, line: &str) -> Option<TextEdit> {
    let body = class_decl.body()?;
    let class_indent = ctx.indent_at(class_decl.syntax().text_range().start());
    let member_indent = format!("{class_indent}    ");
    let last_field = body
        .members()
        .filter(|m| matches!(m, ast::Member::FieldDecl(_)))
        .last();
    match last_field {
        Some(field) => Some(TextEdit::insert(
            field.syntax().text_range().end(),
            format!("\n{member_indent}{line}"),
        )),
        None => {
            let open = body
                .syntax()
                .first_token()
                .filter(|t| t.kind() == SyntaxKind::L_CURLY)?;
            Some(TextEdit::insert(
                open.text_range().end(),
                format!("\n{member_indent}{line}\n"),
            ))
        }
    }
}

// Assignment supplies a new target type. Method invocations with a fixed
// primitive result and numeric/boolean conditionals are target-independent;
// reference-poly calls must not be inferred anew merely to extract a field.
fn without_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::ParenExpr(paren) = &expr {
        let Some(inner) = paren.expr() else {
            break;
        };
        expr = inner;
    }
    expr
}

fn fixed_value_type(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> bool {
    let expr = without_parens(expr.clone());
    let Some(ty) = ctx.sema.type_of_expr(ctx.file, &expr) else {
        return false;
    };
    match &expr {
        ast::Expr::MethodCall(call) => call.name_ref().is_some_and(|name| {
            matches!(
                ctx.sema.classify_name_ref(ctx.file, &name),
                Some(Definition::Method(id)) if hir::method_sig(ctx.db, id).ret == ty
            )
        }),
        ast::Expr::ConditionalExpr(cond) => {
            ty.is_primitive()
                && cond.then_expr().is_some_and(|e| {
                    ctx.sema
                        .type_of_expr(ctx.file, &e)
                        .is_some_and(|t| t.unboxed(ctx.db).is_some())
                        && fixed_value_type(ctx, &e)
                })
                && cond.else_expr().is_some_and(|e| {
                    ctx.sema
                        .type_of_expr(ctx.file, &e)
                        .is_some_and(|t| t.unboxed(ctx.db).is_some())
                        && fixed_value_type(ctx, &e)
                })
        }
        ast::Expr::SwitchExpr(switch) => {
            // Switch is poly in assignment and invocation contexts. Only
            // retain a standalone primitive switch with independently typed
            // primitive result expressions, not its inferred target.
            let mut node = expr.syntax().clone();
            while let Some(parent) = node.parent().filter(|p| p.kind() == SyntaxKind::PAREN_EXPR) {
                node = parent;
            }
            if !node.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    SyntaxKind::BINARY_EXPR | SyntaxKind::UNARY_EXPR | SyntaxKind::CAST_EXPR
                )
            }) {
                return false;
            }
            let Some(block) = switch.block() else {
                return false;
            };
            let results = block.syntax().descendants().filter_map(|n| {
                let result = if let Some(stmt) = ast::YieldStmt::cast(n.clone()) {
                    stmt.expr()
                } else {
                    let stmt = ast::ExprStmt::cast(n.clone())?;
                    let case = n.parent().and_then(ast::SwitchCase::cast)?;
                    if !case.is_arrow() {
                        return None;
                    }
                    stmt.expr()
                };
                // Ignore result expressions of nested switches.
                n.ancestors()
                    .find(|p| p.kind() == SyntaxKind::SWITCH_EXPR)
                    .filter(|p| p == expr.syntax())?;
                result
            });
            let mut any = false;
            for result in results {
                any = true;
                if !ctx
                    .sema
                    .type_of_expr(ctx.file, &result)
                    .is_some_and(|t| t.is_primitive())
                    || !fixed_value_type(ctx, &result)
                {
                    return false;
                }
            }
            any
        }
        _ => true,
    }
}

// A boolean assignment does not propagate pattern variables or the
// true/false-specific definite-assignment facts of its RHS.
fn loses_boolean_flow(ctx: &AssistCtx<'_>, expr: &ast::Expr, member: &SyntaxNode) -> bool {
    let range = expr.syntax().text_range();
    let used_after = |local| {
        member
            .descendants()
            .filter_map(ast::NameRef::cast)
            .any(|r| {
                r.syntax().text_range().start() >= range.end()
                    && ctx.sema.classify_name_ref(ctx.file, &r) == Some(Definition::Local(local))
            })
    };
    for node in expr.syntax().descendants() {
        if let Some(pattern) = ast::InstanceofExpr::cast(node.clone()).and_then(|e| e.pattern()) {
            if pattern.syntax().descendants().filter_map(ast::Name::cast).any(|n| {
                matches!(ctx.sema.classify_name(ctx.file, &n), Some(Definition::Local(local)) if used_after(local))
            }) {
                return true;
            }
        }
        // Only writes to locals that lack a declaration initializer can lose
        // a definite-assignment fact. Already initialized locals and
        // parameters remain eligible, as do writes used only within the RHS.
        let Some(target) = super::refactor::write_target(&node).flatten() else {
            continue;
        };
        let ast::Expr::NameExpr(name) = without_parens(target) else {
            continue;
        };
        let Some(Definition::Local(local)) = name
            .name_ref()
            .and_then(|r| ctx.sema.classify_name_ref(ctx.file, &r))
        else {
            continue;
        };
        let decl_range = hir::infer(ctx.db, local.body).local(local.id).decl_range;
        if node_at(&ctx.root, decl_range)
            .and_then(|n| n.ancestors().find_map(ast::VariableDeclarator::cast))
            .is_some_and(|decl| decl.initializer().is_none())
            && used_after(local)
            // Taking the whole selected RHS preserves its internal flow;
            // only conditionally executed writes can lose conditional DA.
            && !super::hoistable(&node, expr.syntax())
        {
            return true;
        }
    }
    false
}

/// 选中的表达式提取成字段。表达式不用局部变量时成为字段的初值（`private final`），
/// 否则在当前语句前面给字段赋值。
pub(super) fn extract_field(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let db = ctx.db;
    if ctx.range.is_empty() {
        return;
    }
    let selected = &ctx.text[usize::from(ctx.range.start())..usize::from(ctx.range.end())];
    let leading = selected.len() - selected.trim_start().len();
    let trailing = selected.len() - selected.trim_end().len();
    let range = TextRange::new(
        ctx.range.start() + TextSize::from(leading as u32),
        ctx.range.end() - TextSize::from(trailing as u32),
    );
    let Some(expr) = node_at(&ctx.root, range)
        .and_then(|n| n.ancestors().find_map(ast::Expr::cast))
        .filter(|e| e.syntax().text_range() == range)
    else {
        return;
    };
    // 赋值的左边、lambda、单独的名字没有提取的意义
    if matches!(expr, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
        || expr
            .syntax()
            .parent()
            .and_then(ast::AssignExpr::cast)
            .and_then(|a| a.lhs())
            .is_some_and(|lhs| lhs.syntax() == expr.syntax())
    {
        return;
    }
    let Some(ty) = ctx.sema.type_of_expr(ctx.file, &expr) else {
        return;
    };
    if ty.contains_unknown() || matches!(ty, Ty::Null | Ty::Void | Ty::Intersection(_)) {
        return;
    }
    // 所在的成员和语句
    let Some(member) = expr.syntax().ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::INITIALIZER_BLOCK
        )
    }) else {
        return;
    };
    let Some(class_decl) = member.ancestors().find_map(ast::TypeDecl::cast) else {
        return;
    };
    let Some(class) = ctx.sema.class_of_decl(ctx.file, &class_decl) else {
        return;
    };
    if class_decl.syntax().kind() == SyntaxKind::INTERFACE_DECL {
        return;
    }
    // 在 lambda / 匿名类里提取会改变求值时机，不提供
    if expr
        .syntax()
        .ancestors()
        .take_while(|n| n != &member)
        .any(|n| matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
    {
        return;
    }
    let is_static = member
        .children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|m| m.has(SyntaxKind::STATIC_KW))
        || member
            .children_with_tokens()
            .any(|e| e.kind() == SyntaxKind::STATIC_KW);
    let uses_locals = expr
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .any(|n| {
            matches!(
                ctx.sema.classify_name_ref(ctx.file, &n),
                Some(Definition::Local(_))
            )
        });
    let Some(stmt) = expr
        .syntax()
        .ancestors()
        .find(|n| n.parent().is_some_and(|p| p.kind() == SyntaxKind::BLOCK))
    else {
        return;
    };
    let whole_statement = stmt.kind() == SyntaxKind::EXPR_STMT
        && stmt.children().next().as_ref() == Some(expr.syntax());
    // A local-dependent field has to be assigned at the original evaluation
    // time. Keep ordinary statement extraction, but do not hoist across
    // conditional/repeated evaluation, earlier operands, or local declarations.
    if uses_locals
        && expr
            .syntax()
            .ancestors()
            .take_while(|n| n != &member)
            .any(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
    {
        return;
    }
    let in_place = uses_locals
        && !whole_statement
        && (!super::hoistable(expr.syntax(), &stmt)
            || super::reorders_evaluation(ctx, &expr, &stmt)
            || super::uses_inner_local(ctx, &expr, &stmt)
            // Even a read or an implicit conversion in an earlier operand can
            // throw. A primitive assignment at the original site avoids
            // moving any evaluation across that operand.
            || (ty.is_primitive()
                && stmt.descendants().any(|node| {
                    ast::Expr::can_cast(node.kind())
                        && node.text_range().end() <= range.start()
                }))
            || matches!(stmt.kind(), SyntaxKind::ASSERT_STMT | SyntaxKind::TRY_STMT));
    if in_place {
        // Reference/poly expressions can change target typing when put inside
        // an assignment. Limit the in-place form to primitive values, and do
        // not replace constant expressions or constant-required contexts.
        let Some(body) = ctx.sema.body_of(ctx.file, expr.syntax()) else {
            return;
        };
        if !ty.is_primitive()
            || !fixed_value_type(ctx, &expr)
            || (ty.unboxed(db) == Some(hir::PrimitiveType::Boolean)
                && loses_boolean_flow(ctx, &expr, &member))
            || hir::strict_expr_constant(db, &ctx.sema.infer(body), expr.syntax())
                != Err(hir::NoConstant::Never)
            || expr
                .syntax()
                .ancestors()
                .take_while(|n| n != &member)
                .any(|n| matches!(n.kind(), SyntaxKind::SWITCH_LABEL | SyntaxKind::ANNOTATION))
        {
            return;
        }
        let mut target = expr.syntax().clone();
        while let Some(parent) = target.parent() {
            if parent.kind() == SyntaxKind::PAREN_EXPR {
                target = parent;
            } else {
                if super::refactor::write_target(&parent)
                    .flatten()
                    .is_some_and(|lhs| lhs.syntax() == &target)
                {
                    return;
                }
                break;
            }
        }
    }
    // 字段名：按表达式起名，避开已有的字段和体里用到的名字
    let mut name = super::fresh_local_name(&expr, &stmt);
    let mut reserved: rustc_hash::FxHashSet<String> = super::fields_of(&class_decl)
        .into_iter()
        .map(|f| f.name)
        .collect();
    for ancestor in std::iter::once(class).chain(hir::all_supers(db, class).iter().copied()) {
        if let Some(data) = class_data(db, ancestor) {
            reserved.extend(data.fields.iter().map(|f| f.name.to_string()));
        }
    }
    // Keep field references throughout the enclosing class (including
    // nested classes) bound to their original declarations.
    reserved.extend(
        class_decl
            .syntax()
            .descendants()
            .filter_map(ast::NameRef::cast)
            .filter(|r| {
                r.syntax().parent().is_some_and(|p| {
                    matches!(p.kind(), SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS)
                })
            })
            .map(|r| r.text().to_string()),
    );
    // Qualified instance assignment needs no unused parameter reservation,
    // but the legacy hoisted read and static assignment are unqualified.
    if uses_locals && (is_static || (!whole_statement && !in_place)) {
        reserved.extend(local_names_around(ctx, expr.syntax()));
    }
    let base = name.clone();
    let mut n = 2;
    while reserved.contains(&name) {
        name = format!("{base}{n}");
        n += 1;
    }
    let ty_text = ty.display(db);
    let modifiers = match (is_static, uses_locals) {
        (true, false) => "private static final",
        (true, true) => "private static",
        (false, false) => "private final",
        (false, true) => "private",
    };
    let expr_text = expr.syntax().text().to_string();
    let mut edits = Vec::new();
    let field_line = if uses_locals {
        format!("{modifiers} {ty_text} {name};")
    } else {
        format!("{modifiers} {ty_text} {name} = {expr_text};")
    };
    let Some(field_edit) = insert_field(ctx, &class_decl, &field_line) else {
        return;
    };
    edits.push(field_edit);
    if let Some(import) = import_for(ctx, &ty, expr.syntax()) {
        edits.push(import);
    }
    if uses_locals {
        let indent = ctx.indent_at(stmt.text_range().start());
        let qualified = if is_static {
            name.clone()
        } else {
            format!("this.{name}")
        };
        // 表达式就是整条表达式语句时直接换成赋值
        if whole_statement || in_place {
            let assignment = format!("{qualified} = {expr_text}");
            // Parenthesize assignment values, except when Java requires a
            // statement expression (including an unbraced body or for update).
            let statement_expression = expr.syntax().parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    SyntaxKind::EXPR_STMT | SyntaxKind::FOR_INIT | SyntaxKind::FOR_UPDATE
                )
            });
            let replacement = if whole_statement || statement_expression {
                assignment
            } else {
                format!("({assignment})")
            };
            edits.push(TextEdit::replace(expr.syntax().text_range(), replacement));
        } else {
            edits.push(TextEdit::insert(
                stmt.text_range().start(),
                format!("{qualified} = {expr_text};\n{indent}"),
            ));
            edits.push(TextEdit::replace(expr.syntax().text_range(), name.clone()));
        }
    } else {
        edits.push(TextEdit::replace(expr.syntax().text_range(), name.clone()));
    }
    let anchor = uses_locals.then_some(&stmt);
    // An in-place assignment is deliberately evaluated once per original
    // use. Do not offer a replace-all variant that reuses a stale field.
    let other_occurrences = if in_place {
        Vec::new()
    } else {
        super::occurrences::equivalent_occurrences(ctx, &expr, anchor)
    };
    let make_edits = |replace_all: bool| {
        let mut edits = edits.clone();
        if replace_all {
            edits.extend(
                other_occurrences
                    .iter()
                    .map(|range| TextEdit::replace(*range, name.clone())),
            );
        }
        edits.sort_by_key(|e| e.range.start());
        edits
    };
    out.push(ctx.assist(
        "extract_field",
        base_db::trs!("提取为字段", "Extract field"),
        AssistKind::RefactorExtract,
        make_edits(false),
    ));
    let count = other_occurrences.len() + 1;
    if count > 1 {
        out.push(ctx.assist(
            "extract_field",
            base_db::tr!(
                "提取为字段（替换全部 {} 处）",
                "Extract field (replace all {} occurrences)",
                count
            ),
            AssistKind::RefactorExtract,
            make_edits(true),
        ));
    }
}

/// 在字段名上：为字段类型的公开实例方法生成转发方法（类里已有同名同参数个数的方法时跳过）。
pub(super) fn generate_delegates(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let db = ctx.db;
    let Some(token) = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start()) else {
        return;
    };
    let Some(name) = token.parent().and_then(ast::Name::cast) else {
        return;
    };
    let Some(declarator) = name
        .syntax()
        .parent()
        .and_then(ast::VariableDeclarator::cast)
    else {
        return;
    };
    if declarator
        .syntax()
        .parent()
        .is_none_or(|p| p.kind() != SyntaxKind::FIELD_DECL)
    {
        return;
    }
    let Some(hir::BodyId::Field(field)) = ctx.sema.body_of(ctx.file, declarator.syntax()) else {
        return;
    };
    let Some((class, decl)) = ctx.enclosing_class() else {
        return;
    };
    if class != field.class {
        return;
    }
    let Some(data) = class_data(db, class) else {
        return;
    };
    let field_ty = hir::field_ty(db, field);
    if !matches!(field_ty, Ty::Class(..)) {
        return;
    }
    let field_name = name.text();
    let mut seen: Vec<(String, usize)> = data
        .methods
        .iter()
        .map(|m| (m.name.to_string(), m.params.len()))
        .collect();
    let mut members: Vec<Vec<String>> = Vec::new();
    for candidate in hir::all_methods(db, ctx.platform(), &field_ty) {
        let Some(owner) = class_data(db, candidate.id.class) else {
            continue;
        };
        let Some(method) = owner.methods.get(candidate.id.idx as usize) else {
            continue;
        };
        if &*owner.binary_name == "java/lang/Object"
            || method.is_constructor
            || method.flags.is_static()
            || method.flags.visibility() != hir::Visibility::Public
            || method.flags.contains(hir::Modifiers::SYNTHETIC)
        {
            continue;
        }
        let key = (method.name.to_string(), method.params.len());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let params = ide_db::render::method_params(db, candidate.id, &candidate.subst);
        let args: Vec<&str> = params
            .iter()
            .filter_map(|p| p.split_whitespace().last())
            .collect();
        let ret = candidate.ret_ty(db, ctx.platform());
        let type_params = if method.type_params.is_empty() {
            String::new()
        } else {
            let decls: Vec<String> = (0..method.type_params.len())
                .map(|idx| {
                    ide_db::render::type_param_decl(
                        db,
                        hir::TypeParamId {
                            owner: hir::GenericOwner::Method(candidate.id),
                            idx: idx as u32,
                        },
                    )
                })
                .collect();
            format!("<{}> ", decls.join(", "))
        };
        let sig = hir::method_sig(db, candidate.id);
        let throws = if sig.throws.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = sig.throws.iter().map(|t| t.display(db)).collect();
            format!(" throws {}", names.join(", "))
        };
        // A forwarded parameter can have the same name as the backing
        // field. In that case an unqualified receiver binds the parameter,
        // not the field (and may even dispatch to a different object).
        let prefix = if args.contains(&field_name.as_str()) {
            "this."
        } else {
            ""
        };
        let call = format!("{prefix}{field_name}.{}({})", method.name, args.join(", "));
        let body = if ret == Ty::Void {
            format!("    {call};")
        } else {
            format!("    return {call};")
        };
        members.push(vec![
            format!(
                "public {type_params}{} {}({}){throws} {{",
                ret.display(db),
                method.name,
                params.join(", ")
            ),
            body,
            "}".to_owned(),
        ]);
    }
    if members.is_empty() {
        return;
    }
    let count = members.len();
    let Some(edit) = ctx.insert_members(&decl, &members) else {
        return;
    };
    out.push(ctx.assist(
        "generate_delegates",
        base_db::tr!(
            "为 `{field_name}` 生成 {count} 个委托方法",
            "Generate {count} delegate method(s) for `{field_name}`"
        ),
        AssistKind::Generate,
        vec![edit],
    ));
}
