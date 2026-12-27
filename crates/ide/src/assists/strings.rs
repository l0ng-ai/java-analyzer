//! 字符串拼接的改写：
//!
//! - `"a " + x + " b"` → `String.format("a %s b", x)`（整数用 `%d`）；
//! - 只由字符串字面量拼成、带换行的文本 → 文本块（需要 Java 15+）。

use hir::{PrimitiveType, Ty};
use ide_db::TextEdit;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use super::{surround::is_string_typed, Assist, AssistCtx, AssistKind};

/// 光标所在的、最外层的字符串 `+` 拼接。
fn concatenation_at(ctx: &AssistCtx<'_>) -> Option<ast::BinaryExpr> {
    let token = ctx.root.token_at_offset(ctx.range.start()).right_biased()?;
    let mut found: Option<ast::BinaryExpr> = None;
    for node in token.parent_ancestors() {
        match ast::BinaryExpr::cast(node.clone()) {
            Some(binary)
                if binary.op_kind() == Some(SyntaxKind::PLUS)
                    && is_string_typed(ctx, &ast::Expr::BinaryExpr(binary.clone())) =>
            {
                found = Some(binary);
            }
            // 括号、字面量、名字之类的表达式继续往上找；遇到别的就停
            _ if found.is_none()
                && (ast::Expr::can_cast(node.kind()) || node.kind() == SyntaxKind::NAME_REF) => {}
            _ => break,
        }
    }
    found
}

/// 拼接展开成从左到右的操作数。左边是数值加法（`1 + 2 + "a"`）时那一段整体算一个。
fn operands(ctx: &AssistCtx<'_>, concat: &ast::BinaryExpr) -> Option<Vec<ast::Expr>> {
    let mut res = vec![concat.rhs()?];
    let mut lhs = concat.lhs()?;
    loop {
        match &lhs {
            ast::Expr::BinaryExpr(inner)
                if inner.op_kind() == Some(SyntaxKind::PLUS) && is_string_typed(ctx, &lhs) =>
            {
                res.push(inner.rhs()?);
                let next = inner.lhs()?;
                lhs = next;
            }
            _ => {
                res.push(lhs);
                break;
            }
        }
    }
    res.reverse();
    Some(res)
}

fn string_literal(expr: &ast::Expr) -> Option<String> {
    let ast::Expr::Literal(lit) = expr else {
        return None;
    };
    if lit.kind() != Some(SyntaxKind::STRING_LITERAL) {
        return None;
    }
    let text = lit.token()?.text().to_string();
    Some(text.strip_prefix('"')?.strip_suffix('"')?.to_owned())
}

/// Escape percent signs in the actual string value, not just in the source.
/// Normalize octal escapes so adjacent literal segments cannot absorb digits.
/// Unicode escapes are processed before Java tokenization; leave those alone.
fn format_literal(raw: &str) -> Option<String> {
    let mut escaped = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '%' => escaped.push_str("%%"),
            '\\' => {
                let next = chars.next()?;
                match next {
                    'u' => return None,
                    '0'..='7' => {
                        let mut value = next.to_digit(8)?;
                        for _ in 0..if value <= 3 { 2 } else { 1 } {
                            let Some(digit) = chars.peek().and_then(|c| c.to_digit(8)) else {
                                break;
                            };
                            chars.next();
                            value = value * 8 + digit;
                        }
                        if value == u32::from('%') {
                            escaped.push_str("%%");
                        } else {
                            escaped.push_str(&format!("\\{value:03o}"));
                        }
                    }
                    'b' | 't' | 'n' | 'f' | 'r' | 's' | '"' | '\'' | '\\' => {
                        escaped.push('\\');
                        escaped.push(next);
                    }
                    _ => return None,
                }
            }
            other => escaped.push(other),
        }
    }
    Some(escaped)
}

// The constant evaluator may fail on valid constant-variable expressions
// (for example a local reference or a text block). Require positive evidence
// of a runtime operand rather than treating every evaluation failure as such.
// Bound recursion when following final local initializers.
fn definitely_runtime(
    ctx: &AssistCtx<'_>,
    expr: &SyntaxNode,
    depth: u8,
    budget: &mut usize,
) -> bool {
    if depth == 0 || *budget == 0 {
        return false;
    }
    expr.descendants().any(|node| {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match node.kind() {
            SyntaxKind::METHOD_CALL
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::ARRAY_ACCESS
            | SyntaxKind::ARRAY_CREATION_EXPR
            | SyntaxKind::ASSIGN_EXPR
            | SyntaxKind::POSTFIX_EXPR
            | SyntaxKind::THIS_EXPR
            | SyntaxKind::SWITCH_EXPR => return true,
            _ => {}
        }
        let Some(reference) = ast::NameRef::cast(node) else {
            return false;
        };
        match ctx.sema.classify_name_ref(ctx.file, &reference) {
            Some(hir::Definition::Field(field)) => hir::field_certainly_not_constant(ctx.db, field),
            Some(hir::Definition::Local(local)) => {
                let inference = hir::infer(ctx.db, local.body);
                let data = inference.local(local.id);
                match data.kind {
                    hir::LocalKind::Param
                    | hir::LocalKind::LambdaParam
                    | hir::LocalKind::CatchParam
                    | hir::LocalKind::Pattern
                    | hir::LocalKind::Resource
                    | hir::LocalKind::ForeachVar => true,
                    hir::LocalKind::Local => {
                        let Some((file, body)) = hir::body_syntax(ctx.db, local.body) else {
                            return false;
                        };
                        if file != ctx.file {
                            return false;
                        }
                        let Some(declarator) = body
                            .covering_element(inference.local_decl_range(local.id))
                            .parent()
                            .and_then(|node| {
                                node.ancestors().find_map(ast::VariableDeclarator::cast)
                            })
                        else {
                            return false;
                        };
                        let Some(decl) = declarator
                            .syntax()
                            .parent()
                            .and_then(ast::LocalVarDecl::cast)
                        else {
                            return false;
                        };
                        if !decl
                            .modifier_list()
                            .is_some_and(|m| m.keywords().any(|k| k.kind() == SyntaxKind::FINAL_KW))
                        {
                            return true;
                        }
                        declarator.initializer().is_some_and(|init| {
                            definitely_runtime(ctx, init.syntax(), depth - 1, budget)
                        })
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    })
}

pub(super) fn concat_to_format(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(concat) = concatenation_at(ctx) else {
        return;
    };
    let Some(parts) = operands(ctx, &concat) else {
        return;
    };
    let expression = ast::Expr::BinaryExpr(concat.clone());
    let Some(body) = ctx.sema.body_of(ctx.file, expression.syntax()) else {
        return;
    };
    // Formatting is not a constant expression and does not intern its result.
    let mut budget = 4096;
    if !parts.iter().any(|part| {
        let runtime_type = ctx.sema.type_of_expr(ctx.file, part).is_some_and(|ty| {
            !matches!(ty, Ty::Primitive(_) | Ty::Unknown) && !is_string_typed(ctx, part)
        });
        runtime_type || definitely_runtime(ctx, part.syntax(), 12, &mut budget)
    }) || hir::expr_constant(ctx.db, &ctx.sema.infer(body), expression.syntax()).is_some()
    {
        return;
    }
    let scope = ctx.sema.type_scope(ctx.file, expression.syntax());
    // Only the expression's body and accessible class/outer fields can
    // shadow generated names; unrelated top-level types in the same file
    // must not suppress the assist.
    let inference = ctx.sema.infer(body);
    let mut names_java = inference.locals().iter().any(|local| local.name == "java");
    let mut names_string = inference
        .locals()
        .iter()
        .any(|local| local.name == "String");
    let mut containing = ctx.sema.enclosing_class(ctx.file, expression.syntax());
    while let Some(class) = containing {
        let fields = hir::all_fields_matching(
            ctx.db,
            ctx.platform(),
            &hir::this_ty(ctx.db, class),
            |name| name == "java" || name == "String",
        );
        names_java |= fields
            .iter()
            .any(|field| hir::field_data(ctx.db, field.id).is_some_and(|data| data.name == "java"));
        names_string |= fields.iter().any(|field| {
            hir::field_data(ctx.db, field.id).is_some_and(|data| data.name == "String")
        });
        containing = hir::outer_class(ctx.db, class);
    }
    // Qualified Java names must not resolve through a local or inherited "java".
    if names_java || hir::resolve_simple_type(ctx.db, &scope, "java").is_some() {
        return;
    }
    let string = if !names_string
        && matches!(hir::resolve_simple_type(ctx.db, &scope, "String"), Some(hir::TypeNs::Class(found)) if found.binary_name(ctx.db) == "java/lang/String")
    {
        "String"
    } else {
        "java.lang.String"
    };

    let mut format = String::new();
    let mut args: Vec<String> = Vec::new();
    let mut needs_locale = false;
    for part in &parts {
        if let Some(raw) = string_literal(part) {
            let Some(raw) = format_literal(&raw) else {
                return;
            };
            format.push_str(&raw);
            continue;
        }
        let Some(ty) = ctx.sema.type_of_expr(ctx.file, part) else {
            return;
        };
        if ty.is_unknown() {
            return;
        }
        let primitive = match &ty {
            Ty::Primitive(p) => Some(*p),
            other => other.unboxed(ctx.db),
        };
        let integral = matches!(
            primitive,
            Some(
                PrimitiveType::Byte
                    | PrimitiveType::Short
                    | PrimitiveType::Int
                    | PrimitiveType::Long
            )
        );
        needs_locale |= integral;
        format.push_str(if integral { "%d" } else { "%s" });
        let text = match part {
            ast::Expr::ParenExpr(p) => p
                .expr()
                .map(|e| e.syntax().text().to_string())
                .unwrap_or_else(|| part.syntax().text().to_string()),
            _ => part.syntax().text().to_string(),
        };
        // Formatter calls Formattable.formatTo and treats Object[] as the
        // vararg array. Eager object conversion also preserves the ordering
        // of side-effecting toString() calls relative to subsequent operands.
        if primitive.is_none() && !is_string_typed(ctx, part) {
            args.push(format!("{string}.valueOf((java.lang.Object) ({text}))"));
        } else {
            args.push(text);
        }
    }
    // 至少要有一个字面量和一个别的操作数才有意义
    if args.is_empty() || args.len() == parts.len() {
        return;
    }
    // Decimal formatting in the default locale can use non-ASCII digits.
    let locale = if needs_locale {
        "java.util.Locale.ROOT, "
    } else {
        ""
    };
    let replacement = format!("{string}.format({locale}\"{format}\", {})", args.join(", "));
    out.push(ctx.assist(
        "concat_to_format",
        base_db::trs!(
            "把拼接改写成 `String.format()`",
            "Replace concatenation with `String.format()`"
        ),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(concat.syntax().text_range(), replacement)],
    ));
}

/// 字面量原文里的转义：`\n` 变成真正的换行，`\"` 变成引号，其它转义原样保留。
fn text_block_content(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            '"' => out.push('"'),
            digit @ '0'..='7' => {
                // Preserve the end of an octal escape when literal segments
                // are joined, so the following digit cannot extend it.
                let mut value = digit.to_digit(8)?;
                for _ in 0..if value <= 3 { 2 } else { 1 } {
                    let Some(next) = chars.peek().and_then(|ch| ch.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    value = value * 8 + next;
                }
                out.push_str(&format!("\\{value:03o}"));
            }
            'u' => {
                // Unicode escapes are translated *before* text-block
                // indentation and trailing whitespace are stripped. Turn
                // whitespace into escapes interpreted after that stage.
                let mut u_count = 1;
                while chars.peek() == Some(&'u') {
                    chars.next();
                    u_count += 1;
                }
                let digits: String = chars.by_ref().take(4).collect();
                if digits.len() != 4 {
                    return None;
                }
                match u16::from_str_radix(&digits, 16).ok()? {
                    0x20 => out.push_str("\\s"),
                    0x09 => out.push_str("\\t"),
                    0x0c => out.push_str("\\f"),
                    // These code points can change Java tokenization or
                    // escape parity: do not guess when relocating them.
                    0x22 | 0x5c | 0x0a | 0x0d => return None,
                    _ => {
                        out.push('\\');
                        out.extend(std::iter::repeat_n('u', u_count));
                        out.push_str(&digits);
                    }
                }
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Some(out)
}

pub(super) fn concat_to_text_block(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    if ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 15) {
        return;
    }
    // 拼接，或者单个字符串字面量
    let target: ast::Expr = match concatenation_at(ctx) {
        Some(concat) => ast::Expr::BinaryExpr(concat),
        None => {
            let Some(token) = ctx.root.token_at_offset(ctx.range.start()).right_biased() else {
                return;
            };
            if token.kind() != SyntaxKind::STRING_LITERAL {
                return;
            }
            let Some(lit) = token.parent().and_then(ast::Expr::cast) else {
                return;
            };
            lit
        }
    };
    let parts = match &target {
        ast::Expr::BinaryExpr(concat) => match operands(ctx, concat) {
            Some(parts) => parts,
            None => return,
        },
        other => vec![other.clone()],
    };
    let mut content = String::new();
    for part in &parts {
        let Some(raw) = string_literal(part) else {
            return;
        };
        let Some(segment) = text_block_content(&raw) else {
            return;
        };
        content.push_str(&segment);
    }
    let lines: Vec<&str> = content.split('\n').collect();
    // 只有一行（或只有末尾一个换行）时文本块没有好处
    if lines.len() < 2 || (lines.len() == 2 && lines[1].is_empty()) {
        return;
    }
    let ends_with_newline = content.ends_with('\n');
    let body_lines = if ends_with_newline {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };
    // 不以换行结尾时没有单独一行的结束分隔符：所有行都以空白开头的话公共缩进会被吃掉
    if !ends_with_newline
        && body_lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.starts_with([' ', '\t']))
    {
        return;
    }
    let indent = format!(
        "{}    ",
        ctx.indent_at(target.syntax().text_range().start())
    );
    let mut block = String::from("\"\"\"\n");
    let count = body_lines.len();
    for (i, line) in body_lines.iter().enumerate() {
        // 三个连续引号要转义；行尾空白会被去掉，换成 `\s`
        let mut line = line.replace("\"\"\"", "\"\"\\\"");
        if line.ends_with(' ') {
            line.pop();
            line.push_str("\\s");
        }
        let last = i + 1 == count;
        if last && !ends_with_newline && line.ends_with('"') {
            line.pop();
            line.push_str("\\\"");
        }
        if !line.is_empty() {
            block.push_str(&indent);
            block.push_str(&line);
        }
        if !last || ends_with_newline {
            block.push('\n');
        }
    }
    if ends_with_newline {
        block.push_str(&indent);
    }
    block.push_str("\"\"\"");
    out.push(ctx.assist(
        "concat_to_text_block",
        base_db::trs!("改写成文本块", "Replace with text block"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(target.syntax().text_range(), block)],
    ));
}

/// StringBuilder 上和 String 同名、同义的方法：接收者不用转成字符串。
const BUILDER_COMPATIBLE: &[&str] = &[
    "length",
    "charAt",
    "indexOf",
    "lastIndexOf",
    "substring",
    "subSequence",
];

/// 追加的内容：拼接展开成各个操作数，别的表达式整个追加。
fn append_chain(ctx: &AssistCtx<'_>, parts: &[ast::Expr]) -> Option<String> {
    let mut result = String::new();
    for part in parts {
        let ty = ctx.sema.type_of_expr(ctx.file, part)?;
        if ty.is_unknown() || matches!(ty, Ty::Void) {
            return None;
        }
        if matches!(ty, Ty::Primitive(_)) || is_string_typed(ctx, part) {
            result.push_str(&format!(".append({})", part.syntax().text()));
        } else {
            // Java string conversion invokes Object.toString, not the
            // char[]/CharSequence/StringBuffer append overloads. The cast
            // also makes a literal null unambiguous.
            result.push_str(&format!(
                ".append((java.lang.Object) ({}))",
                part.syntax().text()
            ));
        }
    }
    Some(result)
}

/// A builder cannot stand for a nullable initial String: it would either
/// throw during construction or turn an unmodified null into a string.
fn non_null_concat_initializer(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Literal(lit) => matches!(
            lit.kind(),
            Some(SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK)
        ),
        ast::Expr::BinaryExpr(binary) => {
            binary.op_kind() == Some(SyntaxKind::PLUS) && is_string_typed(ctx, expr)
        }
        ast::Expr::NewExpr(_) => is_string_typed(ctx, expr),
        ast::Expr::ParenExpr(paren) => paren
            .expr()
            .is_some_and(|inner| non_null_concat_initializer(ctx, &inner)),
        _ => false,
    }
}

/// Only flatten a multi-part append when the operands cannot throw or
/// run user conversion code after an earlier part has already mutated
/// the builder. Keep the existing fast path for ordinary string/primitive
/// local reads and literals.
fn plain_append_operand(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> bool {
    if !ctx
        .sema
        .type_of_expr(ctx.file, expr)
        .is_some_and(|ty| matches!(ty, Ty::Primitive(_)) || is_string_typed(ctx, expr))
    {
        return false;
    }
    match expr {
        ast::Expr::Literal(_) => true,
        ast::Expr::NameExpr(name) => name.name_ref().is_some_and(|reference| {
            matches!(ctx.sema.classify_name_ref(ctx.file, &reference), Some(hir::Definition::Local(local))
                if !matches!(hir::infer(ctx.db, local.body).local(local.id).kind, hir::LocalKind::LocalClassField))
        }),
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|inner| plain_append_operand(ctx, &inner)),
        _ => false,
    }
}

/// 循环里拼接的字符串变量改成 `StringBuilder`：`s += x` → `s.append(x)`，
/// 其它读取的地方加 `.toString()`。
pub(super) fn concat_loop_to_builder(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    use hir::Definition;
    use ide_db::search::references_in_file;

    let db = ctx.db;
    let diagnostics = ide_diagnostics::string_concat_in_loops(db, ctx.file);
    let Some(diagnostic) = diagnostics
        .iter()
        .find(|d| d.range.contains_inclusive(ctx.range.start()))
    else {
        return;
    };
    let Some(name_ref) =
        syntax::algo::find_node_at_range::<ast::NameRef>(&ctx.root, diagnostic.range)
    else {
        return;
    };
    let Some(def @ Definition::Local(local)) = ctx.sema.classify_name_ref(ctx.file, &name_ref)
    else {
        return;
    };
    let result = hir::infer(db, local.body);
    let data = result.local(local.id);
    let name = data.name.to_string();
    // 声明：`String s = …;`，只有一个变量
    let Some(decl_name) =
        syntax::algo::find_node_at_range::<ast::Name>(&ctx.root, result.local_decl_range(local.id))
    else {
        return;
    };
    let Some(declarator) = decl_name
        .syntax()
        .parent()
        .and_then(ast::VariableDeclarator::cast)
    else {
        return;
    };
    let Some(decl) = declarator
        .syntax()
        .parent()
        .and_then(ast::LocalVarDecl::cast)
    else {
        return;
    };
    let Some(ty) = decl.ty() else { return };
    if ty.syntax().text() != "String" || decl.declarators().count() != 1 {
        return;
    }
    let Some(init) = declarator.initializer() else {
        return;
    };
    if !non_null_concat_initializer(ctx, &init) {
        return;
    }
    // A type named java can hide the qualified Object cast used below.
    let scope = ctx.sema.type_scope(ctx.file, init.syntax());
    if hir::resolve_simple_type(ctx.db, &scope, "java").is_some() {
        return;
    }
    let init_text = match &init {
        ast::Expr::Literal(lit) if lit.syntax().text() == "\"\"" => {
            "new StringBuilder()".to_owned()
        }
        other => format!("new StringBuilder({})", other.syntax().text()),
    };
    let mut edits = vec![
        TextEdit::replace(ty.syntax().text_range(), "StringBuilder"),
        TextEdit::replace(init.syntax().text_range(), init_text),
    ];

    let is_self = |e: &ast::Expr| -> bool {
        matches!(e, ast::Expr::NameExpr(n) if n.name_ref().is_some_and(|r| {
            matches!(ctx.sema.classify_name_ref(ctx.file, &r), Some(d) if d == def)
        }))
    };
    let mut covered: Vec<TextRange> = Vec::new();
    let mut reads: Vec<TextRange> = Vec::new();
    for reference in references_in_file(db, ctx.file, &def, &name) {
        if covered.iter().any(|c| c.contains_range(reference.range)) {
            continue;
        }
        let Some(r) = syntax::algo::find_node_at_range::<ast::NameRef>(&ctx.root, reference.range)
        else {
            return;
        };
        let Some(expr) = r.syntax().parent().and_then(ast::NameExpr::cast) else {
            return;
        };
        let parent = expr.syntax().parent();
        // 写：必须是单独成句的 `s += …` 或 `s = s + …`
        if let Some(assign) = parent.clone().and_then(ast::AssignExpr::cast) {
            if assign.lhs().map(|l| l.syntax().clone()).as_ref() == Some(expr.syntax()) {
                if assign
                    .syntax()
                    .parent()
                    .is_none_or(|p| p.kind() != SyntaxKind::EXPR_STMT)
                {
                    return;
                }
                let Some(rhs) = assign.rhs() else { return };
                let operator = assign.op_token().map(|t| t.kind());
                let parts: Vec<ast::Expr> = match operator {
                    Some(SyntaxKind::PLUS_EQ) => match &rhs {
                        ast::Expr::BinaryExpr(b)
                            if b.op_kind() == Some(SyntaxKind::PLUS)
                                && is_string_typed(ctx, &rhs) =>
                        {
                            match operands(ctx, b) {
                                Some(parts) => parts,
                                None => return,
                            }
                        }
                        other => vec![other.clone()],
                    },
                    Some(SyntaxKind::EQ) => {
                        let ast::Expr::BinaryExpr(b) = &rhs else {
                            return;
                        };
                        let Some(parts) = operands(ctx, b) else {
                            return;
                        };
                        match parts.split_first() {
                            Some((first, rest)) if is_self(first) && !rest.is_empty() => {
                                rest.to_vec()
                            }
                            _ => return,
                        }
                    }
                    _ => return,
                };
                // 追加的内容里不能再用到这个变量（还得转字符串，容易出错）
                if parts.iter().any(|p| {
                    p.syntax()
                        .descendants()
                        .filter_map(ast::NameExpr::cast)
                        .any(|n| is_self(&ast::Expr::NameExpr(n)))
                }) {
                    return;
                }
                let append = if parts.len() == 1
                    || parts.iter().all(|part| plain_append_operand(ctx, part))
                {
                    let Some(append) = append_chain(ctx, &parts) else {
                        return;
                    };
                    append
                } else if operator == Some(SyntaxKind::PLUS_EQ) {
                    // A throwing RHS must not leave a partially appended
                    // value visible to a catch block. Evaluate it first.
                    format!(".append({})", rhs.syntax().text())
                } else {
                    // The original leading String forces string conversion
                    // of every suffix operand. Form the suffix first, then
                    // append once so it is atomic with respect to exceptions.
                    let mut suffix = String::from("\"\"");
                    for part in &parts {
                        suffix.push_str(&format!(" + ({})", part.syntax().text()));
                    }
                    format!(".append({suffix})")
                };
                edits.push(TextEdit::replace(
                    assign.syntax().text_range(),
                    format!("{name}{append}"),
                ));
                covered.push(assign.syntax().text_range());
                continue;
            }
        }
        // 读：StringBuilder 上有同义方法的直接用，其余转成字符串
        let compatible = parent
            .and_then(ast::MethodCall::cast)
            .filter(|call| {
                call.receiver().map(|r| r.syntax().clone()).as_ref() == Some(expr.syntax())
            })
            .and_then(|call| call.name_ref())
            .is_some_and(|n| BUILDER_COMPATIBLE.contains(&n.text().as_str()));
        if !compatible {
            reads.push(expr.syntax().text_range());
        }
    }
    for range in reads {
        if covered.iter().any(|c| c.contains_range(range)) {
            continue;
        }
        edits.push(TextEdit::replace(range, format!("{name}.toString()")));
    }
    edits.sort_by_key(|e| e.range.start());
    out.push(ctx.assist(
        "concat_loop_to_builder",
        base_db::tr!(
            "把 `{name}` 改成 `StringBuilder`",
            "Convert `{name}` to `StringBuilder`"
        ),
        AssistKind::RefactorRewrite,
        edits,
    ));
}
