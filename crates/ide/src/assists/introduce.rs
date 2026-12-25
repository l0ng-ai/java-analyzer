//! 引入形参：把方法里选中的表达式变成方法的新形参，所有调用处传入原来的表达式。
//!
//! 只处理不参与覆写的方法（`private` / `static`）。表达式里能用的名字：本方法的形参
//! （调用处换成对应的实参，形参在方法里不能被重新赋值）、静态字段 / 静态方法、类名和字面量；
//! 用到局部变量、实例成员、`this` 或 lambda 时不提供。

use hir::{class_data, Definition, LocalKind, Ty, Visibility};
use ide_db::{search::find_references, TextEdit};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use super::{
    refactor::{group_edits, is_atomic, is_pure_argument},
    Assist, AssistCtx, AssistKind,
};
use crate::FileId;

/// 去掉选区两端的空白。
fn trimmed_selection(ctx: &AssistCtx<'_>) -> Option<TextRange> {
    if ctx.range.is_empty() {
        return None;
    }
    let selected = &ctx.text[usize::from(ctx.range.start())..usize::from(ctx.range.end())];
    let leading = selected.len() - selected.trim_start().len();
    let trailing = selected.len() - selected.trim_end().len();
    if leading + trailing >= selected.len() {
        return None;
    }
    Some(TextRange::new(
        ctx.range.start() + TextSize::from(leading as u32),
        ctx.range.end() - TextSize::from(trailing as u32),
    ))
}

/// 表达式里用到的名字。
enum Use {
    /// 第几个形参
    Param(usize, TextRange),
    /// 只能在同一个文件里写出来的名字（类名、不带限定的静态成员、私有静态成员）
    FileLocal,
    /// 在哪儿都能写的名字（带限定的成员）
    Anywhere,
}

fn classify_use(
    ctx: &AssistCtx<'_>,
    name_ref: &ast::NameRef,
    param_decls: &[TextRange],
) -> Option<Use> {
    let db = ctx.db;
    let parent = name_ref.syntax().parent()?;
    let qualified = match parent.kind() {
        SyntaxKind::METHOD_CALL => ast::MethodCall::cast(parent.clone())?.receiver().is_some(),
        SyntaxKind::FIELD_ACCESS => true,
        _ => false,
    };
    match ctx.sema.classify_name_ref(ctx.file, name_ref)? {
        Definition::Local(local) => {
            let result = hir::infer(db, local.body);
            let decl_range = result.local_decl_range(local.id);
            let data = result.local(local.id);
            if data.kind != LocalKind::Param {
                return None;
            }
            let index = param_decls
                .iter()
                .position(|r| r.contains_range(decl_range))?;
            Some(Use::Param(index, name_ref.syntax().text_range()))
        }
        Definition::Field(field) => {
            let data = class_data(db, field.class)?;
            let field_data = data.fields.get(field.idx as usize)?;
            if !field_data.flags.is_static() && !qualified {
                return None;
            }
            if !qualified || field_data.flags.visibility() == Visibility::Private {
                Some(Use::FileLocal)
            } else {
                Some(Use::Anywhere)
            }
        }
        Definition::Method(method) => {
            let data = class_data(db, method.class)?;
            let method_data = data.methods.get(method.idx as usize)?;
            if !method_data.flags.is_static() && !qualified {
                return None;
            }
            if !qualified || method_data.flags.visibility() == Visibility::Private {
                Some(Use::FileLocal)
            } else {
                Some(Use::Anywhere)
            }
        }
        // `java.lang` 里的类在哪儿都能直接写
        Definition::Class(class) => {
            let binary = class.binary_name(db);
            let in_java_lang = binary
                .strip_prefix("java/lang/")
                .is_some_and(|rest| !rest.contains('/'));
            Some(if in_java_lang {
                Use::Anywhere
            } else {
                Use::FileLocal
            })
        }
        Definition::Package(_) => Some(Use::FileLocal),
        Definition::TypeParam(_) => None,
    }
}

/// 由表达式起形参名：名字 / 成员访问取最后的名字，`getFoo()` 取 `foo`，否则按类型起名。
fn suggest_name(ctx: &AssistCtx<'_>, expr: &ast::Expr, ty: &Ty) -> String {
    let lower_camel = |s: &str| -> String {
        if s.chars()
            .all(|c| c.is_uppercase() || c == '_' || c.is_ascii_digit())
        {
            // CONSTANT_CASE → constantCase
            let mut out = String::new();
            for (i, part) in s.split('_').filter(|p| !p.is_empty()).enumerate() {
                let lower = part.to_lowercase();
                if i == 0 {
                    out.push_str(&lower);
                } else {
                    out.push_str(&super::capitalize(&lower));
                }
            }
            out
        } else {
            let mut chars = s.chars();
            match chars.next() {
                Some(c) => c.to_lowercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    };
    let from_expr = match expr {
        ast::Expr::NameExpr(e) => e.name_ref().map(|n| n.text().to_string()),
        ast::Expr::FieldAccess(a) => a.name_ref().map(|n| n.text().to_string()),
        ast::Expr::MethodCall(c) => c.name_ref().map(|n| {
            let name = n.text().to_string();
            for prefix in ["get", "is", "to"] {
                if let Some(rest) = name.strip_prefix(prefix) {
                    if rest.starts_with(|c: char| c.is_uppercase()) {
                        return rest.to_owned();
                    }
                }
            }
            name
        }),
        _ => None,
    };
    let base = from_expr
        .map(|n| lower_camel(&n))
        .unwrap_or_else(|| match ty {
            Ty::Primitive(p) => match p.name() {
                "boolean" => "flag".to_owned(),
                "char" => "c".to_owned(),
                "double" | "float" => "value".to_owned(),
                _ => "n".to_owned(),
            },
            Ty::Class(class, _) => match class_data(ctx.db, *class) {
                Some(d) if &*d.binary_name == "java/lang/String" => "text".to_owned(),
                Some(d) => lower_camel(&d.name),
                None => "value".to_owned(),
            },
            Ty::Array(_) => "values".to_owned(),
            _ => "value".to_owned(),
        });
    let keyword = matches!(
        base.as_str(),
        "int"
            | "long"
            | "short"
            | "byte"
            | "char"
            | "float"
            | "double"
            | "boolean"
            | "class"
            | "new"
            | "default"
            | "string"
            | "object"
    );
    if keyword || base.is_empty() {
        "value".to_owned()
    } else {
        base
    }
}

/// 类型里的类都能在 `node` 处用简单名写出来。
fn writable(ctx: &AssistCtx<'_>, ty: &Ty, node: &SyntaxNode) -> bool {
    match ty {
        Ty::Primitive(_) => true,
        Ty::Array(element) => writable(ctx, element, node),
        Ty::Class(class, args) => {
            let binary = class.binary_name(ctx.db);
            let tail = binary.rsplit('/').next().unwrap_or(&binary);
            if tail.contains('$') {
                return false;
            }
            let scope = ctx.sema.type_scope(ctx.file, node);
            matches!(
                hir::resolve_simple_type(ctx.db, &scope, tail),
                Some(hir::TypeNs::Class(found)) if found == *class
            ) && args.iter().all(|a| writable(ctx, a, node))
        }
        _ => false,
    }
}

// The original argument is evaluated before the later arguments, but the
// introduced expression repeats it at the end of the argument list. A later
// mutation can therefore change the copied value even when the used argument
// itself contains no side effects.
fn argument_is_stable(
    ctx: &AssistCtx<'_>,
    file: base_db::SourceFile,
    arg: &ast::Expr,
    later: &[ast::Expr],
) -> bool {
    if later.is_empty() {
        return true;
    }
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Receiver {
        Static,
        This,
        Local(hir::LocalDef),
    }
    fn unparenthesized(mut expr: ast::Expr) -> Option<ast::Expr> {
        while let ast::Expr::ParenExpr(paren) = expr {
            expr = paren.expr()?;
        }
        Some(expr)
    }
    fn field_key(
        ctx: &AssistCtx<'_>,
        file: base_db::SourceFile,
        expr: ast::Expr,
    ) -> Option<(hir::FieldId, Receiver)> {
        let (name, receiver) = match unparenthesized(expr)? {
            ast::Expr::NameExpr(name) => (name.name_ref()?, None),
            ast::Expr::FieldAccess(field) => (field.name_ref()?, Some(field.receiver()?)),
            _ => return None,
        };
        let Definition::Field(field) = ctx.sema.classify_name_ref(file, &name)? else {
            return None;
        };
        let receiver = if hir::field_flags(ctx.db, field)?.is_static() {
            Receiver::Static
        } else if let Some(receiver) = receiver {
            match unparenthesized(receiver)? {
                ast::Expr::ThisExpr(this) if this.qualifier().is_none() => Receiver::This,
                ast::Expr::SuperExpr(sup) if sup.qualifier().is_none() => Receiver::This,
                ast::Expr::NameExpr(name) => {
                    let Definition::Local(local) =
                        ctx.sema.classify_name_ref(file, &name.name_ref()?)?
                    else {
                        return None;
                    };
                    Receiver::Local(local)
                }
                _ => return None,
            }
        } else {
            Receiver::This
        };
        Some((field, receiver))
    }

    let mut reads_array = false;
    let mut local_reads = rustc_hash::FxHashSet::default();
    let mut field_reads = rustc_hash::FxHashSet::default();
    for node in arg.syntax().descendants() {
        reads_array |= node.kind() == SyntaxKind::ARRAY_ACCESS;
        if let Some(name) = ast::NameRef::cast(node.clone()) {
            if let Some(Definition::Local(local)) = ctx.sema.classify_name_ref(file, &name) {
                local_reads.insert(local);
            }
        }
        if let Some(field) = ast::Expr::cast(node).and_then(|expr| field_key(ctx, file, expr)) {
            field_reads.insert(field);
        }
    }
    // Only explicit writes in later arguments prove a conflict. An opaque
    // call or allocation alone is not evidence that the earlier value changes.
    for later_arg in later {
        if later_arg.syntax().kind() == SyntaxKind::LAMBDA_EXPR {
            continue;
        }
        for node in later_arg.syntax().descendants() {
            let Some(target) = super::refactor::write_target(&node)
                .flatten()
                .and_then(unparenthesized)
            else {
                continue;
            };
            // A nested lambda/class body does not execute as an argument
            // expression merely by being created.
            if node
                .ancestors()
                .take_while(|n| n != later_arg.syntax())
                .any(|n| matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
            {
                continue;
            }
            if target.syntax().kind() == SyntaxKind::ARRAY_ACCESS && reads_array {
                return false;
            }
            if let ast::Expr::NameExpr(name) = &target {
                if name.name_ref().and_then(|name| ctx.sema.classify_name_ref(file, &name))
                    .is_some_and(|def| matches!(def, Definition::Local(local) if local_reads.contains(&local)))
                {
                    return false;
                }
            }
            if field_key(ctx, file, target).is_some_and(|field| field_reads.contains(&field)) {
                return false;
            }
        }
    }
    true
}

/// 在 `(…)` 列表末尾追加一项。
fn append_to_list(list: &SyntaxNode, has_items: bool, text: &str) -> Option<TextEdit> {
    let close = list
        .last_token()
        .filter(|t| t.kind() == SyntaxKind::R_PAREN)?;
    let insert = if has_items {
        format!(", {text}")
    } else {
        text.to_owned()
    };
    Some(TextEdit::insert(close.text_range().start(), insert))
}

// Identify a field by its resolved declaration and, for instance fields, a
// definite local receiver. Unknown aliases are not evidence of a conflict.
fn definite_field(
    ctx: &AssistCtx<'_>,
    mut expr: ast::Expr,
) -> Option<(hir::FieldId, Option<hir::LocalDef>)> {
    while let ast::Expr::ParenExpr(paren) = expr {
        expr = paren.expr()?;
    }
    let (name, receiver) = match expr {
        ast::Expr::NameExpr(name) => (name.name_ref()?, None),
        ast::Expr::FieldAccess(field) => (field.name_ref()?, field.receiver()),
        _ => return None,
    };
    let Definition::Field(field) = ctx.sema.classify_name_ref(ctx.file, &name)? else {
        return None;
    };
    let flags = hir::field_flags(ctx.db, field)?;
    if flags.is_static() {
        return Some((field, None));
    }
    let mut receiver = receiver?;
    while let ast::Expr::ParenExpr(paren) = receiver {
        receiver = paren.expr()?;
    }
    let ast::Expr::NameExpr(receiver) = receiver else {
        return None;
    };
    let Definition::Local(local) = ctx
        .sema
        .classify_name_ref(ctx.file, &receiver.name_ref()?)?
    else {
        return None;
    };
    Some((field, Some(local)))
}

fn crosses_exception_or_lock_boundary(node: &SyntaxNode, block: &SyntaxNode) -> bool {
    node.ancestors()
        .skip(1)
        .take_while(|n| n != block)
        .any(|n| {
            matches!(
                n.kind(),
                SyntaxKind::TRY_STMT
                    | SyntaxKind::CATCH_CLAUSE
                    | SyntaxKind::FINALLY_CLAUSE
                    | SyntaxKind::SYNCHRONIZED_STMT
            )
        })
}

// Introducing a parameter deliberately changes evaluation placement. Do not
// guess about opaque calls: only suppress explicit conditional writes or a
// direct read moved before a proven preceding write to the same field.
fn evaluated_at_entry(ctx: &AssistCtx<'_>, expr: &ast::Expr, method: &ast::MethodDecl) -> bool {
    let Some(body) = method.body() else {
        return false;
    };
    let body = body.syntax();
    let selected = expr.syntax().text_range();
    let explicit_write = expr
        .syntax()
        .descendants()
        .any(|node| super::refactor::write_target(&node).is_some());
    if explicit_write {
        if !super::hoistable(expr.syntax(), body)
            || crosses_exception_or_lock_boundary(expr.syntax(), body)
        {
            return false;
        }
        // An earlier return/throw may skip an otherwise unconditional write;
        // returns in a nested lambda or class are unrelated.
        if body
            .descendants()
            .filter(|node| node.text_range().end() <= selected.start())
            .any(|node| {
                matches!(
                    node.kind(),
                    SyntaxKind::RETURN_STMT | SyntaxKind::THROW_STMT
                ) && !node.ancestors().skip(1).take_while(|n| n != body).any(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL | SyntaxKind::CLASS_BODY
                    )
                })
            })
        {
            return false;
        }
    }

    let reads: rustc_hash::FxHashSet<_> = expr
        .syntax()
        .descendants()
        .filter_map(ast::Expr::cast)
        .filter_map(|read| definite_field(ctx, read))
        .collect();
    let writes: rustc_hash::FxHashSet<_> = expr
        .syntax()
        .descendants()
        .filter_map(|node| super::refactor::write_target(&node).flatten())
        .filter_map(|target| definite_field(ctx, target))
        .collect();
    if reads.is_empty() && writes.is_empty() {
        return true;
    }
    for node in body
        .descendants()
        .filter(|node| node.text_range().end() <= selected.start())
    {
        let prior_write = super::refactor::write_target(&node)
            .flatten()
            .and_then(|target| definite_field(ctx, target))
            .is_some_and(|field| reads.contains(&field) || writes.contains(&field));
        let prior_read = !writes.is_empty()
            && ast::Expr::cast(node.clone())
                .and_then(|read| definite_field(ctx, read))
                .is_some_and(|field| writes.contains(&field));
        if !prior_write && !prior_read {
            continue;
        }
        // Only an access that is unconditional in a block shared by the
        // selection can prove the dependency. A write in another arm,
        // a nested lambda/class, or a caught path is not such evidence.
        let Some(block) = expr.syntax().ancestors().find(|ancestor| {
            ancestor.kind() == SyntaxKind::BLOCK
                && ancestor.text_range().contains_range(node.text_range())
        }) else {
            continue;
        };
        if super::hoistable(&node, &block)
            && !crosses_exception_or_lock_boundary(&node, &block)
            && !node
                .ancestors()
                .skip(1)
                .take_while(|n| n != &block)
                .any(|n| matches!(n.kind(), SyntaxKind::METHOD_DECL | SyntaxKind::CLASS_BODY))
        {
            return false;
        }
    }
    true
}

pub(super) fn introduce_parameter(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let db = ctx.db;
    let Some(selection) = trimmed_selection(ctx) else {
        return;
    };
    let Some(expr) = syntax::algo::find_node_at_range::<ast::Expr>(&ctx.root, selection) else {
        return;
    };
    if expr.syntax().text_range() != selection {
        return;
    }
    let Some(parent) = expr.syntax().parent() else {
        return;
    };
    // 语句级的调用、赋值左侧不能换成形参
    if parent.kind() == SyntaxKind::EXPR_STMT
        || (parent.kind() == SyntaxKind::ASSIGN_EXPR
            && parent.first_child().as_ref() == Some(expr.syntax()))
    {
        return;
    }
    if expr.syntax().descendants().any(|n| {
        matches!(
            n.kind(),
            SyntaxKind::THIS_EXPR
                | SyntaxKind::SUPER_EXPR
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::METHOD_REF
                | SyntaxKind::CLASS_BODY
                | SyntaxKind::ASSIGN_EXPR
                | SyntaxKind::POSTFIX_EXPR
        )
    }) {
        return;
    }
    // 直接所在的方法（不能在 lambda / 局部类 / 匿名类里面）
    let Some(method_decl) = expr
        .syntax()
        .ancestors()
        .find(|n| {
            matches!(
                n.kind(),
                SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
            )
        })
        .and_then(ast::MethodDecl::cast)
    else {
        return;
    };
    let (Some(param_list), Some(_)) = (method_decl.param_list(), method_decl.body()) else {
        return;
    };
    let Some(method) = ctx.sema.method_of_decl(ctx.file, method_decl.syntax()) else {
        return;
    };
    let Some(data) = class_data(db, method.class) else {
        return;
    };
    let Some(method_data) = data.methods.get(method.idx as usize) else {
        return;
    };
    if !(method_data.flags.is_static() || method_data.flags.visibility() == Visibility::Private) {
        return;
    }
    let params: Vec<ast::Param> = param_list.params().collect();
    if params.iter().any(|p| p.is_varargs()) {
        return;
    }
    // Changing the arity must not collide with an existing overload or redirect
    // the newly rewritten call sites. Avoid guessing among overlapping arities.
    let new_arity = params.len() + 1;
    if data.methods.iter().enumerate().any(|(idx, other)| {
        idx != method.idx as usize
            && !other.is_constructor
            && other.name == method_data.name
            && (other.params.len() == new_arity
                || (other.is_varargs() && other.params.len().saturating_sub(1) <= new_arity))
    }) {
        return;
    }
    if !evaluated_at_entry(ctx, &expr, &method_decl) {
        return;
    }
    let param_decls: Vec<TextRange> = params.iter().map(|p| p.syntax().text_range()).collect();

    // 表达式里的名字
    let mut uses: Vec<Use> = Vec::new();
    for name_ref in expr.syntax().descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = classify_use(ctx, &name_ref, &param_decls) else {
            return;
        };
        uses.push(found);
    }
    // 用到的形参不能在方法里被重新赋值
    let body = method_decl.body().map(|b| b.syntax().clone());
    for used in &uses {
        let Use::Param(index, _) = used else { continue };
        let Some(name) = params[*index].name().map(|n| n.text().to_string()) else {
            return;
        };
        let reassigned = body.iter().flat_map(|b| b.descendants()).any(|n| {
            let target = match n.kind() {
                SyntaxKind::ASSIGN_EXPR => ast::AssignExpr::cast(n).and_then(|a| a.lhs()),
                SyntaxKind::POSTFIX_EXPR | SyntaxKind::UNARY_EXPR => {
                    n.children().find_map(ast::Expr::cast)
                }
                _ => None,
            };
            matches!(target, Some(ast::Expr::NameExpr(e)) if e.name_ref().is_some_and(|r| r.text() == name.as_str()))
        });
        if reassigned {
            return;
        }
    }
    let file_local = uses.iter().any(|u| matches!(u, Use::FileLocal));

    let ty = match ctx.sema.type_of_expr(ctx.file, &expr) {
        Some(ty) if !ty.contains_unknown() && !matches!(ty, Ty::Null | Ty::Void) => ty,
        _ => return,
    };
    let ty_text = if writable(ctx, &ty, method_decl.syntax()) {
        ty.display(db)
    } else {
        ty.display_qualified(db)
    };

    // 新形参的名字不能和方法里声明的名字、当作变量用的名字冲突（方法名、成员名不算）
    let taken: Vec<String> = method_decl
        .syntax()
        .descendants()
        .filter(|n| {
            n.kind() == SyntaxKind::NAME
                || (n.kind() == SyntaxKind::NAME_REF
                    && n.parent()
                        .is_some_and(|p| p.kind() == SyntaxKind::NAME_EXPR))
        })
        .map(|n| n.text().to_string())
        .collect();
    let base = suggest_name(ctx, &expr, &ty);
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("{base}{n}");
        n += 1;
    }

    let expr_range = expr.syntax().text_range();
    let expr_text = expr.syntax().text().to_string();
    let mut edits: Vec<(FileId, TextEdit)> =
        vec![(ctx.file_id, TextEdit::replace(selection, name.as_str()))];
    let Some(decl_edit) = append_to_list(
        param_list.syntax(),
        !params.is_empty(),
        &format!("{ty_text} {name}"),
    ) else {
        return;
    };
    edits.push((ctx.file_id, decl_edit));

    for reference in find_references(db, &Definition::Method(method)) {
        if file_local && reference.file_id != ctx.file_id {
            return;
        }
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            return;
        };
        let root = base_db::parse(db, file).syntax_node();
        let Some(call) = root
            .covering_element(reference.range)
            .ancestors()
            .take(3)
            .find_map(ast::MethodCall::cast)
        else {
            // 方法引用之类的用法：形参个数是隐含的
            return;
        };
        if reference.file_id == ctx.file_id && expr_range.contains_range(call.syntax().text_range())
        {
            return;
        }
        let Some(arg_list) = call.arg_list() else {
            return;
        };
        let args: Vec<ast::Expr> = arg_list.args().collect();
        if args.len() != params.len() {
            return;
        }
        // 调用处的实参：把用到的形参换成对应的实参
        let mut replacements: Vec<(TextRange, String)> = Vec::new();
        for used in &uses {
            let Use::Param(index, range) = used else {
                continue;
            };
            let arg = &args[*index];
            if !is_pure_argument(arg) || !argument_is_stable(ctx, file, arg, &args[*index + 1..]) {
                return;
            }
            let text = arg.syntax().text().to_string();
            let text = if is_atomic(arg) {
                text
            } else {
                format!("({text})")
            };
            replacements.push((*range, text));
        }
        replacements.sort_by_key(|(r, _)| std::cmp::Reverse(r.start()));
        let mut arg_text = expr_text.clone();
        for (range, text) in replacements {
            let start = usize::from(range.start() - expr_range.start());
            let end = usize::from(range.end() - expr_range.start());
            arg_text.replace_range(start..end, &text);
        }
        let Some(edit) = append_to_list(arg_list.syntax(), !args.is_empty(), &arg_text) else {
            return;
        };
        edits.push((reference.file_id, edit));
    }

    out.push(Assist {
        id: "introduce_parameter",
        label: base_db::tr!("引入形参 `{name}`", "Introduce parameter `{name}`"),
        kind: AssistKind::RefactorExtract,
        change: group_edits(edits),
    });
}
