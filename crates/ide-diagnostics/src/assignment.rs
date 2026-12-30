//! 确定赋值与确定未赋值（JLS §16）。
//!
//! 和 javac 的 AssignAnalyzer 一样，一次走访同时维护所有变量的两个集合：一定已经赋值的和一定还没赋值的。
//! 读取时不在前一个集合里就是“可能尚未初始化”，赋值时不在后一个集合里就是“可能已经赋值”。走不到的地方
//! 两个集合都是全集，所以既不报错，合并时也不影响别的路径。
//!
//! 要跟踪哪些变量只由 [`Vars`] 决定：没有初值的局部变量，没有初值的 `final` 字段，
//! 以及被赋值又被捕获的局部变量和形参（判断是不是 effectively final）。走访从两处开始：
//! - [`check_body`]：一个体。跟踪体里的局部变量，以及体里声明的类（局部类、匿名类和它们的成员类）的字段；
//! - [`check_classes`]：一个成员类的初始化器和构造器。跟踪这个类自己的字段。

use std::sync::Arc;

use hir::{ClassId, FieldId, InferenceResult, LocalId, Resolution};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SmolStr, SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    view::{FileBody, View},
    Diagnostic, DiagnosticCode, Severity,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Local(LocalId),
    Field(FieldId),
}

struct Var {
    /// 记录的组件
    component: bool,
    keys: Vec<Key>,
    name: SmolStr,
    /// 声明处的名字
    range: TextRange,
    is_final: bool,
    /// 字段：（类体的范围，是否静态）
    field: Option<(TextRange, bool)>,
}

/// 一次走访跟踪的变量，按声明的位置排序：第 `n` 个对应集合里的第 `n` 位。
#[derive(Default)]
struct Vars {
    vars: Vec<Var>,
}

/// 一次走访最多跟踪的变量个数；更多时分几次走。
const MAX_VARS: usize = u64::BITS as usize;

/// 走到某处时的状态：两个集合，以及这里能不能走到（JLS §14.22，只用来判断 `finally` 能否正常结束）。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct State {
    assigned: u64,
    unassigned: u64,
    alive: bool,
}

impl State {
    /// 两条路径汇合。
    fn join(self, other: State) -> State {
        State {
            assigned: self.assigned & other.assigned,
            unassigned: self.unassigned & other.unassigned,
            alive: self.alive || other.alive,
        }
    }

    /// `vars` 按走不到处理。
    fn vacuous(self, vars: u64) -> State {
        State {
            assigned: self.assigned | vars,
            unassigned: self.unassigned | vars,
            ..self
        }
    }
}

/// 布尔表达式为真、为假时的状态。
#[derive(Clone, Copy)]
struct Branches {
    when_true: State,
    when_false: State,
    /// 常量表达式的值
    constant: Option<bool>,
}

impl Branches {
    fn both(state: State) -> Branches {
        Branches {
            when_true: state,
            when_false: state,
            constant: None,
        }
    }

    fn join(self, other: Branches) -> Branches {
        Branches {
            when_true: self.when_true.join(other.when_true),
            when_false: self.when_false.join(other.when_false),
            constant: None,
        }
    }

    fn merged(self) -> State {
        self.when_true.join(self.when_false)
    }
}

#[derive(Clone, PartialEq)]
enum Jump {
    Break(Option<SmolStr>),
    Continue(Option<SmolStr>),
    Yield,
    Return(TextRange),
}

/// 还没走到目标的跳转。
#[derive(Clone)]
struct Exit {
    jump: Jump,
    state: Branches,
}

/// 正在走的类。
#[derive(Clone)]
struct Class {
    body: SyntaxNode,
    /// 本类的实例字段
    instance: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    Read,
    /// 静态初始化之后
    Static,
    /// 没有写构造器
    DefaultConstructor,
    /// 构造器正常结束或者 `return`
    Constructor,
}

#[derive(Default)]
struct Found {
    missing: Vec<(usize, TextRange, Missing)>,
    again: Vec<(usize, TextRange)>,
    /// 可能重复赋值的非 `final` 局部变量
    reassigned: u64,
}

impl Found {
    fn len(&self) -> usize {
        self.missing.len() + self.again.len()
    }
}

/// 影响一个循环走访结果的状态：循环的范围、[`Walk`] 的 `state`、`unassigned_in_try`、`scope` 和 `dead`。
type LoopEntry = (TextRange, State, u64, u64, u64);

struct Walk<'a, 'db> {
    view: &'a View<'db>,
    vars: &'a [Var],
    by_key: FxHashMap<Key, usize>,
    /// 正在走的体的推断结果
    result: Arc<InferenceResult>,
    /// 走成员类时，它的各个体
    bodies: FxHashMap<TextRange, &'a FileBody>,
    state: State,
    /// 当前 `try` 里一直没有赋值的变量
    unassigned_in_try: u64,
    /// 能在这里赋值的变量，以及能在这里检查的字段：不含外层方法、外层具名类的
    scope: u64,
    /// `return`、`throw` 之后按走不到处理的变量：lambda 里不含外面的
    dead: u64,
    locals: u64,
    exits: Vec<Exit>,
    class: Option<Class>,
    in_constructor: bool,
    /// 在紧凑构造器里：组件的简单名是形参
    in_compact: bool,
    found: Found,
    /// 走过而没有新错误的循环：走完的 `state`、`unassigned_in_try` 和留给外面的跳转。
    /// 外层循环走第二轮时不再重走，否则嵌套多深就要走 2 的多少次方遍
    loops: FxHashMap<LoopEntry, (State, u64, Vec<Exit>)>,
}

fn has_modifier(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|list| list.has(kind))
}

fn strip_parens(node: &SyntaxNode) -> SyntaxNode {
    let mut node = node.clone();
    while node.kind() == SyntaxKind::PAREN_EXPR {
        match node.children().find(|c| ast::Expr::can_cast(c.kind())) {
            Some(inner) => node = inner,
            None => break,
        }
    }
    node
}

fn is_unqualified_this(expr: &ast::Expr) -> bool {
    matches!(ast::Expr::cast(strip_parens(expr.syntax())), Some(ast::Expr::ThisExpr(this)) if this.qualifier().is_none())
}

impl Vars {
    /// `declaration` 是声明符或者形参。有初值的只在 `captured` 里（用来判断它是不是 effectively final）
    /// 或者直接写在 `switch` 的语句组里时才跟踪。
    fn add_local(
        &mut self,
        declaration: &SyntaxNode,
        result: &InferenceResult,
        captured: &FxHashSet<LocalId>,
    ) {
        let blank = ast::VariableDeclarator::cast(declaration.clone())
            .is_some_and(|d| d.initializer().is_none());
        let decl = declaration.parent();
        // 直接跳到后面的语句组时没有执行初值
        let in_group = decl
            .as_ref()
            .and_then(|decl| decl.parent())
            .is_some_and(|p| p.kind() == SyntaxKind::SWITCH_CASE);
        let Some(name) = declaration.children().find_map(ast::Name::cast) else {
            return;
        };
        let range = name.syntax().text_range();
        let Some(id) = result.local_at_decl(range) else {
            return;
        };
        if !blank && !in_group && !captured.contains(&id) {
            return;
        }
        self.vars.push(Var {
            component: false,
            keys: vec![Key::Local(id)],
            name: name.text(),
            range,
            is_final: blank && decl.is_some_and(|decl| has_modifier(&decl, SyntaxKind::FINAL_KW)),
            field: None,
        });
    }

    /// 类体里没有初值的 `final` 字段，和记录的组件。没有登记成类的匿名类没有 `owner`，字段是体的局部符号。
    fn add_fields(
        &mut self,
        view: &View<'_>,
        result: &InferenceResult,
        body: &SyntaxNode,
        owner: Option<ClassId>,
    ) {
        // 接口字段缺初值由声明的检查报
        if body.parent().is_some_and(|p| {
            matches!(
                p.kind(),
                SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
            )
        }) {
            return;
        }
        // Lombok 生成的构造器会给实例字段赋值
        let statics_only = owner.is_some_and(|class| {
            body.parent()
                .is_some_and(|p| ast::TypeDecl::can_cast(p.kind()))
                && hir::lombok_adds_constructors(view.db, class)
        });
        let is_record = body
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::RECORD_DECL);
        let keys = |name: &ast::Name| -> Vec<Key> {
            let local = result
                .local_at_decl(name.syntax().text_range())
                .map(Key::Local);
            let field = owner.and_then(|class| {
                let data = hir::class_data(view.db, class)?;
                let idx = data.fields.iter().position(|f| f.name == name.text())?;
                Some(Key::Field(FieldId {
                    class,
                    idx: idx as u32,
                }))
            });
            // 紧凑构造器的形参和局部记录的组件是同一个局部符号
            if is_record && field.is_some() {
                return field.into_iter().collect();
            }
            local.into_iter().chain(field).collect()
        };
        let mut add = |name: ast::Name, is_static: bool, component: bool| {
            let keys = keys(&name);
            if !keys.is_empty() {
                self.vars.push(Var {
                    component,
                    keys,
                    name: name.text(),
                    range: name.syntax().text_range(),
                    is_final: true,
                    field: Some((body.text_range(), is_static)),
                });
            }
        };
        if let Some(record) = body.parent().and_then(ast::RecordDecl::cast) {
            let components = ast::TypeDecl::RecordDecl(record).record_components();
            for name in components
                .iter()
                .flat_map(|c| c.params())
                .filter_map(|p| p.name())
            {
                add(name, false, true);
            }
        }
        for field in body.children().filter_map(ast::FieldDecl::cast) {
            let is_static = has_modifier(field.syntax(), SyntaxKind::STATIC_KW);
            if !has_modifier(field.syntax(), SyntaxKind::FINAL_KW) || (statics_only && !is_static) {
                continue;
            }
            for declarator in field.declarators() {
                if declarator.initializer().is_none() {
                    if let Some(name) = declarator.name() {
                        add(name, is_static, false);
                    }
                }
            }
        }
    }

    fn walk(
        self,
        view: &View<'_>,
        result: &Arc<InferenceResult>,
        bodies: &[&FileBody],
        run: impl Fn(&mut Walk<'_, '_>),
        out: &mut Vec<Diagnostic>,
    ) -> FxHashSet<LocalId> {
        let mut locals = FxHashSet::default();
        let mut rest = self.vars;
        rest.sort_by_key(|v| v.range.start());
        while !rest.is_empty() {
            let tail = rest.split_off(rest.len().min(MAX_VARS));
            let all = u64::MAX;
            let mut walk = Walk {
                view,
                by_key: rest
                    .iter()
                    .enumerate()
                    .flat_map(|(i, v)| v.keys.iter().map(move |key| (*key, i)))
                    .collect(),
                vars: &rest,
                result: result.clone(),
                bodies: bodies.iter().map(|b| (b.node.text_range(), *b)).collect(),
                state: State {
                    assigned: 0,
                    unassigned: all,
                    alive: true,
                },
                unassigned_in_try: all,
                scope: all,
                dead: all,
                locals: rest
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.field.is_none())
                    .fold(0, |set, (i, _)| set | 1 << i),
                exits: Vec::new(),
                class: None,
                in_constructor: false,
                in_compact: false,
                found: Found::default(),
                loops: FxHashMap::default(),
            };
            run(&mut walk);
            let Found {
                missing,
                again,
                reassigned,
            } = walk.found;
            locals.extend(
                rest.iter()
                    .enumerate()
                    .filter_map(|(i, v)| match v.keys[..] {
                        [Key::Local(id)] if reassigned & (1 << i) != 0 => Some(id),
                        _ => None,
                    }),
            );
            out.extend(
                missing
                    .iter()
                    .map(|&(i, range, kind)| not_assigned(&rest[i], range, kind)),
            );
            out.extend(
                again
                    .iter()
                    .map(|&(i, range)| assigned_again(&rest[i], range)),
            );
            rest = tail;
        }
        locals
    }
}

impl Walk<'_, '_> {
    /// 声明在 `pos` 之后的变量。
    fn declared_after(&self, pos: TextSize) -> u64 {
        match self.vars.partition_point(|v| v.range.start() < pos) {
            n if n >= MAX_VARS => 0,
            n => u64::MAX << n,
        }
    }

    fn declared_in(&self, range: TextRange) -> u64 {
        let n = self.vars.len();
        let known = if n >= MAX_VARS {
            u64::MAX
        } else {
            (1 << n) - 1
        };
        self.declared_after(range.start()) & !self.declared_after(range.end()) & known
    }

    fn declare(&mut self, name: TextRange) {
        if let Ok(i) = self
            .vars
            .binary_search_by_key(&name.start(), |v| v.range.start())
        {
            self.state.assigned &= !(1 << i);
            self.state.unassigned |= 1 << i;
        }
    }

    /// `X.S = 1`、`other.x = 1`：报的是不能这样赋值，不再报这个字段没有初始化。
    fn qualified_target(&mut self, target: &SyntaxNode) {
        let name = ast::FieldAccess::cast(target.clone()).and_then(|a| a.name_ref());
        let Some(Resolution::Field(field)) =
            name.and_then(|n| self.result.resolution(n.syntax().text_range()).cloned())
        else {
            return;
        };
        if let Some(i) = self.by_key.get(&Key::Field(field)) {
            self.state = self.state.vacuous(1 << i);
        }
    }

    fn declared_with_value(&mut self, node: &SyntaxNode) {
        let Some(name) = node.children().find_map(ast::Name::cast) else {
            return;
        };
        let range = name.syntax().text_range();
        if let Ok(i) = self
            .vars
            .binary_search_by_key(&range.start(), |v| v.range.start())
        {
            self.assign((i, range));
        }
    }

    /// 简单名或者 `this.x` 指的变量。
    fn var(&mut self, expr: &SyntaxNode) -> Option<(usize, TextRange)> {
        let name = match ast::Expr::cast(expr.clone())? {
            ast::Expr::NameExpr(name) => name.name_ref()?,
            ast::Expr::FieldAccess(access)
                if access.receiver().is_some_and(|r| is_unqualified_this(&r)) =>
            {
                access.name_ref()?
            }
            _ => return None,
        };
        let range = name.syntax().text_range();
        let key = match self.result.resolution(range) {
            Some(Resolution::Local(id)) => Key::Local(*id),
            Some(Resolution::Field(field)) => Key::Field(*field),
            Some(_) => return None,
            None => {
                // 没有解析结果的同名引用可能就是它：之后不再对它下结论
                let text = name.text();
                for (i, var) in self.vars.iter().enumerate() {
                    if var.name == text {
                        self.state = self.state.vacuous(1 << i);
                    }
                }
                return None;
            }
        };
        self.by_key
            .get(&key)
            .map(|&i| (i, range))
            .filter(|&(i, _)| {
                !(self.in_compact && expr.kind() == SyntaxKind::NAME_EXPR && self.vars[i].component)
            })
    }

    fn read(&mut self, (i, range): (usize, TextRange), kind: Missing) {
        let bit = 1 << i;
        if (self.scope | self.locals) & bit == 0 || self.state.assigned & bit != 0 {
            return;
        }
        if !self.found.missing.iter().any(|m| m.0 == i && m.1 == range) {
            self.found.missing.push((i, range, kind));
        }
        // 报过一次之后当作已经赋值
        self.state.assigned |= bit;
    }

    /// Do not add a missing-initialization error to a field reference already
    /// rejected by the static-context rules. Check only would-be diagnostics,
    /// and use the same receiver proof as that check so an inherited field of
    /// an anonymous subclass in a static initializer is not mistaken for an
    /// illegal capture of an enclosing instance.
    fn read_expr(&mut self, expr: &SyntaxNode, var: (usize, TextRange)) {
        let (i, range) = var;
        let bit = 1 << i;
        if (self.scope | self.locals) & bit != 0 && self.state.assigned & bit == 0 {
            if let Some((_, is_static)) = self.vars[i].field {
                let forbidden = match expr.kind() {
                    SyntaxKind::NAME_EXPR if !is_static => match self.result.resolution(range) {
                        Some(Resolution::Field(field)) => {
                            crate::typeck::instance_available(
                                self.view.db,
                                &self.view.sema,
                                self.view.file,
                                expr,
                                field.class,
                                false,
                            ) == Some(false)
                        }
                        _ => false,
                    },
                    SyntaxKind::FIELD_ACCESS => {
                        // var() accepts only an unqualified `this` receiver.
                        !crate::typeck::innermost_instance_available(expr)
                    }
                    _ => false,
                };
                if forbidden {
                    return;
                }
            }
        }
        self.read(var, Missing::Read);
    }

    fn assign(&mut self, (i, range): (usize, TextRange)) {
        let bit = 1 << i;
        if self.scope & bit == 0 {
            // 在方法、局部类里给外面的变量赋值：字段由“能不能在这里赋值”的检查报
            // 非 `final` 的由捕获检查在赋值的地方报，变量仍然是 effectively final
            if self.locals & bit != 0 && self.vars[i].is_final {
                self.report_again(i, range);
            }
            return;
        }
        if self.state.unassigned & bit == 0 {
            self.report_again(i, range);
        } else {
            self.state.unassigned &= !bit;
            // 走不到的赋值不算
            if self.state.assigned & bit == 0 {
                self.unassigned_in_try &= !bit;
            }
        }
        self.state.assigned |= bit;
    }

    fn report_again(&mut self, i: usize, range: TextRange) {
        // `x++`：读取已经报过
        if !self.vars[i].is_final {
            self.found.reassigned |= 1 << i;
            return;
        }
        if self.found.missing.iter().any(|m| m.0 == i && m.1 == range) {
            return;
        }
        if !self.found.again.contains(&(i, range)) {
            self.found.again.push((i, range));
        }
    }

    fn mark_dead(&mut self) {
        self.state = self.state.vacuous(self.dead);
        self.state.alive = false;
    }

    fn children(&mut self, node: &SyntaxNode) {
        for child in node.children() {
            self.node(&child);
        }
    }

    fn opt(&mut self, node: Option<&SyntaxNode>) {
        if let Some(node) = node {
            self.node(node);
        }
    }

    /// 按求值顺序走语句、表达式，或者别的节点里的表达式。
    fn node(&mut self, node: &SyntaxNode) {
        match node.kind() {
            SyntaxKind::MODIFIER_LIST
            | SyntaxKind::ANNOTATION
            | SyntaxKind::CLASS_TYPE
            | SyntaxKind::PRIMITIVE_TYPE
            | SyntaxKind::ARRAY_TYPE
            | SyntaxKind::LITERAL => {}
            SyntaxKind::NAME_EXPR => {
                if let Some(var) = self.var(node) {
                    self.read_expr(node, var);
                }
            }
            SyntaxKind::FIELD_ACCESS => {
                if let Some(var) = self.var(node) {
                    self.read_expr(node, var);
                } else if let Some(receiver) =
                    ast::FieldAccess::cast(node.clone()).and_then(|a| a.receiver())
                {
                    self.node(receiver.syntax());
                }
            }
            SyntaxKind::ASSIGN_EXPR => {
                let Some(assign) = ast::AssignExpr::cast(node.clone()) else {
                    return;
                };
                let target = assign.lhs().map(|lhs| strip_parens(lhs.syntax()));
                let plain = assign
                    .op_token()
                    .is_some_and(|op| op.kind() == SyntaxKind::EQ);
                let var = target.as_ref().and_then(|t| self.var(t));
                if let (None, Some(target)) = (var, &target) {
                    self.qualified_target(target);
                }
                match (var, plain) {
                    (Some(_), true) => {}
                    _ => self.opt(target.as_ref()),
                }
                self.opt(assign.rhs().as_ref().map(|e| e.syntax()));
                if let Some(var) = var {
                    self.assign(var);
                }
            }
            SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR => {
                let mut mutates = false;
                let mut bang = false;
                for token in node.children_with_tokens() {
                    mutates |= matches!(
                        token.kind(),
                        SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                    );
                    bang |= token.kind() == SyntaxKind::BANG;
                }
                if bang {
                    self.state = self.condition(node).merged();
                    return;
                }
                self.children(node);
                if mutates {
                    let target = node.children().find(|c| ast::Expr::can_cast(c.kind()));
                    if let Some(var) = target.and_then(|t| self.var(&strip_parens(&t))) {
                        self.assign(var);
                    }
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let op = ast::BinaryExpr::cast(node.clone()).and_then(|b| b.op_kind());
                if matches!(op, Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)) {
                    self.state = self.condition(node).merged();
                } else {
                    self.children(node);
                }
            }
            SyntaxKind::CONDITIONAL_EXPR | SyntaxKind::SWITCH_EXPR => {
                self.state = self.scan_condition(node).merged()
            }
            SyntaxKind::SWITCH_STMT => self.state = self.switch(node).merged(),
            SyntaxKind::LAMBDA_EXPR => self.lambda(node),
            SyntaxKind::CLASS_BODY => self.class(node, false),
            SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
            | SyntaxKind::ANNOTATION_TYPE_DECL => {
                if let Some(body) = node.children().find(|c| c.kind() == SyntaxKind::CLASS_BODY) {
                    self.class(&body, true);
                }
            }
            SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL => {
                self.children(node);
                if self.in_constructor {
                    let is_super = ast::ExplicitConstructorCall::cast(node.clone())
                        .is_some_and(|c| c.is_super());
                    self.constructor_called(is_super, node.text_range());
                }
            }
            SyntaxKind::VARIABLE_DECLARATOR => {
                if let Some(declarator) = ast::VariableDeclarator::cast(node.clone()) {
                    if let Some(name) = declarator.name() {
                        self.declare(name.syntax().text_range());
                    }
                    if let Some(initializer) = declarator.initializer() {
                        self.node(initializer.syntax());
                        self.declared_with_value(node);
                    }
                }
            }
            SyntaxKind::PARAM => {
                if let Some(name) = node.children().find_map(ast::Name::cast) {
                    self.declare(name.syntax().text_range());
                    self.declared_with_value(node);
                }
            }
            SyntaxKind::IF_STMT => {
                let Some(stmt) = ast::IfStmt::cast(node.clone()) else {
                    return;
                };
                let branches = self.opt_condition(stmt.condition());
                self.state = branches.when_true;
                self.opt(stmt.then_branch().as_ref().map(|s| s.syntax()));
                let after_then = std::mem::replace(&mut self.state, branches.when_false);
                self.opt(stmt.else_branch().as_ref().map(|s| s.syntax()));
                self.state = self.state.join(after_then);
            }
            SyntaxKind::WHILE_STMT => {
                let Some(stmt) = ast::WhileStmt::cast(node.clone()) else {
                    return;
                };
                self.repeat(node, node.text_range().start(), |walk| {
                    let branches = walk.opt_condition(stmt.condition());
                    walk.state = branches.when_true;
                    walk.opt(stmt.body().as_ref().map(|s| s.syntax()));
                    walk.resolve(node, true);
                    Some(leave(branches))
                });
            }
            SyntaxKind::DO_WHILE_STMT => {
                let Some(stmt) = ast::DoWhileStmt::cast(node.clone()) else {
                    return;
                };
                self.repeat(node, node.text_range().start(), |walk| {
                    walk.opt(stmt.body().as_ref().map(|s| s.syntax()));
                    walk.resolve(node, true);
                    let branches = walk.opt_condition(stmt.condition());
                    walk.state = branches.when_true;
                    Some(leave(branches))
                });
            }
            SyntaxKind::FOR_STMT => {
                let Some(stmt) = ast::ForStmt::cast(node.clone()) else {
                    return;
                };
                let init = stmt.init();
                self.opt(init.as_ref().map(|s| s.syntax()));
                let start =
                    init.map_or(node.text_range().start(), |i| i.syntax().text_range().end());
                self.repeat(node, start, |walk| {
                    let branches = match stmt.condition() {
                        Some(condition) => walk.condition(condition.syntax()),
                        None => walk.constant(true),
                    };
                    walk.state = branches.when_true;
                    walk.opt(stmt.body().as_ref().map(|s| s.syntax()));
                    walk.resolve(node, true);
                    walk.opt(stmt.update().as_ref().map(|s| s.syntax()));
                    Some(leave(branches))
                });
            }
            SyntaxKind::FOREACH_STMT => {
                let Some(stmt) = ast::ForeachStmt::cast(node.clone()) else {
                    return;
                };
                let body = stmt.body();
                for child in node.children() {
                    if body.as_ref().is_none_or(|b| *b.syntax() != child) {
                        self.node(&child);
                    }
                }
                self.repeat(node, node.text_range().start(), |walk| {
                    walk.opt(body.as_ref().map(|s| s.syntax()));
                    walk.resolve(node, true);
                    None
                });
            }
            SyntaxKind::LABELED_STMT => {
                let Some(stmt) = ast::LabeledStmt::cast(node.clone()) else {
                    return;
                };
                let mark = self.exits.len();
                self.opt(stmt.body().as_ref().map(|s| s.syntax()));
                let label = stmt.label().map(|l| l.text());
                self.resolve_where(
                    mark,
                    |jump| matches!(jump, Jump::Break(Some(l)) if Some(l) == label.as_ref()),
                );
            }
            SyntaxKind::BREAK_STMT => {
                let label = ast::BreakStmt::cast(node.clone())
                    .and_then(|s| s.label())
                    .map(|l| l.text());
                self.jump(Jump::Break(label));
            }
            SyntaxKind::CONTINUE_STMT => {
                let label = ast::ContinueStmt::cast(node.clone())
                    .and_then(|s| s.label())
                    .map(|l| l.text());
                self.jump(Jump::Continue(label));
            }
            SyntaxKind::RETURN_STMT => {
                self.children(node);
                self.jump(Jump::Return(node.text_range()));
            }
            SyntaxKind::THROW_STMT => {
                self.children(node);
                self.mark_dead();
            }
            SyntaxKind::YIELD_STMT => {
                if let Some(value) = node.children().find(|c| ast::Expr::can_cast(c.kind())) {
                    self.yield_value(&value);
                }
            }
            SyntaxKind::ASSERT_STMT => {
                let Some(stmt) = ast::AssertStmt::cast(node.clone()) else {
                    return;
                };
                let entry = self.state;
                let branches = self.opt_condition(stmt.condition());
                self.state = branches.when_false;
                self.opt(stmt.message().as_ref().map(|e| e.syntax()));
                self.state = State {
                    unassigned: entry.unassigned & branches.when_true.unassigned,
                    ..entry
                };
            }
            SyntaxKind::TRY_STMT => self.try_stmt(node),
            _ => self.children(node),
        }
    }

    fn jump(&mut self, jump: Jump) {
        self.exits.push(Exit {
            jump,
            state: Branches::both(self.state),
        });
        self.mark_dead();
    }

    fn yield_value(&mut self, value: &SyntaxNode) {
        let state = self.condition(value);
        self.exits.push(Exit {
            jump: Jump::Yield,
            state,
        });
        self.mark_dead();
    }

    /// `mark` 之后登记的、目标在这里的跳转汇合进当前状态。
    fn resolve_where(&mut self, mark: usize, here: impl Fn(&Jump) -> bool) {
        let mut i = mark;
        while i < self.exits.len() {
            if here(&self.exits[i].jump) {
                let exit = self.exits.remove(i);
                self.state = self.state.join(exit.state.merged());
            } else {
                i += 1;
            }
        }
    }

    /// 目标是循环 `node` 的 `continue` / `break`。嵌套的循环已经取走了自己的，剩下不带标签的都是它的。
    fn resolve(&mut self, node: &SyntaxNode, continues: bool) {
        let mut labels = Vec::new();
        let mut parent = node.parent();
        while let Some(labeled) = parent.and_then(ast::LabeledStmt::cast) {
            labels.extend(labeled.label().map(|l| l.text()));
            parent = labeled.syntax().parent();
        }
        self.resolve_where(0, |jump| match jump {
            Jump::Continue(label) if continues => label.as_ref().is_none_or(|l| labels.contains(l)),
            Jump::Break(None) => !continues,
            _ => false,
        });
    }

    /// 走循环的一轮；`start` 之前声明的局部变量和所有字段，一轮里可能赋过值的，按“上一轮可能赋过值”再走一轮。
    /// `round` 留下回到循环开头时的状态，返回条件为假时的状态；没有条件的（增强 `for`）为 `None`。
    fn repeat(
        &mut self,
        node: &SyntaxNode,
        start: TextSize,
        round: impl Fn(&mut Self) -> Option<State>,
    ) {
        let key = (
            node.text_range(),
            self.state,
            self.unassigned_in_try,
            self.scope,
            self.dead,
        );
        if let Some((state, in_try, exits)) = self.loops.get(&key) {
            self.state = *state;
            self.unassigned_in_try = *in_try;
            self.exits.extend(exits.iter().cloned());
            return;
        }
        let outer = std::mem::take(&mut self.exits);
        let errors = self.found.len();
        let before = !(self.declared_after(start) & self.locals);
        let entry = self.state;
        let skip = round(self);
        let reassigned = entry.unassigned & before & !self.state.unassigned & self.scope;
        if reassigned != 0 && self.found.len() == errors {
            // 第二轮从循环开头的状态开始：一定已赋值的不变少，一定未赋值的去掉这一轮赋过值的
            let state = self.state;
            let first = std::mem::take(&mut self.exits);
            self.state = State {
                assigned: entry.assigned,
                unassigned: entry.unassigned & !reassigned,
                alive: true,
            };
            round(self);
            // 第二轮的跳转带着更少的“一定未赋值”，但要留下第一轮的“一定已赋值”
            let second = std::mem::take(&mut self.exits);
            self.exits = first;
            for (exit, again) in self.exits.iter_mut().zip(second) {
                exit.state.when_true.unassigned &= again.state.when_true.unassigned;
                exit.state.when_false.unassigned &= again.state.when_false.unassigned;
            }
            self.state.assigned = state.assigned;
            self.state.alive = state.alive;
        }
        self.state = skip.unwrap_or(State {
            unassigned: entry.unassigned & self.state.unassigned,
            ..entry
        });
        self.resolve(node, false);
        let inner = std::mem::replace(&mut self.exits, outer);
        if self.found.len() == errors {
            let after = (self.state, self.unassigned_in_try, inner.clone());
            self.loops.insert(key, after);
        }
        self.exits.extend(inner);
    }

    fn opt_condition(&mut self, condition: Option<ast::Expr>) -> Branches {
        match condition {
            Some(condition) => self.condition(condition.syntax()),
            None => Branches::both(self.state),
        }
    }

    fn constant(&self, value: bool) -> Branches {
        let never = self.state.vacuous(self.scope);
        Branches {
            when_true: if value { self.state } else { never },
            when_false: if value { never } else { self.state },
            constant: Some(value),
        }
    }

    /// 作为条件求值的布尔表达式。
    fn condition(&mut self, node: &SyntaxNode) -> Branches {
        match hir::condition_constant(self.view.db, &self.result, node) {
            Ok(value) => self.constant(value),
            // 不知道是不是常量：两条路径都可能走不到，宁可漏报
            Err(hir::NoConstant::Unknown) => Branches::both(self.state.vacuous(u64::MAX)),
            Err(hir::NoConstant::Never) => self.scan_condition(node),
        }
    }

    /// 同 [`Self::condition`]，但不看它自己是不是常量：不作为条件的常量表达式没有“走不到的一边”。
    fn scan_condition(&mut self, node: &SyntaxNode) -> Branches {
        match node.kind() {
            SyntaxKind::PAREN_EXPR => {
                let inner = node.children().find(|c| ast::Expr::can_cast(c.kind()));
                match inner {
                    Some(inner) => self.scan_condition(&inner),
                    None => Branches::both(self.state),
                }
            }
            SyntaxKind::UNARY_EXPR => {
                let unary = ast::UnaryExpr::cast(node.clone());
                let bang = unary
                    .as_ref()
                    .and_then(|u| u.op_token())
                    .is_some_and(|t| t.kind() == SyntaxKind::BANG);
                match unary.and_then(|u| u.operand()).filter(|_| bang) {
                    Some(operand) => {
                        let inner = self.condition(operand.syntax());
                        Branches {
                            when_true: inner.when_false,
                            when_false: inner.when_true,
                            constant: None,
                        }
                    }
                    None if bang => self.incomplete(node),
                    None => self.plain(node),
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let op = ast::BinaryExpr::cast(node.clone()).and_then(|b| b.op_kind());
                match (op, binary_sides(node, op)) {
                    (Some(op @ (SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)), Some(sides)) => {
                        // 左结合的长链用循环走，递归会让很长的条件爆栈
                        let (mut first, last) = sides;
                        let mut rest = vec![last];
                        while let Some((lhs, rhs)) = binary_sides(&first, Some(op)) {
                            rest.push(rhs);
                            first = lhs;
                        }
                        let mut branches = self.condition(&first);
                        for rhs in rest.iter().rev() {
                            let lhs = branches;
                            let and = op == SyntaxKind::AMP_AMP;
                            self.state = if and { lhs.when_true } else { lhs.when_false };
                            let rhs = self.condition(rhs);
                            branches = if and {
                                Branches {
                                    when_true: rhs.when_true,
                                    when_false: lhs.when_false.join(rhs.when_false),
                                    constant: None,
                                }
                            } else {
                                Branches {
                                    when_true: lhs.when_true.join(rhs.when_true),
                                    when_false: rhs.when_false,
                                    constant: None,
                                }
                            };
                        }
                        branches
                    }
                    (Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE), None) => {
                        self.incomplete(node)
                    }
                    _ => self.plain(node),
                }
            }
            SyntaxKind::CONDITIONAL_EXPR => {
                let parts: Vec<SyntaxNode> = node
                    .children()
                    .filter(|c| ast::Expr::can_cast(c.kind()))
                    .collect();
                let [condition, then, otherwise] = parts.as_slice() else {
                    return self.incomplete(node);
                };
                let boolean = self.is_boolean(then) && self.is_boolean(otherwise);
                let branches = self.condition(condition);
                self.state = branches.when_true;
                let then = self.branch_value(then, boolean);
                self.state = branches.when_false;
                self.branch_value(otherwise, boolean).join(then)
            }
            SyntaxKind::SWITCH_EXPR => self.switch(node),
            _ => self.plain(node),
        }
    }

    fn branch_value(&mut self, node: &SyntaxNode, boolean: bool) -> Branches {
        if boolean {
            self.condition(node)
        } else {
            self.plain(node)
        }
    }

    fn plain(&mut self, node: &SyntaxNode) -> Branches {
        self.node(node);
        Branches::both(self.state)
    }

    /// 语法不完整、分不出操作数。
    fn incomplete(&mut self, node: &SyntaxNode) -> Branches {
        self.children(node);
        Branches::both(self.state)
    }

    /// 基本类型的 `boolean`。推断不出来时算是：分开看两条路径只会少报。
    fn is_boolean(&self, node: &SyntaxNode) -> bool {
        self.result.type_of(node.text_range()).is_none_or(|ty| {
            ty.is_unknown() || matches!(ty, hir::Ty::Primitive(hir::PrimitiveType::Boolean))
        })
    }

    /// 选择子的值可以不匹配任何分支的 `switch` 语句：没有 `default`，也不要求穷尽。要求穷尽的有模式、
    /// `case null`，和不是整数、`String`、枚举的选择子。
    fn may_match_nothing(&self, node: &SyntaxNode) -> bool {
        let Some(switch) = ast::SwitchStmt::cast(node.clone()) else {
            return false;
        };
        let labels = node
            .children()
            .filter(|c| c.kind() == SyntaxKind::SWITCH_BLOCK)
            .flat_map(|b| b.children().filter_map(ast::SwitchCase::cast))
            .flat_map(|c| c.syntax().children().filter_map(ast::SwitchLabel::cast));
        for label in labels {
            let default = label
                .syntax()
                .children_with_tokens()
                .any(|t| t.kind() == SyntaxKind::DEFAULT_KW);
            if default
                || label.patterns().next().is_some()
                || label.exprs().any(|e| e.syntax().text() == "null")
            {
                return false;
            }
        }
        let selector = switch.scrutinee().map(|e| strip_parens(e.syntax()));
        let ty = selector.and_then(|e| self.result.type_of(e.text_range()).cloned());
        match ty {
            Some(hir::Ty::Primitive(p)) => !matches!(
                p,
                hir::PrimitiveType::Boolean
                    | hir::PrimitiveType::Long
                    | hir::PrimitiveType::Float
                    | hir::PrimitiveType::Double
            ),
            Some(ty) => ty.as_class().is_some_and(|class| {
                matches!(
                    class.binary_name(self.view.db).as_str(),
                    "java/lang/String"
                        | "java/lang/Integer"
                        | "java/lang/Short"
                        | "java/lang/Byte"
                        | "java/lang/Character"
                ) || hir::class_data(self.view.db, class)
                    .is_some_and(|d| d.kind == hir::ClassKind::Enum)
            }),
            None => false,
        }
    }

    fn switch(&mut self, node: &SyntaxNode) -> Branches {
        let outer = std::mem::take(&mut self.exits);
        let is_expr = node.kind() == SyntaxKind::SWITCH_EXPR;
        let block = node
            .children()
            .find(|c| c.kind() == SyntaxKind::SWITCH_BLOCK);
        for child in node.children().filter(|c| Some(c) != block.as_ref()) {
            self.node(&child);
        }
        let mut entry = self.state;
        let mut arrows: Option<State> = None;
        for case in block
            .iter()
            .flat_map(|b| b.children())
            .filter_map(ast::SwitchCase::cast)
        {
            // 从上一组贯穿下来时，已赋值的比直接匹配进来的多；未赋值的要两条路径都成立
            self.state = State {
                assigned: entry.assigned,
                unassigned: entry.unassigned & self.state.unassigned,
                alive: true,
            };
            let guard = case
                .syntax()
                .children()
                .filter(|c| c.kind() == SyntaxKind::SWITCH_LABEL)
                .flat_map(|l| l.children())
                .find(|c| c.kind() == SyntaxKind::GUARD);
            if let Some(guard) =
                guard.and_then(|g| g.children().find(|c| ast::Expr::can_cast(c.kind())))
            {
                self.state = self.condition(&guard).when_true;
            }
            let arrow = case.is_arrow();
            for child in case
                .syntax()
                .children()
                .filter(|c| c.kind() != SyntaxKind::SWITCH_LABEL)
            {
                let value = match child.kind() {
                    SyntaxKind::EXPR_STMT => {
                        child.children().find(|c| ast::Expr::can_cast(c.kind()))
                    }
                    kind if ast::Expr::can_cast(kind) => Some(child.clone()),
                    _ => None,
                };
                match value.filter(|_| arrow && is_expr) {
                    Some(value) => self.yield_value(&value),
                    None => self.node(&child),
                }
                // 前一组里声明的变量在后一组里也看得见，但是没有赋值
                if child.kind() == SyntaxKind::LOCAL_VAR_DECL {
                    let declared = self.declared_in(child.text_range());
                    entry.assigned &= !declared;
                    entry.unassigned |= declared;
                }
            }
            if arrow {
                let state = self.state;
                arrows = Some(arrows.map_or(state, |a| a.join(state)));
                self.mark_dead();
            }
        }
        let has_cases =
            block.is_some_and(|b| b.children().any(|c| c.kind() == SyntaxKind::SWITCH_CASE));
        if is_expr {
            let mut out: Option<Branches> = None;
            for exit in std::mem::replace(&mut self.exits, outer) {
                if exit.jump == Jump::Yield {
                    out = Some(out.map_or(exit.state, |o| o.join(exit.state)));
                } else {
                    self.exits.push(exit);
                }
            }
            return out.unwrap_or(Branches::both(entry.vacuous(self.dead)));
        }
        if !has_cases || self.may_match_nothing(node) {
            self.state = State {
                assigned: entry.assigned,
                unassigned: entry.unassigned & self.state.unassigned,
                alive: true,
            };
        }
        if let Some(arrows) = arrows {
            self.state = self.state.join(arrows);
        }
        self.resolve(node, false);
        let inner = std::mem::replace(&mut self.exits, outer);
        self.exits.extend(inner);
        Branches::both(self.state)
    }

    fn try_stmt(&mut self, node: &SyntaxNode) {
        let Some(stmt) = ast::TryStmt::cast(node.clone()) else {
            return;
        };
        let outer_unassigned = self.unassigned_in_try;
        let mark = self.exits.len();
        let entry = self.state;
        self.unassigned_in_try = entry.unassigned;
        self.opt(stmt.resource_list().as_ref().map(|r| r.syntax()));
        self.opt(stmt.body().as_ref().map(|b| b.syntax()));
        self.unassigned_in_try &= self.state.unassigned;
        let mut end = self.state;
        let on_throw = State {
            assigned: entry.assigned,
            unassigned: self.unassigned_in_try,
            alive: true,
        };
        for catch in stmt.catch_clauses() {
            self.state = on_throw;
            for param in catch
                .syntax()
                .children()
                .filter(|c| c.kind() == SyntaxKind::PARAM)
            {
                self.node(&param);
            }
            self.opt(catch.body().as_ref().map(|b| b.syntax()));
            end = end.join(self.state);
        }
        if let Some(finally) = stmt.finally_clause().and_then(|f| f.body()) {
            let exits = self.exits.split_off(mark);
            self.state = State {
                unassigned: self.unassigned_in_try,
                ..on_throw
            };
            self.node(finally.syntax());
            if self.state.alive {
                let after = self.state;
                self.state = State {
                    assigned: after.assigned | end.assigned,
                    unassigned: after.unassigned & end.unassigned,
                    alive: end.alive,
                };
                self.exits.extend(exits.into_iter().map(|exit| {
                    // javac 不把 `finally` 里的赋值算进 `boolean` 的 `yield`；这里不分类型，因此重复的不报
                    let unassigned = match exit.jump {
                        Jump::Yield => u64::MAX,
                        _ => after.unassigned,
                    };
                    let pass = |state: State| State {
                        assigned: state.assigned | after.assigned,
                        unassigned: state.unassigned & unassigned,
                        ..state
                    };
                    Exit {
                        state: Branches {
                            when_true: pass(exit.state.when_true),
                            when_false: pass(exit.state.when_false),
                            constant: None,
                        },
                        ..exit
                    }
                }));
            }
        } else {
            self.state = end;
        }
        self.unassigned_in_try &= outer_unassigned & self.state.unassigned;
    }

    /// lambda 体在以后执行：外面此刻一定已赋值的才能读，任何外面的变量都不算一定未赋值。
    fn lambda(&mut self, node: &SyntaxNode) {
        let Some(lambda) = ast::LambdaExpr::cast(node.clone()) else {
            return;
        };
        let (state, in_try, dead) = (self.state, self.unassigned_in_try, self.dead);
        let exits = std::mem::take(&mut self.exits);
        self.dead = self.declared_after(node.text_range().start());
        self.state.unassigned &= !self.scope;
        self.state.alive = true;
        self.opt(lambda.param_list().as_ref().map(|p| p.syntax()));
        self.opt(lambda.body_block().as_ref().map(|b| b.syntax()));
        self.opt(lambda.body_expr().as_ref().map(|e| e.syntax()));
        self.exits = exits;
        self.dead = dead;
        self.unassigned_in_try = in_try;
        self.state = state;
    }

    /// 走一个成员：成员类的每个体有自己的推断结果，体里声明的类沿用外面的。
    fn member(&mut self, node: &SyntaxNode, walk: impl FnOnce(&mut Self)) {
        let Some(body) = self.bodies.get(&node.text_range()) else {
            return walk(self);
        };
        let outer = std::mem::replace(&mut self.result, body.result(self.view));
        walk(self);
        self.result = outer;
    }

    /// 按书写顺序执行类的（静态 / 实例）字段初值和初始化块。
    fn initializers(&mut self, body: &SyntaxNode, is_static: bool) {
        let interface = body.parent().is_some_and(|p| {
            matches!(
                p.kind(),
                SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
            )
        });
        for member in body.children() {
            let nodes: Vec<SyntaxNode> = match member.kind() {
                SyntaxKind::ENUM_CONSTANT if is_static => vec![member],
                SyntaxKind::INITIALIZER_BLOCK
                    if ast::InitializerBlock::cast(member.clone())
                        .is_some_and(|b| b.is_static())
                        == is_static =>
                {
                    vec![member]
                }
                SyntaxKind::FIELD_DECL
                    if (interface || has_modifier(&member, SyntaxKind::STATIC_KW)) == is_static =>
                {
                    member
                        .children()
                        .filter(|c| c.kind() == SyntaxKind::VARIABLE_DECLARATOR)
                        // `@Getter(lazy = true)` 的初值在 getter 里执行
                        .filter(|c| !crate::typeck::lazy_getter(c))
                        .collect()
                }
                _ => continue,
            };
            for node in nodes {
                self.member(&node, |walk| walk.children(&node));
                self.exits.clear();
            }
        }
    }

    /// The compiler treats a definitely failing immediate initializer read as
    /// recovered outside the anonymous creation as well. Only recover enclosing
    /// blank-final fields that are still definitely unassigned (a read, not an
    /// assignment, changed the assigned bit). A conditional read or a deferred
    /// lambda/method body cannot establish this fact at the creation's exit.
    fn anonymous_outer_read_recovery(&self, body: &SyntaxNode, entry: State, scope: u64) -> u64 {
        let range = body.text_range();
        let candidates = self.state.assigned
            & self.state.unassigned
            & !entry.assigned
            & entry.unassigned
            & scope
            & !self.locals;
        if candidates == 0 || !self.state.alive {
            return 0;
        }
        let immediate = |read: TextRange| {
            let node = match body.covering_element(read) {
                syntax::NodeOrToken::Node(node) => Some(node),
                syntax::NodeOrToken::Token(token) => token.parent(),
            };
            node.is_some_and(|node| {
                node.ancestors()
                    .take_while(|ancestor| ancestor != body)
                    .all(|ancestor| {
                        !matches!(
                            ancestor.kind(),
                            SyntaxKind::LAMBDA_EXPR
                                | SyntaxKind::METHOD_DECL
                                | SyntaxKind::CONSTRUCTOR_DECL
                        ) && !ast::TypeDecl::can_cast(ancestor.kind())
                    })
            })
        };
        let mut recovered = self
            .found
            .missing
            .iter()
            .filter(|&&(i, read, kind)| {
                candidates & (1 << i) != 0
                    && kind == Missing::Read
                    && range.contains_range(read)
                    && self.vars[i]
                        .field
                        .is_some_and(|(owner, _)| owner != range && owner.contains_range(range))
                    && immediate(read)
            })
            .fold(0, |recovered, &(i, _, _)| recovered | (1 << i));
        // A qualified illegal assignment is treated as vacuous by this walker:
        // both assigned and unassigned become set. Unknown same-named references
        // can do the same. Do not propagate either kind of recovery, even when
        // a different path contained an actual read. Scan only diagnosed bodies.
        if recovered == 0 {
            return 0;
        }
        for node in body.descendants() {
            let target = match node.kind() {
                SyntaxKind::ASSIGN_EXPR => {
                    ast::AssignExpr::cast(node.clone()).and_then(|assign| assign.lhs())
                }
                SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR
                    if node.children_with_tokens().any(|token| {
                        matches!(
                            token.kind(),
                            SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                        )
                    }) =>
                {
                    node.children().find_map(ast::Expr::cast)
                }
                _ => None,
            };
            let name = target
                .and_then(|target| ast::Expr::cast(strip_parens(target.syntax())))
                .and_then(|expr| match expr {
                    ast::Expr::NameExpr(name) => name.name_ref(),
                    ast::Expr::FieldAccess(access) => access.name_ref(),
                    _ => None,
                })
                .or_else(|| {
                    ast::NameRef::cast(node)
                        .filter(|name| self.result.resolution(name.syntax().text_range()).is_none())
                });
            let Some(name) = name else {
                continue;
            };
            let key = match self.result.resolution(name.syntax().text_range()) {
                Some(Resolution::Field(field)) => Some(Key::Field(*field)),
                Some(Resolution::Local(local)) => Some(Key::Local(*local)),
                Some(_) => continue,
                None => None,
            };
            match key {
                Some(key) => {
                    if let Some(&i) = self.by_key.get(&key) {
                        recovered &= !(1 << i);
                    }
                }
                None => {
                    let text = name.text();
                    for (i, var) in self.vars.iter().enumerate() {
                        if var.name == text {
                            recovered &= !(1 << i);
                        }
                    }
                }
            }
            if recovered == 0 {
                break;
            }
        }
        recovered
    }

    fn class(&mut self, body: &SyntaxNode, named: bool) {
        let range = body.text_range();
        // 记录的组件声明在类体前面
        let start = match body.parent() {
            Some(decl) if named => decl.text_range().start(),
            _ => range.start(),
        };
        let inside = self.declared_in(TextRange::new(start, range.end()));
        // 具名类里检查不到外层的字段
        if inside == 0 && self.locals == 0 && (named || self.scope & !self.locals == 0) {
            return;
        }
        let fields = |walk: &Self, is_static: bool| {
            walk.vars
                .iter()
                .enumerate()
                .filter(|(_, v)| v.field == Some((range, is_static)))
                .fold(0u64, |set, (i, _)| set | 1 << i)
        };
        let (statics, instance) = (fields(self, true), fields(self, false));
        let exits = std::mem::take(&mut self.exits);
        let outer_class = self.class.replace(Class {
            body: body.clone(),
            instance,
        });
        let (scope, in_constructor, dead) = (self.scope, self.in_constructor, self.dead);
        if named {
            self.scope = inside;
        }
        self.in_constructor = false;
        let outer = self.state;
        self.state.alive = true;
        self.state.assigned &= !(statics | instance);
        self.state.unassigned |= statics | instance;
        // 执行静态初始化时还没有实例字段：枚举常量的类体可以读它们
        let in_class = self.scope;
        self.scope &= !instance;
        self.initializers(body, true);
        self.scope = in_class;
        self.check(statics, |var| var.range, Missing::Static);
        // 成员类之后给静态字段赋值由“能不能在这里赋值”的检查报；那项检查不看体里声明的类
        if !self.bodies.is_empty() {
            self.scope &= !statics;
        }
        // 静态初始化不能正常结束时也一样
        self.state.alive = true;
        self.state.assigned &= !instance;
        self.state.unassigned |= instance;

        let mut has_constructor = false;
        for member in body.children() {
            // 匿名类没有构造器，解析出来的是缺返回类型的方法
            let Some(constructor) = ast::ConstructorDecl::cast(member.clone()).filter(|_| named)
            else {
                continue;
            };
            has_constructor = true;
            let Some(block) = constructor.body() else {
                continue;
            };
            self.member(&member, |walk| walk.constructor(&constructor, &block));
        }
        // 记录的规范构造器会给组件赋值
        let is_record = body
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::RECORD_DECL);
        let mut recovered_outer_reads = 0;
        if !has_constructor && !is_record {
            let state = self.state;
            self.in_constructor = true;
            self.constructor_called(true, range);
            if !named {
                recovered_outer_reads = self.anonymous_outer_read_recovery(body, outer, scope);
            }
            self.check(instance, |var| var.range, Missing::DefaultConstructor);
            self.in_constructor = false;
            self.state = state;
        }
        for member in body.children() {
            if let Some(method) = ast::MethodDecl::cast(member.clone()) {
                let Some(block) = method.body() else { continue };
                if self.locals == 0 && self.declared_in(member.text_range()) == 0 {
                    continue;
                }
                let (state, scope, dead) = (self.state, self.scope, self.dead);
                self.scope = self.declared_after(member.text_range().start())
                    & !self.declared_after(member.text_range().end());
                self.dead = u64::MAX;
                self.opt(method.param_list().as_ref().map(|p| p.syntax()));
                self.node(block.syntax());
                self.exits.clear();
                (self.state, self.scope, self.dead) = (state, scope, dead);
            }
        }
        for member in body
            .children()
            .filter(|c| ast::TypeDecl::can_cast(c.kind()))
        {
            let state = self.state;
            self.node(&member);
            self.state = state;
        }
        (self.scope, self.in_constructor, self.dead) = (scope, in_constructor, dead);
        // Class bodies cannot assign enclosing variables. Carry out only the
        // verified anonymous-initializer read recovery, not assignments, dead
        // paths or the flow state of deferred bodies.
        self.state = outer;
        self.state.assigned |= recovered_outer_reads;
        self.class = outer_class;
        self.exits = exits;
    }

    fn check(&mut self, vars: u64, at: impl Fn(&Var) -> TextRange, kind: Missing) {
        for i in 0..self.vars.len() {
            if vars & (1 << i) != 0 {
                let range = at(&self.vars[i]);
                self.read((i, range), kind);
            }
        }
    }

    fn constructor(&mut self, constructor: &ast::ConstructorDecl, block: &ast::Block) {
        let Some(class) = self.class.clone() else {
            return;
        };
        let params = constructor.param_list();
        let params = params.as_ref();
        let (state, dead) = (self.state, self.dead);
        self.in_constructor = true;
        let outer_compact = std::mem::replace(&mut self.in_compact, params.is_none());
        self.dead = u64::MAX;
        self.opt(params.map(|p| p.syntax()));
        let explicit = block.statements().any(|s| matches!(&s, ast::Stmt::ExprStmt(e) if matches!(e.expr(), Some(ast::Expr::ExplicitConstructorCall(_)))));
        if !explicit {
            self.constructor_called(true, block.syntax().text_range());
        }
        self.node(block.syntax());
        // 紧凑构造器结束时给剩下的组件赋值；记录里别的不合规范的构造器另有检查
        let is_record = class
            .body
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::RECORD_DECL);
        if params.is_some()
            && (!is_record || crate::typeck::is_valid_canonical_constructor(self.view, constructor))
        {
            let end = block
                .r_curly_token()
                .map_or_else(|| block.syntax().text_range(), |t| t.text_range());
            self.check(class.instance, |_| end, Missing::Constructor);
            for exit in std::mem::take(&mut self.exits) {
                if let Jump::Return(range) = exit.jump {
                    self.state = exit.state.merged();
                    self.check(class.instance, |_| range, Missing::Constructor);
                }
            }
        }
        self.exits.clear();
        self.in_constructor = false;
        self.in_compact = outer_compact;
        (self.state, self.dead) = (state, dead);
    }

    /// `super(...)` 返回之后执行实例初始化；`this(...)` 返回之后所有实例字段都赋过值了。
    fn constructor_called(&mut self, is_super: bool, range: TextRange) {
        let Some(class) = self.class.clone() else {
            return;
        };
        if is_super {
            let exits = std::mem::take(&mut self.exits);
            // 初始化块里写错位置的 `super()` 不再执行一遍初始化块
            let in_constructor = std::mem::replace(&mut self.in_constructor, false);
            self.initializers(&class.body, false);
            self.in_constructor = in_constructor;
            self.exits = exits;
        } else {
            for i in 0..self.vars.len() {
                if class.instance & (1 << i) != 0 {
                    self.assign((i, range));
                }
            }
        }
    }
}

/// 运算符是 `op` 的二元表达式的两个操作数。
fn binary_sides(node: &SyntaxNode, op: Option<SyntaxKind>) -> Option<(SyntaxNode, SyntaxNode)> {
    let binary = ast::BinaryExpr::cast(node.clone()).filter(|b| b.op_kind() == op)?;
    Some((
        binary.lhs()?.syntax().clone(),
        binary.rhs()?.syntax().clone(),
    ))
}

/// 条件为假时离开循环：条件恒为真的循环只能经 `break` 离开。
fn leave(branches: Branches) -> State {
    let mut state = branches.when_false;
    state.alive &= branches.constant != Some(true);
    state
}

fn not_assigned(var: &Var, range: TextRange, kind: Missing) -> Diagnostic {
    let name = &var.name;
    let (code, message) = match kind {
        Missing::Constructor if var.component => (
            DiagnosticCode::UninitializedFinalField,
            base_db::tr!(
                "变量 `{name}` 可能尚未初始化",
                "Variable `{name}` might not have been initialized"
            ),
        ),
        Missing::Read => (
            DiagnosticCode::UninitializedVariable,
            base_db::tr!(
                "变量 `{name}` 可能尚未初始化",
                "Variable `{name}` might not have been initialized"
            ),
        ),
        Missing::Static => (
            DiagnosticCode::UninitializedFinalField,
            base_db::tr!(
                "静态 final 字段 `{name}` 可能尚未初始化：静态初始化块里没有给它赋值",
                "Variable `{name}` might not have been initialized: no static initializer assigns it"
            ),
        ),
        Missing::DefaultConstructor => (
            DiagnosticCode::UninitializedFinalField,
            base_db::tr!(
                "final 字段 `{name}` 没有在默认构造器里初始化",
                "Variable `{name}` not initialized in the default constructor"
            ),
        ),
        Missing::Constructor => (
            DiagnosticCode::UninitializedFinalField,
            base_db::tr!(
                "final 字段 `{name}` 可能尚未初始化：构造器没有在所有路径上给它赋值",
                "Variable `{name}` might not have been initialized: the constructor does not assign it on every path"
            ),
        ),
    };
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code,
        unused: false,
    }
}

fn assigned_again(var: &Var, range: TextRange) -> Diagnostic {
    let name = &var.name;
    Diagnostic {
        range,
        message: if var.field.is_some() {
            base_db::tr!(
                "final 字段 `{name}` 可能已经被赋值",
                "Variable `{name}` might already have been assigned"
            )
        } else {
            base_db::tr!(
                "变量 `{name}` 可能已经被赋值",
                "Variable `{name}` might already have been assigned"
            )
        },
        severity: Severity::Error,
        code: DiagnosticCode::AssignToFinal,
        unused: false,
    }
}

/// 作为 try 的资源引用的变量名。
pub(crate) fn is_resource_name(name: &SyntaxNode) -> bool {
    name.parent()
        .filter(|p| p.kind() == SyntaxKind::NAME_EXPR)
        .and_then(|p| p.parent())
        .is_some_and(|p| p.kind() == SyntaxKind::RESOURCE)
}

/// 体里被赋值，又在声明外面的 lambda、内部类、guard 里或者作为 try 的资源引用的局部变量。
fn captured_and_assigned(body: &SyntaxNode, result: &InferenceResult) -> FxHashSet<LocalId> {
    let local = |name: &SyntaxNode| match result.resolution(name.text_range()) {
        Some(Resolution::Local(id)) => Some(*id),
        _ => None,
    };
    let mut captured = FxHashSet::default();
    // 所在的各层 lambda、类体、guard。声明在最里面一层之外就是捕获
    let mut regions: Vec<TextRange> = Vec::new();
    for node in body.descendants().skip(1) {
        let range = node.text_range();
        while regions.last().is_some_and(|r| r.end() <= range.start()) {
            regions.pop();
        }
        if matches!(
            node.kind(),
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::GUARD
        ) {
            regions.push(range);
        } else if node.kind() == SyntaxKind::NAME_REF {
            let resource = is_resource_name(&node);
            if regions.is_empty() && !resource {
                continue;
            }
            captured.extend(local(&node).filter(|&id| {
                let decl = result.local(id).decl_range;
                resource || regions.last().is_some_and(|r| !r.contains_range(decl))
            }));
        }
    }
    if captured.is_empty() {
        return captured;
    }
    let assigned: FxHashSet<LocalId> = crate::typeck::assignment_targets(body)
        .iter()
        .filter_map(|target| {
            local(
                &target
                    .children()
                    .find(|c| c.kind() == SyntaxKind::NAME_REF)?,
            )
        })
        .collect();
    captured.retain(|id| assigned.contains(id));
    captured
}

/// 检查一个体里的局部变量，和体里声明的类的字段。返回可能重复赋值、因此不是 effectively final 的局部变量
/// （只看被赋值又被捕获的）。
pub(crate) fn check_body(
    view: &View<'_>,
    body: &FileBody,
    out: &mut Vec<Diagnostic>,
) -> FxHashSet<LocalId> {
    let result = body.result(view);
    let captured = captured_and_assigned(&body.node, &result);
    let mut vars = Vars::default();
    for node in body.node.descendants().skip(1) {
        match node.kind() {
            SyntaxKind::LOCAL_VAR_DECL => {
                for declarator in node
                    .children()
                    .filter(|c| c.kind() == SyntaxKind::VARIABLE_DECLARATOR)
                {
                    vars.add_local(&declarator, &result, &captured);
                }
            }
            SyntaxKind::PARAM if !captured.is_empty() => vars.add_local(&node, &result, &captured),
            SyntaxKind::CLASS_BODY => {
                let owner = match node.parent().and_then(ast::TypeDecl::cast) {
                    Some(decl) => view.sema.local_class_of_decl(view.file, &decl),
                    None => view.sema.anonymous_class_of_body(view.file, &node),
                };
                vars.add_fields(view, &result, &node, owner);
            }
            _ => {}
        }
    }
    vars.walk(view, &result, &[], |walk| walk.children(&body.node), out)
}

/// 检查各个成员类的字段。`view` 是整个文件。
pub(crate) fn check_classes(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for decl in view.nodes().filter_map(ast::TypeDecl::cast) {
        let (Some(class), Some(body)) = (view.sema.class_of_decl(view.file, &decl), decl.body())
        else {
            continue;
        };
        // 字段在各个体里引用时都已经登记，不需要体的推断结果
        let result = Arc::new(InferenceResult::default());
        let mut vars = Vars::default();
        vars.add_fields(view, &result, body.syntax(), Some(class));
        if vars.vars.is_empty() {
            continue;
        }
        let bodies: Vec<&FileBody> = view.bodies_in(body.syntax().text_range()).collect();
        vars.walk(
            view,
            &result,
            &bodies,
            |walk| walk.class(body.syntax(), true),
            out,
        );
    }
}
