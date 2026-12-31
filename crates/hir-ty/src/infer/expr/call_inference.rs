//! The inference of one invocation as a whole (JLS 18.5.2).
//!
//! The outermost generic call, the generic calls nested in its arguments and the lambdas and method
//! references among them share one set of bounds, which is solved once. Then the solved types are
//! written back to the calls, lambda parameters and expressions it covers.
//!
//! [`bounds`] is reduction, incorporation and resolution, [`poly_args`] turns arguments into
//! constraints, and [`applicability`] uses both to choose a method.

use hir_def::{GenericOwner, MethodId};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use self::{bounds::*, poly_args::*};
use super::{is_diamond_new_expr, own_return_values, unparen_lambda, InferCtx};
use crate::{
    lower::{method_sig_from, this_ty},
    members::MethodCandidate,
    method_resolution::Call,
    ty::{Subst, Ty, Wildcard},
};

mod applicability;
mod bounds;
mod poly_args;

pub(crate) use bounds::projected;

/// The solved type arguments of a call.
pub(crate) struct Solved {
    bindings: Subst,
    /// It needed an unchecked conversion: its return type is erased.
    erased: bool,
}

/// The calls that were inferred together, by the ranges of their argument lists.
type Solutions = FxHashMap<TextRange, Solved>;

/// What became of the inference of a call.
#[derive(Default)]
struct Outcome {
    /// `None` when the bounds have no solution.
    solutions: Option<Solutions>,
    /// Something it was given is not known for certain.
    doubt: bool,
    /// There is no solution, and nothing it was given is uncertain.
    refuted: bool,
    /// It needed an unchecked conversion: the return type is erased (JLS 15.12.2.6).
    unchecked: bool,
    /// Only a call without a target looks at this one.
    unchecked_nested: bool,
    /// Nested calls whose method is not known: they are inferred on their own.
    skipped: Vec<ast::Expr>,
    failure: Option<(TextRange, Ty, Ty)>,
    misfit: Option<(ast::Expr, Ty)>,
}

/// The call is inferred as a part of an outer call: an argument, or the result of a lambda argument.
fn is_nested(call: &SyntaxNode) -> bool {
    for node in call.ancestors().skip(1) {
        match node.kind() {
            SyntaxKind::PAREN_EXPR | SyntaxKind::LAMBDA_EXPR => {}
            SyntaxKind::CONDITIONAL_EXPR | SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_BLOCK => {}
            SyntaxKind::EXPR_STMT
                if node
                    .parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::SWITCH_CASE) => {}
            SyntaxKind::SWITCH_CASE
                if node
                    .children_with_tokens()
                    .any(|t| t.kind() == SyntaxKind::ARROW) => {}
            SyntaxKind::YIELD_STMT => {
                let owner = node.ancestors().find(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::SWITCH_EXPR | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                    )
                });
                return owner.is_some_and(|n| n.kind() == SyntaxKind::SWITCH_EXPR && is_nested(&n));
            }
            SyntaxKind::ARG_LIST => return true,
            SyntaxKind::RETURN_STMT => {
                let Some(owner) = node.ancestors().find(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::LAMBDA_EXPR
                            | SyntaxKind::METHOD_DECL
                            | SyntaxKind::CONSTRUCTOR_DECL
                            | SyntaxKind::INITIALIZER_BLOCK
                            | SyntaxKind::CLASS_BODY
                    )
                }) else {
                    return false;
                };
                return owner.kind() == SyntaxKind::LAMBDA_EXPR && is_nested(&owner);
            }
            _ => return false,
        }
    }
    false
}

/// `T` of `T[][]`; a type that is no array itself.
fn innermost(mut ty: &Ty) -> &Ty {
    while let Ty::Array(element) = ty {
        ty = element;
    }
    ty
}

/// The result expressions of a switch expression.
fn switch_values(switch: &ast::SwitchExpr) -> Vec<ast::Expr> {
    let mut values = Vec::new();
    let Some(block) = switch.block() else {
        return values;
    };
    let mut walk = block.syntax().preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(node) = event else {
            continue;
        };
        match node.kind() {
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::SWITCH_EXPR => {
                walk.skip_subtree()
            }
            SyntaxKind::YIELD_STMT => {
                values.extend(node.children().find_map(ast::Expr::cast));
                walk.skip_subtree();
            }
            SyntaxKind::SWITCH_CASE => {
                let arrow = node
                    .children_with_tokens()
                    .any(|t| t.kind() == SyntaxKind::ARROW);
                if arrow {
                    for child in node.children() {
                        let expr = ast::Expr::cast(child.clone())
                            .or_else(|| ast::ExprStmt::cast(child).and_then(|e| e.expr()));
                        values.extend(expr);
                    }
                }
            }
            _ => {}
        }
    }
    values
}

/// Whether the value can be an instance of an anonymous class, also through a lambda or a call.
fn gives_anonymous(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::NewExpr(n) => {
            n.body().is_some()
                || is_diamond_new_expr(expr)
                    && n.arg_list()
                        .is_some_and(|l| l.args().any(|a| gives_anonymous(&a)))
        }
        ast::Expr::ParenExpr(p) => p.expr().is_some_and(|e| gives_anonymous(&e)),
        ast::Expr::ConditionalExpr(c) => [c.then_expr(), c.else_expr()]
            .into_iter()
            .flatten()
            .any(|e| gives_anonymous(&e)),
        ast::Expr::LambdaExpr(l) => lambda_values(l).iter().any(gives_anonymous),
        ast::Expr::MethodCall(c) => c
            .arg_list()
            .is_some_and(|l| l.args().any(|a| gives_anonymous(&a))),
        _ => false,
    }
}

fn lambda_values(lambda: &ast::LambdaExpr) -> Vec<ast::Expr> {
    match lambda.body_block() {
        Some(block) => own_return_values(&block),
        None => lambda.body_expr().into_iter().collect(),
    }
}

pub(crate) type Pending = FxHashMap<TextRange, (Call, Vec<ast::Expr>)>;

/// The names in scope where an argument stands.
pub(crate) type Scopes = Vec<crate::infer::Scope>;

/// What the body of a lambda gave when it was last inferred. A nested call looks at the same body again with
/// the same parameter types.
pub(crate) struct LambdaMemo {
    scopes: Scopes,
    this: Option<Ty>,
    params: Vec<Ty>,
    diagnostics: Vec<crate::infer::InferDiagnostic>,
}

/// What the receiver of a method reference gave when it was last inferred.
pub(crate) struct ReceiverMemo {
    pub(super) scopes: Scopes,
    pub(super) this: Option<Ty>,
    pub(super) ty: Ty,
    pub(super) diagnostics: Vec<crate::infer::InferDiagnostic>,
}

fn in_cast(list: &SyntaxNode) -> bool {
    list.ancestors()
        .skip(2)
        .find(|n| n.kind() != SyntaxKind::PAREN_EXPR)
        .is_some_and(|n| n.kind() == SyntaxKind::CAST_EXPR)
}

impl InferCtx<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_call(
        &mut self,
        candidates: Vec<MethodCandidate>,
        arg_list: &ast::ArgList,
        explicit_type_args: &[Ty],
        extra_owners: &[GenericOwner],
        key: Option<TextRange>,
        target_ty: Option<&Ty>,
    ) -> Option<Call> {
        let range = arg_list.syntax().text_range();
        let nested = self.recovered != Some(range)
            && arg_list.syntax().parent().is_some_and(|p| is_nested(&p));
        let saved = (
            self.report_inapplicable.clone(),
            self.report_argument_mismatch.clone(),
            self.accessible_ctors.clone(),
            self.call_receiver.clone(),
        );
        let n = self.result.diagnostics.len();
        let Some(mut call) =
            self.finish_call_inner(candidates, arg_list, explicit_type_args, extra_owners, key)
        else {
            for arg in arg_list.args() {
                self.recover(&arg);
            }
            return None;
        };
        // only a poly expression waits for the call around it; any other argument stands alone (JLS 15.12)
        let nested = nested && self.is_poly(&call, range, explicit_type_args, extra_owners);
        let args: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        for arg in &args {
            if matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
                || super::is_diamond_anonymous(arg)
            {
                self.lambda_scopes
                    .insert(arg.syntax().text_range(), self.scopes.clone());
            }
        }
        self.expand_varargs(&mut call, &args);
        self.pending.insert(range, (call.clone(), args.clone()));
        let before = self.result.diagnostics.len();
        // what a constructor makes does not depend on its own type parameters
        let aim =
            target_ty.filter(|_| !nested && !(call.sig.ret == Ty::Void && extra_owners.is_empty()));
        self.call_receiver = saved.3.clone();
        let mut outcome = self.solve_whole_call(
            &call,
            arg_list,
            explicit_type_args,
            extra_owners,
            aim,
            nested,
        );
        let mut untargeted = None;
        let misses = outcome.refuted;
        let mut erased = false;
        if outcome.solutions.is_none() && !nested && aim.is_some() {
            // the arguments fit but the result does not: the type without the target is reported against it
            self.call_receiver = saved.3.clone();
            let with_target = std::mem::take(&mut outcome);
            outcome = self.solve_whole_call(
                &call,
                arg_list,
                explicit_type_args,
                extra_owners,
                None,
                false,
            );
            untargeted = with_target.failure;
            outcome.misfit = with_target.misfit.or(outcome.misfit);
        }
        if outcome.solutions.is_some()
            && !nested
            && (outcome.unchecked || aim.is_none() && outcome.unchecked_nested)
        {
            // javac looks into such a lambda before it looks at the target, and after an unchecked
            // conversion it takes the erasure of the return type (JLS 15.12.2.6)
            untargeted = None;
            erased = true;
        }
        self.result.diagnostics.truncate(before);
        let Some(solutions) = outcome.solutions else {
            if nested {
                return Some(call);
            }
            for (idx, arg) in args.iter().enumerate() {
                if matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                    let target = call.param_ty(idx);
                    let ty = self.infer_expr(arg, Some(&target).filter(|t| !t.contains_unknown()));
                    self.record_arg_ty(arg, ty);
                    if let ast::Expr::MethodRef(method_ref) = arg {
                        if call.sig.n_type_params != 0
                            && !call.varargs_expanded
                            && self.callee_is_known(range, args.len(), saved.0.is_some())
                            && self.candidate_subst_certain(&saved.3, call.method)
                        {
                            self.check_fixed_method_ref_receiver(
                                method_ref,
                                &call.formal_param_ty(idx),
                                &saved.3,
                            );
                        }
                    }
                    if let ast::Expr::LambdaExpr(lambda) = arg {
                        self.check_failed_lambda(
                            &call,
                            idx,
                            lambda,
                            range,
                            args.len(),
                            saved.0.is_some(),
                        );
                    }
                } else {
                    self.recover(arg);
                }
            }
            self.report_failure(
                range,
                args.len(),
                saved.0.is_some(),
                n,
                untargeted.or(outcome.failure),
            );
            if let Some((lambda, target)) = outcome
                .misfit
                .filter(|_| self.result.diagnostics.len() == n)
            {
                if self.callee_is_known(range, args.len(), saved.0.is_some()) {
                    let mut open = Subst::empty();
                    for v in vars_of(&target) {
                        open.set(v, Ty::Unknown);
                    }
                    let target = target.subst(&open);
                    match &lambda {
                        ast::Expr::LambdaExpr(lambda) => self.check_lambda_shape(lambda, &target),
                        ast::Expr::MethodRef(mref) if self.functional_sig(&target).is_some() => {
                            if outcome.refuted {
                                self.inapplicable_method_ref(mref);
                            }
                        }
                        expr => {
                            if target
                                .as_class()
                                .is_some_and(|c| self.hierarchy_is_reliable(c))
                            {
                                let target = target.display(self.db);
                                self.diagnostic(
                                    expr.syntax().text_range(),
                                    crate::InferDiagnosticKind::NotFunctionalInterface { target },
                                );
                            }
                        }
                    }
                }
            }
            if outcome.refuted
                && self.result.diagnostics.len() == n
                && self.callee_is_known(range, args.len(), saved.0.is_some())
            {
                let name = match extra_owners.iter().find_map(|o| {
                    if let GenericOwner::Class(c) = o {
                        hir_def::class_header(self.db, *c)
                    } else {
                        None
                    }
                }) {
                    Some(class) => class.name.to_string(),
                    None => crate::method_data(self.db, call.method)
                        .map(|m| m.name.to_string())
                        .unwrap_or_default(),
                };
                let shown = |reference: &str| {
                    let show = |a: &ast::Expr| match a {
                        ast::Expr::LambdaExpr(_) => "lambda".to_owned(),
                        ast::Expr::MethodRef(_) => reference.to_owned(),
                        a => self
                            .result
                            .type_of(a.syntax().text_range())
                            .map_or(String::new(), |t| t.display(self.db)),
                    };
                    args.iter().map(show).collect::<Vec<_>>().join(", ")
                };
                let args = base_db::LocalizedText::new(
                    shown("方法引用"),
                    shown("method reference"),
                    shown(base_db::zh_hant!("方法引用")),
                );
                self.refuted_calls.insert(range);
                if !self.follows_refuted_call(arg_list) {
                    self.diagnostic(
                        key.unwrap_or(range),
                        crate::InferDiagnosticKind::ArgumentMismatch {
                            name: name.into(),
                            args,
                        },
                    );
                }
            }
            return Some(call);
        };
        if nested {
            if let Some(solved) = solutions.get(&range) {
                call.inference.bindings = solved.bindings.clone();
                call.solved = true;
                call.erased = solved.erased;
            }
            return Some(call);
        }
        if (misses || !outcome.doubt)
            && self
                .result
                .calls
                .get(&range)
                .is_some_and(|i| i.choice_certain)
            && self.callee_is_exact(arg_list, call.method)
            // the type of an anonymous class is only known by its supertype
            && !args.iter().any(gives_anonymous)
        {
            self.exact_calls.insert(range);
        }
        let mut call = self.write_back(&solutions, range).unwrap_or(call);
        for expr in outcome.skipped {
            self.recover(&expr);
        }
        call.erased = erased;
        // an argument value that does not fit the target, when the type of the call does not show it
        let misses =
            misses && !erased && self.callee_is_known(range, args.len(), saved.0.is_some());
        if let (true, Some(aim)) = (misses, aim) {
            let ty = call.return_ty(self.db, self.platform);
            // the caller compares a type that it holds for certain itself
            let compared = self.certainly_incompatible(&ty, aim)
                && arg_list
                    .syntax()
                    .parent()
                    .and_then(ast::Expr::cast)
                    .is_some_and(|e| self.type_is_certain(&e));
            if extra_owners.is_empty() && !compared {
                self.report_failure(range, args.len(), saved.0.is_some(), n, untargeted.take());
                if self.result.diagnostics.len() == n {
                    let (expected, actual) = (aim.display(self.db), ty.display(self.db));
                    let at = arg_list.syntax().parent().map_or(range, |p| p.text_range());
                    self.diagnostic(
                        at,
                        crate::InferDiagnosticKind::TypeMismatch { expected, actual },
                    );
                }
            }
        }
        if let (Some(failure), Some(aim)) = (untargeted, aim) {
            let ty = call.return_ty(self.db, self.platform);
            if extra_owners.is_empty() && !self.certainly_incompatible(&ty, aim) {
                self.report_failure(range, args.len(), saved.0.is_some(), n, Some(failure));
            }
        }
        Some(call)
    }

    /// The call is part of the inference of the call around it: `nested_call` takes it in.
    fn is_poly(
        &self,
        call: &Call,
        range: TextRange,
        explicit: &[Ty],
        extra_owners: &[GenericOwner],
    ) -> bool {
        let known = self.result.calls.get(&range).is_some_and(|i| {
            i.choice_certain && i.candidates.iter().any(|c| c.id == call.method && !c.raw)
        });
        known
            && (extra_owners
                .iter()
                .any(|o| matches!(o, GenericOwner::Class(_)))
                || explicit.is_empty()
                    && call.sig.n_type_params > 0
                    && call
                        .sig
                        .ret
                        .mentions_params_of(GenericOwner::Method(call.method)))
    }

    /// The whole call has no solution: a generic call among its arguments is solved on its own, so that the
    /// lambdas in it get their types and errors. It has a target, only not one that is known.
    pub(super) fn recover(&mut self, arg: &ast::Expr) {
        match arg {
            ast::Expr::ParenExpr(p) => {
                if let Some(inner) = p.expr() {
                    self.recover(&inner);
                }
            }
            ast::Expr::ConditionalExpr(c) => {
                for branch in [c.then_expr(), c.else_expr()].into_iter().flatten() {
                    self.recover(&branch);
                }
            }
            ast::Expr::SwitchExpr(switch) => {
                for value in switch_values(switch) {
                    self.recover(&value);
                }
            }
            ast::Expr::LambdaExpr(lambda) => {
                for value in lambda_values(lambda) {
                    self.recover(&value);
                }
            }
            _ => {
                let list = match arg {
                    ast::Expr::MethodCall(c) => c.arg_list(),
                    ast::Expr::NewExpr(n) => n.arg_list(),
                    _ => None,
                };
                let Some(range) = list
                    .map(|l| l.syntax().text_range())
                    .filter(|r| self.pending.contains_key(r))
                else {
                    return;
                };
                if !self.lambda_scopes.keys().any(|l| range.contains_range(*l)) {
                    return;
                }
                // inside a lambda body the call has the scopes of the lambdas in it
                let first = self
                    .lambda_scopes
                    .iter()
                    .filter(|(l, _)| range.contains_range(**l))
                    .max_by_key(|(l, _)| (std::cmp::Reverse(l.start()), l.end()));
                let scopes =
                    first.map_or_else(|| self.scopes.clone(), |(_, scopes)| scopes.clone());
                let around = std::mem::replace(&mut self.scopes, scopes);
                let outer = self.recovered.replace(range);
                let within = arg.syntax().text_range();
                self.result
                    .diagnostics
                    .retain(|d| !within.contains_range(d.range));
                let ty = self.infer_expr(arg, Some(&Ty::Unknown));
                self.recovered = outer;
                self.scopes = around;
                self.record_arg_ty(arg, ty);
            }
        }
    }

    /// A lambda that does not fit the parameter of the only callee there is.
    fn check_failed_lambda(
        &mut self,
        call: &Call,
        idx: usize,
        lambda: &ast::LambdaExpr,
        range: TextRange,
        n_args: usize,
        complete: bool,
    ) {
        if call.varargs_expanded || !self.callee_is_known(range, n_args, complete) {
            return;
        }
        let formal = call.formal_param_ty(idx);
        if call.sig.n_type_params == 0
            && !formal.mentions_params_where(&|p| !self.type_param_in_scope(p))
        {
            let outer = self.target_uncertain;
            self.target_uncertain =
                outer || !self.candidate_subst_certain(&self.call_receiver, call.method);
            self.check_lambda(lambda, &formal);
            self.target_uncertain = outer;
        } else if let Some(Ty::Class(..)) = call.sig.params.get(idx) {
            self.check_lambda_shape(lambda, &formal);
        }
    }

    /// The members of the receiver's type are known as javac sees them.
    fn callee_is_exact(&self, arg_list: &ast::ArgList, method: MethodId) -> bool {
        match arg_list.syntax().parent().and_then(ast::Expr::cast) {
            Some(ast::Expr::MethodCall(c)) => {
                super::method_flags(self, method).is_static()
                    || match c.receiver() {
                        Some(receiver) => self.receiver_certain(&receiver, method.class),
                        None => self.implicit_receiver_certain(method.class, None),
                    }
            }
            Some(ast::Expr::NewExpr(n)) => n.qualifier().is_none(),
            Some(ast::Expr::ExplicitConstructorCall(_)) => {
                !self.inner_of_generic(method.class)
                    && self.member_subst_certain(
                        &crate::lower::this_ty(self.db, self.class),
                        method.class,
                    )
            }
            _ => arg_list
                .syntax()
                .parent()
                .is_some_and(|p| ast::EnumConstant::can_cast(p.kind())),
        }
    }

    fn callee_is_known(&self, call: TextRange, n_args: usize, complete: bool) -> bool {
        self.result.calls.get(&call).is_some_and(|i| {
            i.choice_certain
                || complete
                    && i.candidates
                        .iter()
                        .filter(|c| {
                            let sig = method_sig_from(self.db, self.platform, c.id);
                            if sig.varargs {
                                n_args + 1 >= sig.params.len()
                            } else {
                                n_args == sig.params.len()
                            }
                        })
                        .count()
                        == 1
        })
    }

    /// Report the argument value that made the inference fail, when the callee is known: it is certain,
    /// or the only one that takes this many arguments.
    fn report_failure(
        &mut self,
        call: TextRange,
        n_args: usize,
        complete: bool,
        before: usize,
        failure: Option<(TextRange, Ty, Ty)>,
    ) {
        let Some((range, actual, expected)) = failure else {
            return;
        };
        let node = self
            .lambda_scopes
            .keys()
            .any(|l| call.contains_range(*l) && l.contains_range(range));
        if !node {
            // an argument that does not fit is the applicability check's to report
            return;
        }
        let known = self.callee_is_known(call, n_args, complete);
        let reported = self
            .result
            .diagnostics
            .get(before..)
            .is_some_and(|all| all.iter().any(|d| range.contains_range(d.range)));
        let no_unboxing = matches!(expected, Ty::Primitive(_))
            && matches!(actual, Ty::Class(c, _) if self.supertypes_are_certain(c))
            && actual.unboxed(self.db).is_none();
        if known
            && !reported
            && (actual == Ty::Void
                || no_unboxing
                || self.certainly_incompatible(&actual, &expected))
        {
            self.diagnostic(
                range,
                crate::infer::InferDiagnosticKind::TypeMismatch {
                    expected: expected.display(self.db),
                    actual: actual.display(self.db),
                },
            );
        }
    }

    /// Store the solved types of a call and of the calls nested in it.
    fn write_back(&mut self, solutions: &Solutions, range: TextRange) -> Option<Call> {
        let (mut call, args) = self.pending.get(&range).cloned()?;
        if let Some(solved) = solutions.get(&range) {
            call.inference.bindings = solved.bindings.clone();
            call.solved = true;
            call.erased = solved.erased;
        }
        if let Some(info) = self
            .result
            .calls
            .get_mut(&range)
            .filter(|i| i.choice_certain)
        {
            info.throws = Some(call.throws());
            info.varargs_expanded = info.chosen == Some(call.method) && call.varargs_expanded;
        }
        for (idx, arg) in args.iter().enumerate() {
            let target = call.param_ty(idx);
            if let Some(ty) = self.write_back_expr(solutions, arg, &target) {
                self.record_arg_ty(arg, ty);
            }
        }
        Some(call)
    }

    fn write_back_expr(
        &mut self,
        solutions: &Solutions,
        expr: &ast::Expr,
        target: &Ty,
    ) -> Option<Ty> {
        if super::is_diamond_anonymous(expr) {
            let range = expr.syntax().text_range();
            let scopes = self
                .lambda_scopes
                .get(&range)
                .unwrap_or(&self.scopes)
                .clone();
            let outer = std::mem::replace(&mut self.scopes, scopes);
            self.result
                .diagnostics
                .retain(|d| !range.contains_range(d.range));
            // its class body needs the solved type: it is inferred again, on its own
            let list = if let ast::Expr::NewExpr(n) = expr {
                n.arg_list()
            } else {
                None
            };
            let around =
                std::mem::replace(&mut self.recovered, list.map(|l| l.syntax().text_range()));
            let ty = self.infer_expr(expr, Some(target).filter(|t| !t.contains_unknown()));
            self.recovered = around;
            self.scopes = outer;
            return Some(ty);
        }
        match expr {
            ast::Expr::ParenExpr(p) => {
                let ty = self.write_back_expr(solutions, &p.expr()?, target)?;
                self.result
                    .expr_types
                    .insert(expr.syntax().text_range(), ty.clone());
                Some(ty)
            }
            ast::Expr::ConditionalExpr(c) => {
                let mut changed = false;
                for branch in [c.then_expr(), c.else_expr()].into_iter().flatten() {
                    if let Some(ty) = self.write_back_expr(solutions, &branch, target) {
                        changed = true;
                        self.result
                            .expr_types
                            .insert(branch.syntax().text_range(), ty);
                    }
                }
                changed.then(|| target.clone())
            }
            ast::Expr::SwitchExpr(switch) => {
                let mut changed = false;
                for value in switch_values(switch) {
                    let value = unparen_lambda(value);
                    if let Some(ty) = self.write_back_expr(solutions, &value, target) {
                        changed = true;
                        self.result
                            .expr_types
                            .insert(value.syntax().text_range(), ty);
                    }
                }
                changed.then(|| target.clone())
            }
            ast::Expr::LambdaExpr(lambda) => {
                if let Some(memo) = self.lambda_memo.get(&lambda.syntax().text_range()) {
                    let diagnostics = memo.diagnostics.clone();
                    self.result.diagnostics.extend(diagnostics);
                }
                if let Some((_, ret)) = self.functional_sig(target) {
                    for value in lambda_values(lambda) {
                        let value = unparen_lambda(value);
                        if let Some(ty) = self.write_back_expr(solutions, &value, &ret) {
                            self.record_arg_ty(&value, ty);
                        }
                    }
                }
                Some(target.clone())
            }
            ast::Expr::MethodRef(mref) => {
                let scopes = self
                    .lambda_scopes
                    .get(&mref.syntax().text_range())
                    .unwrap_or(&self.scopes)
                    .clone();
                let outer = std::mem::replace(&mut self.scopes, scopes);
                self.solved_target = true;
                // a wrong overload would give a wrong target
                let known = mref
                    .syntax()
                    .ancestors()
                    .filter_map(ast::ArgList::cast)
                    .all(|args| {
                        self.callee_is_known(args.syntax().text_range(), args.args().count(), true)
                    });
                let uncertain = std::mem::replace(&mut self.target_uncertain, !known);
                if known {
                    self.check_method_ref_shape(mref, Some(target));
                }
                let function = if known {
                    self.function_type(target)
                } else {
                    target.clone()
                };
                self.infer_method_ref(mref, Some(&function));
                self.target_uncertain = uncertain;
                self.solved_target = false;
                self.scopes = outer;
                Some(target.clone())
            }
            ast::Expr::MethodCall(c) => {
                let range = c.arg_list()?.syntax().text_range();
                if !solutions.contains_key(&range) {
                    return None;
                }
                let mut call = self.write_back(solutions, range)?;
                Some(match call.return_ty(self.db, self.platform) {
                    Ty::Wildcard(Wildcard::Extends(bound)) => (*bound).clone(),
                    ty => ty,
                })
            }
            ast::Expr::NewExpr(n) => {
                let range = n.arg_list()?.syntax().text_range();
                if !solutions.contains_key(&range) {
                    return None;
                }
                let call = self.write_back(solutions, range)?;
                let ty = self.constructed(expr, call.method.class);
                let ty = ty.subst(&call.inference.bindings);
                Some(if call.erased {
                    ty.erasure(self.db, self.platform)
                } else {
                    ty
                })
            }
            _ => None,
        }
    }

    /// The class of `new Inner<>(..)` with its own type parameters, then the arguments of its enclosing class.
    fn constructed(&self, new: &ast::Expr, class: hir_def::ClassId) -> Ty {
        let Ty::Class(_, own) = this_ty(self.db, class) else {
            return Ty::Unknown;
        };
        let known = self
            .result
            .type_of(new.syntax().text_range())
            .filter(|t| t.as_class() == Some(class));
        let outer = known
            .and_then(|t| t.type_args().get(own.len()..))
            .unwrap_or_default();
        Ty::Class(class, own.iter().chain(outer).cloned().collect())
    }

    /// The last argument is one element of a variable arity parameter when it cannot be the array itself.
    fn expand_varargs(&self, call: &mut Call, args: &[ast::Expr]) {
        if call.sig.varargs
            && args.len() == call.sig.params.len()
            && args.last().is_some_and(|a| !self.may_be_array(a))
        {
            call.varargs_expanded = true;
        }
    }

    fn may_be_array(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::ParenExpr(p) => p.expr().is_none_or(|e| self.may_be_array(&e)),
            ast::Expr::ConditionalExpr(c) => [c.then_expr(), c.else_expr()]
                .into_iter()
                .flatten()
                .all(|e| self.may_be_array(&e)),
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) => false,
            e => matches!(
                self.result.type_of(e.syntax().text_range()),
                None | Some(
                    Ty::Array(_)
                        | Ty::Null
                        | Ty::Unknown
                        | Ty::TypeParam(_)
                        | Ty::Wildcard(_)
                        | Ty::Intersection(_)
                )
            ),
        }
    }

    fn expands_varargs(&self, n_params: usize, args: &[ast::Expr]) -> bool {
        args.len() != n_params
            || args.last().is_some_and(|last| {
                !matches!(
                    self.result.type_of(last.syntax().text_range()),
                    Some(Ty::Array(_) | Ty::Null | Ty::Unknown)
                )
            })
    }

    fn solve_whole_call(
        &mut self,
        call: &Call,
        arg_list: &ast::ArgList,
        explicit: &[Ty],
        extra_owners: &[GenericOwner],
        expected: Option<&Ty>,
        open_ended: bool,
    ) -> Outcome {
        let receiver = std::mem::take(&mut self.call_receiver);
        let args: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        let generic = call.sig.n_type_params > 0 && explicit.is_empty() || !extra_owners.is_empty();
        let poly = args.iter().any(|a| {
            matches!(
                a,
                ast::Expr::LambdaExpr(_)
                    | ast::Expr::MethodRef(_)
                    | ast::Expr::MethodCall(_)
                    | ast::Expr::ConditionalExpr(_)
                    | ast::Expr::SwitchExpr(_)
                    | ast::Expr::ParenExpr(_)
            ) || is_diamond_new_expr(a)
        });
        // a raw argument can need an unchecked conversion, which erases the return type (JLS 15.12.2.6)
        let raw_args = args.iter().any(|a| {
            let ty = self.result.type_of(a.syntax().text_range());
            matches!(ty.map(innermost), Some(Ty::Class(c, own)) if own.is_empty()
                && crate::subtype::involves_raw(self.db, self.platform, &Ty::class(*c)))
        }) && call.sig.params.iter().any(|p| {
            let formal = p.subst(&call.receiver_subst);
            !innermost(&formal).type_args().is_empty()
        });
        if !generic && !poly && !raw_args {
            return Outcome {
                solutions: Some(Solutions::default()),
                ..Outcome::default()
            };
        }
        let mut s = BoundSet {
            open_ended,
            ..BoundSet::default()
        };
        let class = extra_owners.iter().find_map(|o| match o {
            GenericOwner::Class(c) => Some(*c),
            GenericOwner::Method(_) => None,
        });
        let ret = match class {
            Some(c) => this_ty(self.db, c),
            None => call.sig.ret.clone(),
        };
        let fixed: Vec<Ty> = if generic {
            Vec::new()
        } else {
            explicit.to_vec()
        };
        let theta = self.open_call(
            &mut s,
            arg_list,
            call.method,
            class,
            &call.receiver_subst,
            generic,
            &fixed,
        );
        // the parameters of a constructor of a raw type are erased (JLS 4.8)
        let raw = !arg_list
            .syntax()
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::METHOD_CALL)
            && class.is_none()
            && matches!(&receiver, super::super::CallReceiver::Certain(Ty::Class(c, own)) if own.is_empty() && hir_def::class_header(self.db, *c).is_some_and(|d| !d.type_params.is_empty()));
        for (idx, arg) in args.iter().enumerate() {
            let formal = formal(&call.sig.params, idx, call.varargs_expanded)
                .subst(&theta)
                .subst(&call.receiver_subst);
            let formal = if raw {
                formal.erasure(self.db, self.platform)
            } else {
                formal
            };
            s.within_generic = generic;
            self.expr_compat(&mut s, arg, &formal);
        }
        s.within_generic = false;
        self.run(&mut s);
        let unchecked_args = s.unchecked;
        if generic && !s.failed {
            // a generic call in a cast is not a poly expression (JLS 15.12, 15.25)
            if let Some(expected) = expected.filter(|_| !in_cast(arg_list.syntax())) {
                let ret = ret.subst(&theta).subst(&call.receiver_subst);
                // the target of a call that needed an unchecked conversion is ignored (JLS 18.5.2.1)
                if !s.unchecked {
                    let ret = self.settled_return(&mut s, ret, expected, 0);
                    self.compat(&mut s, &ret, expected);
                }
            }
        }
        self.run(&mut s);
        self.infer_deferred(&mut s);
        let all = s.order.clone();
        self.resolve(&mut s, &all);
        let unchecked = (class.is_some() || call.sig.ret != Ty::Void)
            && (unchecked_args || expected.is_none() && s.unchecked_body);
        let mut outcome = Outcome {
            solutions: None,
            doubt: s.doubt,
            refuted: s.failed && !s.doubt && s.tainted.is_empty(),
            unchecked,
            unchecked_nested: s.unchecked_nested,
            skipped: s.skipped,
            failure: s.failure,
            misfit: s.misfit,
        };
        let formals = call.sig.params.len();
        let fits = args.len() == formals || call.sig.varargs && args.len() + 1 >= formals;
        if s.steps > bounds::MAX_STEPS || !fits {
            // given up, or not the method that is called: nothing is known about any of the types
            s.sol = Subst::empty();
        } else if s.failed {
            return outcome;
        }
        let mut out = Solutions::default();
        for (range, map) in &s.calls {
            let mut subst = Subst::empty();
            for (orig, fresh) in map {
                let ty = s.sol.get(*fresh).map_or(Ty::Unknown, unnumbered);
                subst.set(*orig, ty);
            }
            let erased = s.erased.contains(range);
            out.insert(
                *range,
                Solved {
                    bindings: subst,
                    erased,
                },
            );
        }
        outcome.solutions = Some(out);
        outcome
    }
}
