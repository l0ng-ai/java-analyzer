//! Applicability and specificity of candidates that take such arguments (JLS 15.12.2, 18.5.1, 18.5.4).

use hir_def::{GenericOwner, MethodId};
use syntax::ast::{self, AstNode};

use super::{bounds::*, lambda_values, poly_args::*, switch_values};
use crate::{
    infer::{
        expr::{is_diamond_new_expr, lambda_shape_fits, unparen_lambda},
        InferCtx,
    },
    lower::{method_sig_from, type_param_bounds_from},
    members::{functional_method, MethodCandidate},
    method_resolution::{resolve_call, Arg, Call},
    subtype::{find_super_keeping_raw, is_subtype},
    ty::Ty,
};

impl InferCtx<'_> {
    /// main typed each generic call argument on its own and found nothing applicable. Ask again with the
    /// variables of those arguments left open.
    pub(in crate::infer) fn applicable_with_poly_args(
        &mut self,
        candidates: &[MethodCandidate],
        args: &[Arg],
        arg_exprs: &[ast::Expr],
        explicit: &[Ty],
        extra_owners: &[GenericOwner],
    ) -> Option<Call> {
        let exact: Vec<Option<ast::MethodRef>> =
            arg_exprs.iter().map(|a| self.exact_method_ref(a)).collect();
        let wild = |a: &Arg| matches!(a, Arg::Ty(t) if crate::infer::contains_wildcard(t) || matches!(t, Ty::Intersection(_)));
        // `List<T>` passes for any other list there
        let open_args = |a: &Arg| matches!(a, Arg::Ty(t @ Ty::Class(..)) if crate::method_resolution::mentions_type_param(t));
        if candidates.len() > 1
            && arg_exprs.iter().any(
                |a| matches!(a, ast::Expr::LambdaExpr(l) if lambda_shape_fits(l, true).is_none()),
            )
        {
            return None;
        }
        // whether an argument fits a parameter that is a type parameter depends on its bound
        let bounded = candidates.len() > 1 && candidates.iter().any(|c| {
            method_sig_from(self.db, self.platform, c.id).params.iter().any(|p| matches!(p, Ty::TypeParam(p) if type_param_bounds_from(self.db, self.platform, *p).iter().any(|b| !b.type_args().is_empty())))
        });
        if !explicit.is_empty()
            || !arg_exprs.iter().any(|a| self.is_poly_call(a))
                && !(candidates.len() > 1
                    && (exact.iter().any(Option::is_some)
                        || arg_exprs.iter().any(|a| self.pertinent_lambda(a)))
                    || args.iter().any(wild)
                    || candidates.len() > 1 && args.iter().any(open_args)
                    || bounded)
        {
            return None;
        }
        let open: Vec<Arg> = args
            .iter()
            .zip(arg_exprs)
            .map(|(a, e)| {
                if self.is_poly_call(e) {
                    Arg::Ty(Ty::Unknown)
                } else {
                    a.clone()
                }
            })
            .collect();
        // the same without the parameterized types: whether those fit is decided here
        let loose: Vec<Arg> = open
            .iter()
            .map(|a| match a {
                Arg::Ty(Ty::Class(_, args)) if !args.is_empty() => Arg::Ty(Ty::Unknown),
                a => a.clone(),
            })
            .collect();
        let mut open = open;
        let loosens = open.iter().zip(&loose).any(|(a, b)| match (a, b) {
            (Arg::Ty(a), Arg::Ty(b)) => a != b,
            _ => false,
        });
        let class = extra_owners.iter().find_map(|o| match o {
            GenericOwner::Class(c) => Some(*c),
            GenericOwner::Method(_) => None,
        });
        let mut fitting = Vec::new();
        let mut loosened = false;
        for candidate in candidates {
            if candidate.raw {
                return None;
            }
            let ask = |args: &[Arg]| {
                resolve_call(
                    self.db,
                    self.platform,
                    std::slice::from_ref(candidate),
                    args,
                    explicit,
                    extra_owners,
                )
                .filter(|c| c.applicable)
            };
            let known = ask(&open);
            let widened = known.is_none();
            let Some(mut call) = known.or_else(|| loosens.then(|| ask(&loose)).flatten()) else {
                continue;
            };
            // a lambda with written parameter types cannot implement a generic method (JLS 15.27.3)
            let generic = |idx| {
                functional_method(self.db, self.platform, &call.param_ty(idx))
                    .is_some_and(|m| m.has_generic_function_type(self.db))
            };
            if candidates.len() > 1
                && args.iter().enumerate().any(|(idx, arg)| {
                    matches!(
                        arg,
                        Arg::Lambda {
                            implicit: false,
                            ..
                        }
                    ) && generic(idx)
                })
            {
                continue;
            }
            self.expand_varargs(&mut call, arg_exprs);
            let list = arg_exprs
                .first()?
                .syntax()
                .parent()
                .and_then(ast::ArgList::cast)?;
            let s = self.solve_applicability(&call, &list, arg_exprs, class);
            if !s.failed {
                loosened |= widened;
                let boxes = args
                    .iter()
                    .zip(arg_exprs)
                    .enumerate()
                    .any(|(idx, (arg, expr))| {
                        let formal = formal(&call.sig.params, idx, call.varargs_expanded);
                        match arg {
                            _ if self.is_poly_call(expr) => formal.is_primitive(),
                            Arg::Ty(Ty::Null | Ty::Unknown) => false,
                            Arg::Ty(t) => t.is_primitive() != formal.is_primitive(),
                            _ => false,
                        }
                    });
                let phase = if call.varargs_expanded {
                    2
                } else {
                    u8::from(boxes)
                };
                fitting.push((phase, call, candidate.clone()));
            } else if !s.doubt && s.tainted.is_empty() && self.callee_is_exact(&list, call.method) {
                self.solver_rejects.push(call.method);
            }
        }
        if fitting.is_empty() {
            return None;
        }
        if loosened {
            open = loose;
        }
        // the first phase that has an applicable method (JLS 15.12.2)
        let phase = fitting.iter().map(|(phase, ..)| *phase).min();
        fitting.retain(|(p, ..)| Some(*p) == phase);
        let picked = (fitting.len() == 1).then(|| fitting[0].1.clone());
        let mut fitting: Vec<MethodCandidate> = fitting.into_iter().map(|(.., c)| c).collect();
        if fitting.len() > 1 {
            let list = arg_exprs
                .first()?
                .syntax()
                .parent()
                .and_then(ast::ArgList::cast)?;
            if let Some(best) = self.most_specific(&fitting, &open, &list, class, extra_owners) {
                fitting.retain(|c| c.id == best);
            }
        }
        let picked = match picked {
            Some(call) => call,
            None => resolve_call(
                self.db,
                self.platform,
                &fitting,
                &open,
                explicit,
                extra_owners,
            )?,
        };
        if !picked.applicable || picked.ambiguous.is_some() || picked.tentative {
            return None;
        }
        let only: Vec<MethodCandidate> = fitting
            .into_iter()
            .filter(|c| c.id == picked.method)
            .collect();
        let mut call = resolve_call(self.db, self.platform, &only, args, explicit, extra_owners)?;
        call.applicable = true;
        call.ambiguous = None;
        call.tentative = false;
        call.varargs_expanded = picked.varargs_expanded;
        Some(call)
    }

    /// JLS 18.5.1: the bounds that the arguments pertinent to applicability put on the candidate.
    fn solve_applicability(
        &mut self,
        call: &Call,
        list: &ast::ArgList,
        arg_exprs: &[ast::Expr],
        class: Option<hir_def::ClassId>,
    ) -> BoundSet {
        let mut s = BoundSet {
            within_generic: class.is_some() || call.sig.n_type_params > 0,
            ..BoundSet::default()
        };
        let theta = self.open_call(
            &mut s,
            list,
            call.method,
            class,
            &call.receiver_subst,
            true,
            &[],
        );
        for (idx, arg) in arg_exprs.iter().enumerate() {
            let formal = formal(&call.sig.params, idx, call.varargs_expanded)
                .subst(&call.receiver_subst)
                .subst(&theta);
            if self.pertinent_lambda(arg) && !matches!(formal, Ty::TypeParam(_)) {
                self.expr_compat(&mut s, arg, &formal);
                continue;
            }
            if matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                // not when the parameter is a type parameter of the method (JLS 15.12.2.2)
                if let Some(mref) = self
                    .exact_method_ref(arg)
                    .filter(|_| !matches!(formal, Ty::TypeParam(_)))
                {
                    self.run(&mut s);
                    self.method_ref_constraint(&mut s, &mref, &formal);
                }
                continue;
            }
            self.expr_compat(&mut s, arg, &formal);
        }
        self.run(&mut s);
        // of the lambdas and method references of nested calls only those pertinent to applicability (JLS 18.5.1)
        let n = self.result.diagnostics.len();
        self.infer_pertinent(&mut s, 0);
        self.result.diagnostics.truncate(n);
        self.close_captures(&mut s, 0);
        // those that a lambda has a say in
        for (var, bound) in std::mem::take(&mut s.captured) {
            self.add_bound(&mut s, var, BoundKind::Upper, bound);
        }
        let all = s.order.clone();
        self.resolve(&mut s, &all);
        s
    }

    /// The candidate is not applicable, by fixed or by variable arity, and nothing about that is a guess.
    pub(in crate::infer) fn certainly_inapplicable(
        &mut self,
        candidate: &MethodCandidate,
        args: &[Arg],
        arg_exprs: &[ast::Expr],
        extra_owners: &[GenericOwner],
    ) -> bool {
        let Some(list) = arg_exprs
            .first()
            .and_then(|a| a.syntax().parent())
            .and_then(ast::ArgList::cast)
        else {
            return false;
        };
        // what is wrong with a method reference is reported where it is typed
        if candidate.raw
            || !self.callee_is_exact(&list, candidate.id)
            || args.iter().any(|a| matches!(a, Arg::MethodRef { .. }))
        {
            return false;
        }
        let one = std::slice::from_ref(candidate);
        let Some(mut call) = resolve_call(self.db, self.platform, one, args, &[], extra_owners)
        else {
            return false;
        };
        let class = extra_owners.iter().find_map(|o| match o {
            GenericOwner::Class(c) => Some(*c),
            GenericOwner::Method(_) => None,
        });
        let (n, varargs) = (call.sig.params.len(), call.sig.varargs);
        for expanded in [false, true] {
            let takes = if expanded {
                varargs && args.len() + 1 >= n
            } else {
                args.len() == n
            };
            if takes {
                call.varargs_expanded = expanded;
                let s = self.solve_applicability(&call, &list, arg_exprs, class);
                if !s.failed || s.doubt || !s.tainted.is_empty() {
                    return false;
                }
            }
        }
        true
    }

    /// JLS 15.12.2.2: an explicitly typed lambda whose results are pertinent to applicability themselves.
    pub(super) fn pertinent_lambda(&self, expr: &ast::Expr) -> bool {
        let ast::Expr::LambdaExpr(lambda) = expr else {
            return false;
        };
        explicitly_typed(lambda)
            && lambda_values(lambda)
                .into_iter()
                .map(unparen_lambda)
                .all(|v| match &v {
                    ast::Expr::LambdaExpr(_) => self.pertinent_lambda(&v),
                    ast::Expr::MethodRef(_) => false,
                    _ => true,
                })
    }

    /// JLS 15.12.2.5: the candidate that is strictly more specific than every other one.
    fn most_specific(
        &mut self,
        candidates: &[MethodCandidate],
        args: &[Arg],
        list: &ast::ArgList,
        class: Option<hir_def::ClassId>,
        extra_owners: &[GenericOwner],
    ) -> Option<MethodId> {
        let calls: Vec<Call> = candidates
            .iter()
            .filter_map(|c| {
                resolve_call(
                    self.db,
                    self.platform,
                    std::slice::from_ref(c),
                    args,
                    &[],
                    extra_owners,
                )
            })
            .filter(|c| c.applicable)
            .collect();
        let fixed = calls.iter().any(|c| !c.varargs_expanded);
        let calls: Vec<Call> = calls
            .into_iter()
            .filter(|c| !(fixed && c.varargs_expanded))
            .collect();
        let mut best = None;
        for (i, a) in calls.iter().enumerate() {
            let wins = calls.iter().enumerate().all(|(j, b)| {
                i == j
                    || self.more_specific(a, b, list, args.len(), class)
                        && !self.more_specific(b, a, list, args.len(), class)
            });
            if wins {
                best = Some(a.method);
            }
        }
        best
    }

    /// JLS 18.5.4: `a` is more specific than `b` when `b`, with its type parameters inferred, accepts the
    /// declared parameter types of `a`. The type parameters of `a` stay as they are.
    fn more_specific(
        &mut self,
        a: &Call,
        b: &Call,
        list: &ast::ArgList,
        n: usize,
        class: Option<hir_def::ClassId>,
    ) -> bool {
        let mut s = BoundSet {
            fixed: std::iter::once(GenericOwner::Method(a.method))
                .chain(class.map(GenericOwner::Class))
                .collect(),
            ..Default::default()
        };
        let theta = self.open_call(&mut s, list, b.method, class, &b.receiver_subst, true, &[]);
        // by variable arity: the parameter after the last argument counts too
        let n = if b.varargs_expanded {
            n.max(b.sig.params.len())
        } else {
            n
        };
        for idx in 0..n {
            let from = formal(&a.sig.params, idx, a.varargs_expanded).subst(&a.receiver_subst);
            let to = formal(&b.sig.params, idx, b.varargs_expanded)
                .subst(&theta)
                .subst(&b.receiver_subst);
            if from.contains_unknown() || to.contains_unknown() {
                return false;
            }
            if matches!(from, Ty::Primitive(_)) || matches!(to, Ty::Primitive(_)) {
                if !is_subtype(self.db, self.platform, &from, &to) {
                    return false;
                }
                continue;
            }
            let arg = list.args().nth(idx).map(unparen_lambda);
            if !self.more_specific_type(&mut s, from, to, arg.as_slice()) {
                return false;
            }
            self.run(&mut s);
        }
        let all = s.order.clone();
        self.resolve(&mut s, &all);
        !s.failed && !s.unchecked
    }

    /// JLS 15.12.2.5: for lambdas and method references of a known function type, unrelated functional
    /// interfaces are compared by what they return.
    fn more_specific_type(
        &mut self,
        s: &mut BoundSet,
        from: Ty,
        to: Ty,
        exprs: &[ast::Expr],
    ) -> bool {
        let unrelated = |a: &Ty, b: &Ty| match b {
            Ty::Class(c, _) => {
                a.as_class().is_some()
                    && find_super_keeping_raw(self.db, self.platform, a, *c).is_none()
            }
            _ => false,
        };
        if !exprs.is_empty() && unrelated(&from, &to) && unrelated(&to, &from) {
            if let (Some((xs, a)), Some((ys, b))) =
                (self.functional_sig(&from), self.functional_sig(&to))
            {
                let mut values = Vec::new();
                let mut returns = Vec::new();
                for expr in exprs {
                    match expr {
                        ast::Expr::LambdaExpr(l) if explicitly_typed(l) => {
                            for value in lambda_values(l).into_iter().map(unparen_lambda) {
                                returns.push(
                                    self.result
                                        .type_of(value.syntax().text_range())
                                        .filter(|_| self.is_standalone(&value))
                                        .cloned()
                                        .unwrap_or(Ty::Unknown),
                                );
                                values.push(value);
                            }
                        }
                        expr => {
                            let Some(m) = self.exact_method_ref(expr) else {
                                return false;
                            };
                            returns.extend(
                                self.method_ref_candidates(&m)
                                    .into_iter()
                                    .flatten()
                                    .map(|c| c.1),
                            );
                        }
                    }
                }
                if xs.len() != ys.len() {
                    return false;
                }
                s.work
                    .extend(xs.into_iter().zip(ys).map(|(x, y)| Constraint::Eq(x, y)));
                return match (&a, &b) {
                    (_, Ty::Void) => true,
                    (Ty::Void, _) => false,
                    (Ty::Primitive(_), Ty::Primitive(_)) => {
                        is_subtype(self.db, self.platform, &a, &b)
                    }
                    (Ty::Primitive(_), _) => returns.iter().all(|t| matches!(t, Ty::Primitive(_))),
                    (_, Ty::Primitive(_)) => returns.iter().all(|t| !matches!(t, Ty::Primitive(_))),
                    _ => self.more_specific_type(s, a, b, &values),
                };
            }
        }
        s.work.push(Constraint::Sub(from, to));
        true
    }

    fn is_poly_call(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::ParenExpr(p) => p.expr().is_some_and(|e| self.is_poly_call(&e)),
            ast::Expr::ConditionalExpr(c) => {
                let standalone = matches!(
                    self.result.type_of(expr.syntax().text_range()),
                    Some(Ty::Primitive(_))
                );
                !standalone
                    && [c.then_expr(), c.else_expr()]
                        .into_iter()
                        .flatten()
                        .any(|e| self.is_poly_call(&e))
            }
            ast::Expr::SwitchExpr(switch) => {
                switch_values(switch).iter().any(|e| self.is_poly_call(e))
            }
            ast::Expr::MethodCall(c) if c.type_arg_list().is_none() => c
                .arg_list()
                .and_then(|l| self.result.calls.get(&l.syntax().text_range()))
                .filter(|info| info.choice_certain)
                .and_then(|info| info.chosen)
                .is_some_and(|m| {
                    let sig = method_sig_from(self.db, self.platform, m);
                    sig.n_type_params > 0 && sig.ret.mentions_params_of(GenericOwner::Method(m))
                }),
            e => is_diamond_new_expr(e),
        }
    }

    /// A conditional with such an operand is a reference conditional, whatever type the call has: what
    /// counts is the return type before the type arguments are applied (JLS 15.25).
    pub(super) fn returns_type_param(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::ParenExpr(p) => p.expr().is_some_and(|e| self.returns_type_param(&e)),
            ast::Expr::ConditionalExpr(c) => [c.then_expr(), c.else_expr()]
                .into_iter()
                .flatten()
                .any(|e| self.returns_type_param(&e)),
            ast::Expr::MethodCall(c) => c
                .arg_list()
                .and_then(|l| self.result.calls.get(&l.syntax().text_range()))
                .and_then(|info| info.chosen)
                .is_some_and(|m| {
                    let ret = &method_sig_from(self.db, self.platform, m).ret;
                    ret.mentions_params_of(GenericOwner::Method(m))
                }),
            _ => false,
        }
    }

    /// Whether javac takes a primitive result of a lambda for one when it compares functional interfaces. It
    /// does not for a `switch`, nor for a method call or a conditional in parentheses: `() -> (s.length())`
    /// prefers `Supplier<Integer>` over `IntSupplier`, `() -> s.length()` the other way round.
    fn is_standalone(&self, value: &ast::Expr) -> bool {
        let mut inner = value.clone();
        while let ast::Expr::ParenExpr(paren) = &inner {
            let Some(expr) = paren.expr() else {
                return true;
            };
            inner = expr;
        }
        match &inner {
            ast::Expr::SwitchExpr(_) => false,
            ast::Expr::MethodCall(_) => !matches!(value, ast::Expr::ParenExpr(_)),
            ast::Expr::ConditionalExpr(_) => {
                !matches!(value, ast::Expr::ParenExpr(_)) && !self.returns_type_param(&inner)
            }
            _ => true,
        }
    }
}
