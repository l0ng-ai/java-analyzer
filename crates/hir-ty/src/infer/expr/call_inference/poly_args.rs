//! The constraints of arguments that depend on their target: nested generic calls, conditionals, lambdas and
//! method references (JLS 18.2.1, 18.5.2.2).

use hir_def::{GenericOwner, MethodId, TypeParamId};
use syntax::ast::{self, AstNode};

use super::{bounds::*, lambda_values, switch_values, LambdaMemo};
use crate::{
    infer::{
        expr::{
            is_diamond_new_expr, is_get_class, lambda_shape_fits, lower_type, own_return_values,
            unparen_lambda,
        },
        InferCtx, LocalKind,
    },
    lower::{method_sig, method_sig_from, this_ty, type_param_bounds_from},
    members::{functional_method, MethodCandidate},
    subtype::find_super_keeping_raw,
    ty::{narrowest, Subst, Ty, Wildcard},
    Resolution,
};

/// `A::<T>m`
fn written_type_args(mref: &ast::MethodRef) -> impl Iterator<Item = ast::Type> {
    mref.syntax()
        .children()
        .find_map(ast::TypeArgList::cast)
        .into_iter()
        .flat_map(|l| l.args().collect::<Vec<_>>())
}

fn raw_generic(db: &dyn base_db::Db, ty: &Ty, check: bool) -> bool {
    check
        && matches!(ty, Ty::Class(c, args) if args.is_empty()
            && hir_def::class_header(db, *c).is_some_and(|d| !d.type_params.is_empty()))
}

pub(super) fn explicitly_typed(lambda: &ast::LambdaExpr) -> bool {
    lambda.param_list().is_none_or(|l| {
        l.params()
            .all(|p| p.ty().is_some_and(|t| !lower_type(&t).is_var()))
    })
}

pub(super) fn formal(params: &[Ty], idx: usize, expanded: bool) -> Ty {
    let n = params.len();
    if expanded && n > 0 && idx + 1 >= n {
        return match &params[n - 1] {
            Ty::Array(e) => (**e).clone(),
            other => other.clone(),
        };
    }
    params.get(idx).cloned().unwrap_or(Ty::Unknown)
}

impl InferCtx<'_> {
    /// ‹expr → target›
    pub(super) fn expr_compat(&mut self, s: &mut BoundSet, expr: &ast::Expr, target: &Ty) {
        if s.failed {
            return;
        }
        match expr {
            ast::Expr::ParenExpr(p) => {
                if let Some(inner) = p.expr() {
                    return self.expr_compat(s, &inner, target);
                }
            }
            ast::Expr::ConditionalExpr(c) => {
                let ty = self.result.type_of(c.syntax().text_range()).cloned();
                if !matches!(ty, Some(Ty::Primitive(_))) || self.returns_type_param(expr) {
                    for branch in [c.then_expr(), c.else_expr()].into_iter().flatten() {
                        self.expr_compat(s, &branch, target);
                    }
                    return;
                }
            }
            ast::Expr::SwitchExpr(switch) => {
                let ty = self.result.type_of(switch.syntax().text_range()).cloned();
                if !matches!(ty, Some(Ty::Primitive(_))) {
                    for value in switch_values(switch) {
                        self.expr_compat(s, &unparen_lambda(value), target);
                    }
                    return;
                }
            }
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) => {
                let scopes = self
                    .lambda_scopes
                    .get(&expr.syntax().text_range())
                    .unwrap_or(&self.scopes)
                    .clone();
                s.deferred.push(Deferred {
                    expr: expr.clone(),
                    target: target.clone(),
                    scopes,
                    within_generic: s.within_generic,
                });
                return;
            }
            ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_)
                if self.nested_call(s, expr, target) =>
            {
                return;
            }
            _ => {}
        }
        if crate::infer::expr::is_diamond_anonymous(expr) {
            // the class's own variables
            let class = match self.result.type_of(expr.syntax().text_range()) {
                Some(Ty::Class(c, _)) => *c,
                _ => return s.taint(target),
            };
            let mut theta = Subst::empty();
            let params = s.open(class_params(self.db, class), &mut theta);
            self.declared_bounds(s, &params, &Subst::empty(), &theta);
            let list = match expr {
                ast::Expr::NewExpr(n) => n.arg_list(),
                _ => None,
            };
            let chosen = list
                .as_ref()
                .and_then(|l| self.result.calls.get(&l.syntax().text_range()))
                .filter(|i| i.choice_certain)
                .and_then(|i| i.chosen);
            if let (Some(list), Some(ctor)) = (list, chosen.filter(|m| m.class == class)) {
                let args: Vec<ast::Expr> = list.args().map(unparen_lambda).collect();
                let sig = method_sig_from(self.db, self.platform, ctor);
                if sig.n_type_params == 0 && !sig.varargs {
                    for (idx, arg) in args.iter().enumerate() {
                        let formal = formal(&sig.params, idx, false).subst(&theta);
                        self.expr_compat(s, arg, &formal);
                    }
                }
            }
            let ty = self.constructed(expr, class).subst(&theta);
            return self.compat_at(s, expr, &ty, target);
        }
        let ty = self
            .result
            .type_of(expr.syntax().text_range())
            .cloned()
            .unwrap_or(Ty::Unknown);
        s.doubt |= !self.type_is_certain(expr) && !self.primitive_choice_is_certain(expr, &ty);
        self.compat_at(s, expr, &ty, target);
    }

    /// A conditional of a primitive type is a standalone expression (JLS 15.25). A `switch` is not (15.28.1), but
    /// its type is as well known when those of its results are.
    fn primitive_choice_is_certain(&self, expr: &ast::Expr, ty: &Ty) -> bool {
        let values: Vec<ast::Expr> = match expr {
            ast::Expr::ConditionalExpr(c) => [c.then_expr(), c.else_expr()]
                .into_iter()
                .flatten()
                .collect(),
            ast::Expr::SwitchExpr(switch) => switch_values(switch),
            _ => return false,
        };
        matches!(ty, Ty::Primitive(_)) && values.iter().all(|v| self.type_is_certain(v))
    }

    /// Like `compat`, and remembers the expression whose type did not fit.
    fn compat_at(&mut self, s: &mut BoundSet, expr: &ast::Expr, sub: &Ty, sup: &Ty) {
        if s.failed {
            return;
        }
        let shown = |s: &BoundSet, ty: &Ty| {
            let mut known = Subst::empty();
            for v in vars_of(ty) {
                // through the variables it equals: `T` of a nested call is often the `U` of the outer one
                let same = |v: &TypeParamId| s.bounds.get(v).into_iter().flat_map(|b| b.eq.iter());
                let all: Vec<&Bounds> = std::iter::once(&v)
                    .chain(same(&v).filter_map(|t| match t {
                        Ty::TypeParam(w) if is_var(*w) => Some(w),
                        _ => None,
                    }))
                    .filter_map(|v| s.bounds.get(v))
                    .collect();
                let found = all
                    .iter()
                    .flat_map(|b| b.eq.iter().chain(&b.lower))
                    .chain(all.iter().flat_map(|b| b.upper.iter()))
                    .find(|t| proper(t))
                    .cloned();
                known.set(v, found.unwrap_or(Ty::Unknown));
            }
            ty.subst(&known)
        };
        let failure = (shown(s, &sub.subst(&s.sol)), shown(s, &sup.subst(&s.sol)));
        // the value is captured once, here: two expressions of one type have different captured variables
        let captured = self.capture_value(s, sub);
        self.compat(s, &captured, sup);
        if s.failed {
            s.failure = Some((expr.syntax().text_range(), failure.0, failure.1));
        }
    }

    pub(super) fn nested_call(&mut self, s: &mut BoundSet, expr: &ast::Expr, target: &Ty) -> bool {
        let (arg_list, diamond) = match expr {
            ast::Expr::MethodCall(c) if c.type_arg_list().is_none() => (c.arg_list(), false),
            ast::Expr::NewExpr(n) if is_diamond_new_expr(expr) => (n.arg_list(), true),
            _ => return false,
        };
        let Some(arg_list) = arg_list else {
            return false;
        };
        let Some(info) = self.result.calls.get(&arg_list.syntax().text_range()) else {
            return false;
        };
        let Some(method) = info.chosen else {
            return false;
        };
        if !info.choice_certain {
            s.taint(target);
            s.skipped.push(expr.clone());
            return true;
        }
        let Some(candidate) = info.candidates.iter().find(|c| c.id == method).cloned() else {
            return false;
        };
        if candidate.raw {
            return false;
        }
        let sig = method_sig_from(self.db, self.platform, method);
        let class = diamond.then_some(method.class);
        let ret = match class {
            Some(c) => self.constructed(expr, c),
            None => sig.ret.clone(),
        };
        if !diamond
            && !(sig.n_type_params > 0 && ret.mentions_params_of(GenericOwner::Method(method)))
        {
            return false;
        }
        let args: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        let expanded = self
            .pending
            .get(&arg_list.syntax().text_range())
            .map_or_else(
                || sig.varargs && self.expands_varargs(sig.params.len(), &args),
                |(call, _)| call.varargs_expanded,
            );
        s.doubt |= !self.callee_is_exact(&arg_list, method);
        let was_unchecked = std::mem::take(&mut s.unchecked);
        let around_unchecked = s.unchecked_nested;
        let within_generic = std::mem::replace(&mut s.within_generic, true);
        let (first, base) = (s.deferred.len(), s.order.len());
        let theta = self.open_call(s, &arg_list, method, class, &candidate.subst, true, &[]);
        for (idx, arg) in args.iter().enumerate() {
            let formal = formal(&sig.params, idx, expanded)
                .subst(&theta)
                .subst(&candidate.subst);
            self.expr_compat(s, arg, &formal);
            s.unchecked |= self.returns_raw(arg, &formal);
        }
        s.within_generic = within_generic;
        self.run(s);
        // an unchecked conversion of its arguments is not one of the call around it
        s.unchecked_nested = around_unchecked;
        let ret = ret.subst(&theta).subst(&candidate.subst);
        let ret = if s.unchecked {
            // javac: such a call is inferred without its target, and the result is erased
            self.infer_pertinent(s, first);
            let vars = vars_of(&ret);
            self.resolve(s, &vars);
            s.erased.push(arg_list.syntax().text_range());
            ret.subst(&s.sol).erasure(self.db, self.platform)
        } else {
            self.captured_return(s, ret)
        };
        s.unchecked = was_unchecked;
        let ret = self.settled_return(s, ret, target, first);
        self.compat_at(s, expr, &ret, target);
        if s.captured
            .iter()
            .any(|(_, bound)| !vars_of(bound).is_empty())
        {
            self.infer_pertinent(s, first);
        }
        self.close_captures(s, base);
        true
    }

    /// The return type of an argument of a generic call, with a variable for what each of its wildcards
    /// captures: `close_captures` gives it its value.
    fn captured_return(&self, s: &mut BoundSet, ret: Ty) -> Ty {
        let Ty::Class(class, written) = &ret else {
            return ret;
        };
        if !s.within_generic || vars_of(&ret).is_empty() {
            return ret;
        }
        let captured = Subst::capture_receiver(self.db, self.platform, &ret);
        let own = class_params(self.db, *class);
        let args = written.iter().zip(captured.type_args()).zip(own);
        let args = args.map(|((written, arg), param)| match (written, arg) {
            (
                Ty::Wildcard(Wildcard::Extends(_) | Wildcard::Super(_) | Wildcard::Unbounded),
                Ty::Wildcard(Wildcard::Capture { upper, .. }),
            ) => {
                let mut theta = Subst::empty();
                for (_, var) in s.open([param], &mut theta) {
                    // not a bound yet: what it names is resolved without the variable
                    s.captured.push((var, (**upper).clone()));
                }
                theta.get(param).cloned().unwrap_or(Ty::Unknown)
            }
            (_, arg) => arg.clone(),
        });
        let args: Vec<Ty> = args.collect();
        if args.len() != written.len() {
            return ret;
        }
        Ty::Class(*class, args.into())
    }

    /// javac takes the bound of what a wildcard in the return type of an argument captures, as soon as what the
    /// bound names depends on nothing outside of the call that ends here (whose variables start at `base`) and
    /// on no lambda that is still to come.
    pub(super) fn close_captures(&mut self, s: &mut BoundSet, base: usize) {
        self.run(s);
        while !s.failed {
            let coming: Vec<TypeParamId> = s
                .deferred
                .iter()
                .filter_map(|d| self.functional_sig(&d.target.subst(&s.sol)))
                .flat_map(|(_, ret)| vars_of(&ret))
                .collect();
            let outside = [&s.order[..base], &coming].concat();
            let ready = s.captured.iter().position(|(_, bound)| {
                !vars_of(&bound.subst(&s.sol))
                    .into_iter()
                    .any(|v| self.depends_on(s, v, &outside))
            });
            let Some(ready) = ready else { return };
            let (var, bound) = s.captured.remove(ready);
            self.resolve(s, &vars_of(&bound.subst(&s.sol)));
            if s.failed || s.solved.contains(&var) {
                continue;
            }
            let value = narrowest(self.db, self.platform, &bound.subst(&s.sol));
            let value = if proper(&value) && !value.contains_unknown() {
                value
            } else {
                Ty::Unknown
            };
            self.fix(s, var, value);
            self.run(s);
        }
    }

    /// An explicitly typed lambda takes part in applicability (JLS 15.12.2.2), and so does the unchecked
    /// conversion of the raw type it returns.
    fn returns_raw(&self, arg: &ast::Expr, formal: &Ty) -> bool {
        let ast::Expr::LambdaExpr(lambda) = arg else {
            return false;
        };
        explicitly_typed(lambda)
            && matches!(self.functional_sig(formal), Some((_, ret)) if !ret.type_args().is_empty() || matches!(&ret, Ty::Wildcard(w) if matches!(w, Wildcard::Extends(b) if !b.type_args().is_empty())))
            && lambda_values(lambda).into_iter().any(|v| {
                let ty = self.result.type_of(unparen_lambda(v).syntax().text_range());
                ty.is_some_and(|t| raw_generic(self.db, t, true))
            })
    }

    /// Explicitly typed lambdas and exact method references take part in applicability, so their bounds are
    /// there before the target of the call is looked at (JLS 15.12.2.2, 18.5.2.1).
    pub(super) fn infer_pertinent(&mut self, s: &mut BoundSet, first: usize) {
        while !s.failed {
            let mut ready = Vec::new();
            for (i, d) in s.deferred.iter().enumerate().skip(first) {
                let rank =
                    if !matches!(d.target, Ty::TypeParam(_)) && self.pertinent_lambda(&d.expr) {
                        0
                    } else if self.method_ref_ready(s, d) {
                        1
                    } else if !self.waits(s, d) {
                        2
                    } else {
                        continue;
                    };
                if !self.returns_waiting(s, d) {
                    ready.push((rank, i));
                }
            }
            let next = ready.into_iter().min().map(|(_, i)| i);
            let Some(next) = next else { return };
            // what it leaves for later is only taken up here when it is ready too
            let captured = std::mem::take(&mut s.captured);
            self.infer_one(s, next, false);
            s.captured.extend(captured);
        }
    }

    /// Whether the lambda returns a lambda or method reference whose own target is not known yet: javac leaves
    /// it for later then, even without parameters of its own.
    fn returns_waiting(&self, s: &BoundSet, d: &Deferred) -> bool {
        let ast::Expr::LambdaExpr(lambda) = &d.expr else {
            return false;
        };
        let Some((_, ret)) = self.functional_sig(&d.target.subst(&s.sol)) else {
            return false;
        };
        lambda_values(lambda)
            .into_iter()
            .map(unparen_lambda)
            .filter(|v| matches!(v, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)))
            .any(|expr| {
                let inner = Deferred {
                    expr,
                    target: ret.clone(),
                    ..d.clone()
                };
                let explicit =
                    self.pertinent_lambda(&inner.expr) && !matches!(ret, Ty::TypeParam(_));
                !explicit && self.waits(s, &inner) || self.returns_waiting(s, &inner)
            })
    }

    /// It cannot be looked at before a variable in the parameters of its function type is resolved.
    fn waits(&self, s: &BoundSet, d: &Deferred) -> bool {
        self.functional_sig(&d.target.subst(&s.sol))
            .is_none_or(|(params, _)| params.iter().any(|p| !vars_of(p).is_empty()))
    }

    /// An exact method reference bounds the variables of its target without waiting for them.
    fn method_ref_ready(&mut self, s: &BoundSet, d: &Deferred) -> bool {
        self.pertinent_method_ref(d) && !(self.waits(s, d) && self.receiver_from_target(d))
    }

    /// `List::size`: which `List` it is comes from the first parameter of the function type (JLS 15.13.1).
    fn receiver_from_target(&mut self, d: &Deferred) -> bool {
        let ast::Expr::MethodRef(mref) = &d.expr else {
            return false;
        };
        let outer = std::mem::replace(&mut self.scopes, d.scopes.clone());
        let candidates = self.method_ref_candidates(mref);
        self.scopes = outer;
        candidates
            .into_iter()
            .flatten()
            .any(|(params, _, _, first_is_receiver, ..)| {
                first_is_receiver
                    && params
                        .first()
                        .is_some_and(|ty| raw_generic(self.db, ty, true))
            })
    }

    fn pertinent_method_ref(&mut self, d: &Deferred) -> bool {
        let ast::Expr::MethodRef(mref) = &d.expr else {
            return false;
        };
        if matches!(d.target, Ty::TypeParam(_)) {
            return false;
        }
        let outer = std::mem::replace(&mut self.scopes, d.scopes.clone());
        let candidates = self.method_ref_candidates(mref);
        self.scopes = outer;
        // not known to be exact when the methods are not known
        candidates.map_or_else(
            || self.array_receiver(mref).is_some(),
            |all| {
                matches!(all.as_slice(), [(_, _, false, _, id, _)]
                    if method_sig(self.db, *id).n_type_params == 0)
            },
        )
    }

    pub(super) fn infer_deferred(&mut self, s: &mut BoundSet) {
        loop {
            self.close_captures(s, 0);
            if s.deferred.is_empty() || s.failed {
                return;
            }
            // input variables and output variables of each
            let io: Vec<(Vec<TypeParamId>, Vec<TypeParamId>)> = s
                .deferred
                .iter()
                .map(
                    |Deferred {
                         expr: e, target: t, ..
                     }| {
                        let t = t.subst(&s.sol);
                        if let Ty::TypeParam(v) = t {
                            return (vec![v], Vec::new());
                        }
                        let Some((params, ret)) = self.functional_sig(&t) else {
                            return Default::default();
                        };
                        let explicit = matches!(e, ast::Expr::LambdaExpr(l) if explicitly_typed(l));
                        let input = if explicit {
                            Vec::new()
                        } else {
                            params.iter().flat_map(vars_of).collect()
                        };
                        (input, vars_of(&ret))
                    },
                )
                .collect();
            // the declared parameter types of a lambda are bounds that the other arguments build on
            let typed = |i: &usize| {
                self.pertinent_lambda(&s.deferred[*i].expr)
                    && !matches!(s.deferred[*i].target, Ty::TypeParam(_))
            };
            let pick = (0..io.len())
                .find(typed)
                .or_else(|| (0..io.len()).find(|&i| self.method_ref_ready(s, &s.deferred[i])))
                .or_else(|| {
                    (0..io.len()).find(|&i| {
                        !io[i].0.iter().any(|v| {
                            io.iter().enumerate().any(|(j, (_, out))| {
                                j != i && (out.contains(v) || self.depends_on(s, *v, out))
                            })
                        })
                    })
                })
                .unwrap_or(0);
            let stuck = !io[pick].0.is_empty();
            self.infer_one(s, pick, stuck);
        }
    }

    fn infer_one(&mut self, s: &mut BoundSet, pick: usize, stuck: bool) {
        let was_unchecked = std::mem::take(&mut s.unchecked);
        let Deferred {
            expr,
            target,
            scopes,
            within_generic,
        } = s.deferred.remove(pick);
        let around = std::mem::replace(&mut s.within_generic, within_generic);
        let target = target.subst(&s.sol);
        let outer = std::mem::replace(&mut self.scopes, scopes);
        match &expr {
            ast::Expr::LambdaExpr(l) => self.lambda_constraint(s, l, &target),
            ast::Expr::MethodRef(m) => self.method_ref_constraint(s, m, &target),
            _ => {}
        }
        self.scopes = outer;
        s.within_generic = around;
        self.thrown_constraint(s, &expr, &target);
        self.run(s);
        s.unchecked_body |= s.unchecked && !stuck;
        s.unchecked = was_unchecked;
    }

    /// JLS 18.2.5: the checked exceptions of the body bound the variables the function type throws.
    fn thrown_constraint(&mut self, s: &mut BoundSet, expr: &ast::Expr, target: &Ty) {
        let Some(method) = functional_method(self.db, self.platform, target) else {
            return;
        };
        let vars: Vec<TypeParamId> = method_sig_from(self.db, self.platform, method.id)
            .throws
            .iter()
            .flat_map(|t| vars_of(&t.subst(&method.subst)))
            .collect();
        if vars.is_empty() {
            return;
        }
        if let ast::Expr::MethodRef(mref) = expr {
            // finds the method when the constraint did not need it
            let n = self.result.diagnostics.len();
            self.infer_method_ref(mref, Some(target).filter(|t| proper(t)));
            self.result.diagnostics.truncate(n);
        }
        match self.functional_arg_throws(expr) {
            Some(Some(thrown)) => {
                for v in vars {
                    for t in &thrown {
                        self.add_bound(s, v, BoundKind::Lower, t.clone());
                    }
                }
            }
            Some(None) => s.tainted.extend(vars),
            None => {}
        }
    }

    /// The function type of a target with wildcards is that of their bounds (JLS 9.9).
    pub(super) fn function_type(&self, target: &Ty) -> Ty {
        let Ty::Class(class, args) = target else {
            return target.clone();
        };
        let object = Ty::object(self.db, self.platform);
        let plain = |idx: usize| {
            let own = TypeParamId {
                owner: GenericOwner::Class(*class),
                idx: idx as u32,
            };
            type_param_bounds_from(self.db, self.platform, own)
                .iter()
                .all(|b| *b == object)
        };
        let args = args.iter().enumerate().map(|(idx, arg)| match arg {
            Ty::Wildcard(Wildcard::Extends(b) | Wildcard::Super(b)) if plain(idx) => (**b).clone(),
            arg => arg.clone(),
        });
        Ty::Class(*class, args.collect())
    }

    fn functional_target(&mut self, s: &mut BoundSet, target: &Ty, explicit: bool) -> Option<Ty> {
        if let Ty::TypeParam(v) = target.clone() {
            if !is_var(v) {
                s.fail();
                return None;
            }
            self.resolve(s, &[v]);
        }
        let mut t = target.subst(&s.sol);
        if !s.failed && t.is_unknown() {
            return None;
        }
        // the one functional interface of an intersection (JLS 9.9)
        if let Ty::Intersection(parts) = &t {
            let mut functional = parts
                .iter()
                .filter(|p| functional_method(self.db, self.platform, p).is_some());
            if let (Some(only), None) = (functional.next(), functional.next()) {
                t = only.clone();
            }
        }
        // JLS 9.9: `?` stands for the declared bound of its type parameter
        // (after the declared parameter types of the lambda had their say, JLS 18.5.3)
        if !explicit {
            t = self.bounded_wildcards(&t);
        }
        Some(t)
    }

    /// A type in the method of the functional interface is not resolved: it can mention what the
    /// interface is parameterized with.
    fn unseen_in_function_type(&self, s: &mut BoundSet, target: &Ty) {
        let declared = target
            .as_class()
            .and_then(|c| self.functional_sig(&this_ty(self.db, c)));
        if declared.is_some_and(|(params, ret)| {
            ret.contains_unknown() || params.iter().any(Ty::contains_unknown)
        }) {
            s.unseen.extend(vars_of(target));
        }
    }

    fn lambda_constraint(&mut self, s: &mut BoundSet, lambda: &ast::LambdaExpr, target: &Ty) {
        let explicit = explicitly_typed(lambda);
        let arity = lambda.param_list().map_or(0, |l| l.params().count());
        let known = self.functional_target(s, target, explicit && arity > 0);
        if s.failed {
            return;
        }
        // the body is still looked into when the target is not known
        let unknown = known
            .is_none()
            .then(|| (vec![Ty::Unknown; arity], Ty::Unknown));
        let target = known.unwrap_or(Ty::Unknown);
        self.unseen_in_function_type(s, &target);
        // nor can a lambda implement a generic method (JLS 15.27.3)
        let generic = functional_method(self.db, self.platform, &target)
            .is_some_and(|m| m.has_generic_function_type(self.db));
        let sig = || self.functional_sig(&target).filter(|_| !generic);
        let Some((params, ret)) = unknown.or_else(sig) else {
            s.misfit
                .get_or_insert_with(|| (ast::Expr::LambdaExpr(lambda.clone()), target.clone()));
            s.doubt |= !self.settled(&target);
            return s.fail();
        };
        let names: Vec<ast::Param> = lambda
            .param_list()
            .map(|l| l.params().collect())
            .unwrap_or_default();
        if names.len() != params.len() {
            s.misfit
                .get_or_insert_with(|| (ast::Expr::LambdaExpr(lambda.clone()), target.clone()));
            return s.fail();
        }
        if lambda_shape_fits(lambda, ret != Ty::Void) == Some(false) && !target.contains_unknown() {
            s.misfit
                .get_or_insert_with(|| (ast::Expr::LambdaExpr(lambda.clone()), target.clone()));
            return s.fail();
        }
        let (params, ret) = match explicit
            .then(|| self.explicit_target(s, &names, &target))
            .flatten()
        {
            Some(target) => self.functional_sig(&target).unwrap_or((params, ret)),
            None => (params, ret),
        };
        if explicit {
            for (p, formal) in names.iter().zip(&params) {
                if let Some(t) = self.declared_lambda_param_ty(p) {
                    s.work.push(Constraint::Eq(t, formal.clone()));
                }
            }
            self.run(s);
        } else {
            let input: Vec<TypeParamId> = params.iter().flat_map(vars_of).collect();
            self.resolve(s, &input);
        }
        if s.failed {
            return;
        }
        // written types: the same however the variables of the target are numbered
        let tys: Vec<Ty> = names
            .iter()
            .zip(&params)
            .map(|(name, p)| {
                self.declared_lambda_param_ty(name)
                    .unwrap_or_else(|| unnumbered(&p.subst(&s.sol)))
            })
            .collect();
        let ret = ret.subst(&s.sol);
        let key = lambda.syntax().text_range();
        // a call that is the body of such a lambda is a statement: it is not inferred with the outer call
        let statement = if ret == Ty::Void {
            lambda.body_expr().map(unparen_lambda)
        } else {
            None
        };
        let mut memo_tys = tys.clone();
        if statement.is_some() {
            memo_tys.push(Ty::Void);
        }
        let seen = self.lambda_memo.get(&key).is_some_and(|memo| {
            memo.params == memo_tys
                && memo.scopes == self.scopes
                && memo.this == self.this_in_body()
        });
        if seen {
            if ret != Ty::Void {
                for value in lambda_values(lambda) {
                    self.returned_value(s, &unparen_lambda(value), &ret);
                }
            }
            return;
        }
        let entry = self.scopes.clone();
        let n_diagnostics = self.result.diagnostics.len();
        self.push_scope();
        for (p, ty) in names.iter().zip(tys) {
            let (ty, inferred) = match self.declared_lambda_param_ty(p) {
                Some(declared) => (declared, false),
                None => (ty, true),
            };
            if let Some(name) = p.name() {
                let certain = !s.doubt
                    && s.tainted.is_empty()
                    && !ty.contains_unknown()
                    && !crate::infer::contains_wildcard(&ty);
                let id = self.declare(&name, ty, LocalKind::LambdaParam);
                if inferred && !certain {
                    self.uncertain_locals.insert(id);
                }
            }
        }
        let want = Some(ret.clone()).filter(|r| proper(r) && !matches!(r, Ty::Void | Ty::Unknown));
        self.ret_expected.push(want);
        self.return_tys.push(Vec::new());
        let values = if let Some(block) = lambda.body_block() {
            self.infer_block(&block);
            own_return_values(&block)
        } else {
            let body = lambda.body_expr();
            if let Some(body) = &body {
                let list = match &statement {
                    Some(ast::Expr::MethodCall(c)) => c.arg_list(),
                    Some(ast::Expr::NewExpr(n)) => n.arg_list(),
                    _ => None,
                };
                let outer = self.recovered;
                self.recovered = list.map(|l| l.syntax().text_range()).or(outer);
                self.infer_expr(body, None);
                self.recovered = outer;
            }
            body.into_iter().collect()
        };
        self.return_tys.pop();
        self.ret_expected.pop();
        self.pop_scope();
        let diagnostics = self.result.diagnostics[n_diagnostics..].to_vec();
        let memo = LambdaMemo {
            scopes: entry,
            this: self.this_in_body(),
            params: memo_tys,
            diagnostics,
        };
        self.lambda_memo.insert(key, memo);
        if ret == Ty::Void {
            return;
        }
        for value in values {
            self.returned_value(s, &unparen_lambda(value), &ret);
        }
    }

    /// A returned constant is narrowed like an assigned one (JLS 5.2, 15.27.3).
    fn returned_value(&mut self, s: &mut BoundSet, value: &ast::Expr, ret: &Ty) {
        use hir_def::PrimitiveType::{Byte, Char, Int, Short};
        let small = ret
            .unboxed(self.db)
            .filter(|p| matches!(p, Byte | Short | Char));
        let narrowed = small.is_some_and(|small| match self.int_constant_value(value) {
            Some(n) => crate::infer::int_fits(n, small),
            // a constant whose value is not computed here
            None => {
                let ty = self.result.type_of(value.syntax().text_range());
                let int = ty.and_then(Ty::as_primitive);
                matches!(int, Some(Byte | Short | Char | Int))
                    && !self.certainly_not_constant(value)
            }
        });
        if !narrowed {
            self.expr_compat(s, value, ret);
        }
    }

    /// JLS 18.5.3: the wildcards of the target that the declared parameter types of the lambda replace.
    fn explicit_target(
        &mut self,
        s: &mut BoundSet,
        names: &[ast::Param],
        target: &Ty,
    ) -> Option<Ty> {
        let Ty::Class(class, args) = target else {
            return None;
        };
        if !args.iter().any(Ty::is_wildcard) {
            return None;
        }
        let (params, _) = self.functional_sig(&this_ty(self.db, *class))?;
        let mut own = args.to_vec();
        for (param, name) in params.iter().zip(names) {
            let Ty::TypeParam(p) = param else { continue };
            let Some(arg) = own.get_mut(p.idx as usize).filter(|a| {
                p.owner == GenericOwner::Class(*class)
                    && matches!(
                        a,
                        Ty::Wildcard(
                            Wildcard::Extends(_) | Wildcard::Super(_) | Wildcard::Unbounded
                        )
                    )
            }) else {
                continue;
            };
            if let Some(declared) = self.declared_lambda_param_ty(name) {
                self.contained(s, &declared, arg);
                *arg = declared;
            }
        }
        self.run(s);
        Some(Ty::class_with_args(*class, own))
    }

    /// Fresh variables for the type parameters of the one generic method or class a method reference names,
    /// also where the reference is inside of it.
    fn open_method_params(
        &mut self,
        s: &mut BoundSet,
        formals: &[Ty],
        produced: &Ty,
        own: GenericOwner,
        class: &Subst,
    ) -> Subst {
        let mut theta = Subst::empty();
        let found = std::cell::RefCell::new(Vec::new());
        for t in formals.iter().chain([produced]) {
            t.mentions_params_where(&|p| {
                if !is_var(p)
                    && (p.owner == own
                        || matches!(p.owner, GenericOwner::Method(_))
                            && !self.type_param_in_scope(p))
                    && !found.borrow().contains(&p)
                {
                    found.borrow_mut().push(p);
                }
                false
            });
        }
        let found = found.into_inner();
        let params = s.open(found, &mut theta);
        if formals.iter().any(Ty::contains_unknown) {
            s.unseen.extend(params.iter().map(|(_, var)| *var));
        }
        self.declared_bounds(s, &params, class, &theta);
        theta
    }

    fn declared_bounds(
        &mut self,
        s: &mut BoundSet,
        params: &[(TypeParamId, TypeParamId)],
        class: &Subst,
        theta: &Subst,
    ) {
        for (param, var) in params {
            for bound in type_param_bounds_from(self.db, self.platform, *param).iter() {
                self.add_bound(s, *var, BoundKind::Upper, bound.subst(class).subst(theta));
            }
        }
    }

    /// `String[]::clone`: the array type, which is also what the method returns (JLS 10.7).
    fn array_receiver(&self, mref: &ast::MethodRef) -> Option<Ty> {
        let ty = match mref.receiver_type() {
            Some(ty) => self.lower_ty(&ty),
            None => self
                .result
                .type_of(mref.receiver_expr()?.syntax().text_range())?
                .clone(),
        };
        matches!(ty, Ty::Array(_)).then_some(ty)
    }

    /// A method whose type parameters are neither written nor known yet (JLS 18.2.1).
    fn names_generic_method(&self, mref: &ast::MethodRef) -> bool {
        let key = mref.name_ref().map(|n| n.syntax().text_range());
        let Some(Resolution::Method(id)) = key.and_then(|k| self.result.resolutions.get(&k)) else {
            return false;
        };
        let sig = method_sig_from(self.db, self.platform, *id);
        sig.n_type_params > 0
            && sig.ret.mentions_params_of(GenericOwner::Method(*id))
            && !written_type_args(mref).any(|_| true)
    }

    /// The parameters and the result of the generic method or constructor `infer_method_ref` chose, with
    /// its type parameters (and those of a class named without arguments) as declared.
    fn chosen_method_ref(
        &self,
        mref: &ast::MethodRef,
        given: &[Ty],
    ) -> Option<(Vec<Ty>, Ty, MethodId, Subst)> {
        let key = match mref.name_ref() {
            Some(name) if !mref.is_constructor() => name.syntax().text_range(),
            _ => mref.syntax().text_range(),
        };
        let Some(Resolution::Method(id)) = self.result.resolutions.get(&key) else {
            return None;
        };
        let sig = method_sig_from(self.db, self.platform, *id);
        let expand = |params: &[Ty], given: &[Ty]| -> Option<Vec<Ty>> {
            let arity = given.len();
            // the last value is the array itself, or one of its elements (JLS 15.12.2.4)
            let whole =
                !sig.varargs || matches!(given.last(), Some(Ty::Array(_) | Ty::Null | Ty::Unknown));
            if params.len() == arity && whole {
                return Some(params.to_vec());
            }
            (sig.varargs && arity + 1 >= params.len())
                .then(|| (0..arity).map(|i| formal(params, i, true)).collect())
        };
        if mref.is_constructor() {
            let ty = this_ty(self.db, id.class);
            return Some((expand(&sig.params, given)?, ty, *id, Subst::empty()));
        }
        let e = mref.receiver_expr()?;
        matches!(self.named_by(&e), Some(Resolution::Class(_))).then_some(())?;
        // the first value is the receiver of an instance method, nothing of it takes part in a static one
        let (mut written, receiver, given) =
            if crate::lower::method_flags(self.db, *id)?.is_static() {
                (Subst::empty(), None, given)
            } else {
                let (first, rest) = given.split_first()?;
                let captured = Subst::capture_receiver(self.db, self.platform, first);
                let found = find_super_keeping_raw(self.db, self.platform, &captured, id.class)?;
                if self.mentions_raw(&found) {
                    return None;
                }
                let class = Subst::for_class(self.db, self.platform, id.class, found.type_args());
                (class, Some(first.clone()), rest)
            };
        for (idx, ty) in written_type_args(mref).enumerate() {
            written.set(
                TypeParamId {
                    owner: GenericOwner::Method(*id),
                    idx: idx as u32,
                },
                self.lower_ty(&ty),
            );
        }
        let params = receiver
            .into_iter()
            .chain(
                expand(&sig.params, given)?
                    .iter()
                    .map(|p| p.subst(&written)),
            )
            .collect();
        Some((params, sig.ret.subst(&written), *id, written))
    }

    /// An exact method reference (JLS 15.13.1): one method of the name, neither generic nor variable arity.
    pub(super) fn exact_method_ref(&mut self, expr: &ast::Expr) -> Option<ast::MethodRef> {
        let ast::Expr::MethodRef(m) = expr else {
            return None;
        };
        let exact = match self.method_ref_candidates(m).as_deref() {
            Some([(formals, ret, false, _, id, _)]) => {
                method_sig(self.db, *id).n_type_params == 0
                    && !formals
                        .iter()
                        .chain([ret])
                        .any(|t| t.contains_unknown() || self.foreign(t))
            }
            _ => false,
        };
        (exact && !self.doubtful_receiver(m) && !self.may_have_ignorable_names(m, None))
            .then(|| m.clone())
    }

    /// What a simple or qualified name (`Map.Entry`) stands for: it is kept for its last part.
    fn named_by(&self, e: &ast::Expr) -> Option<&Resolution> {
        let name = match e {
            ast::Expr::NameExpr(name) => name.name_ref(),
            ast::Expr::FieldAccess(access) => access.name_ref(),
            _ => None,
        };
        self.result.resolutions.get(&name?.syntax().text_range())
    }

    /// The receiver's type may be wider than javac's (a `var`, a generic call, an anonymous class): what
    /// does not fit is then not known to be wrong.
    fn doubtful_receiver(&self, mref: &ast::MethodRef) -> bool {
        mref.receiver_expr().is_some_and(|e| {
            if matches!(e, ast::Expr::ThisExpr(_)) {
                return self.frames.last().is_some_and(|f| f.anonymous);
            }
            !matches!(
                self.named_by(&e),
                Some(Resolution::Class(_) | Resolution::TypeParam(_))
            ) && (crate::infer::expr::is_anonymous_new(&e) || !self.type_is_certain(&e))
        })
    }

    pub(super) fn method_ref_constraint(
        &mut self,
        s: &mut BoundSet,
        mref: &ast::MethodRef,
        target: &Ty,
    ) {
        let Some(target) = self.functional_target(s, target, false) else {
            return;
        };
        self.unseen_in_function_type(s, &target);
        let Some((params, ret)) = self.functional_sig(&target) else {
            let generic =
                crate::infer::expr::generic_functional_method(self.db, self.platform, &target)
                    .is_some();
            if !generic {
                s.misfit
                    .get_or_insert_with(|| (ast::Expr::MethodRef(mref.clone()), target.clone()));
            }
            s.doubt |= !self.settled(&target);
            return s.fail();
        };
        if self.doubtful_receiver(mref) {
            let before = s.clone();
            self.method_ref_constraint_on(s, mref, &target, params, ret.clone());
            if s.failed {
                *s = before;
                s.taint(&ret);
            }
            return;
        }
        self.method_ref_constraint_on(s, mref, &target, params, ret);
    }

    /// The method of a reference accepts the parameters of the function type. An unchecked conversion of one
    /// of them is not one of the call around the reference.
    /// The only method the reference can name is generic, and its type parameters can be inferred from the
    /// values it is given.
    pub(in crate::infer) fn generic_method_ref_accepts(
        &mut self,
        mref: &ast::MethodRef,
        candidate: &MethodCandidate,
        given: &[Ty],
    ) -> bool {
        let id = candidate.id;
        let sig = method_sig_from(self.db, self.platform, id);
        let is_static =
            crate::lower::method_flags(self.db, id).is_some_and(|flags| flags.is_static());
        // the first value is the receiver of an instance method that a type names
        let given = match given.split_first() {
            Some((first, rest))
                if !is_static && !mref.is_constructor() && given.len() == sig.params.len() + 1 =>
            {
                if find_super_keeping_raw(self.db, self.platform, first, id.class).is_none() {
                    return false;
                }
                rest
            }
            _ => given,
        };
        if sig.varargs
            || sig.params.len() != given.len()
            || sig.n_type_params == 0
            || written_type_args(mref).any(|_| true)
        {
            return false;
        }
        let mut s = BoundSet::default();
        let own = GenericOwner::Method(id);
        let formals = candidate.param_tys(self.db, self.platform);
        let produced = candidate.ret_ty(self.db, self.platform);
        let theta = self.open_method_params(&mut s, &formals, &produced, own, &candidate.subst);
        let formals: Vec<Ty> = formals.iter().map(|t| t.subst(&theta)).collect();
        self.mref_params(&mut s, given, &formals);
        self.run(&mut s);
        let all = s.order.clone();
        self.resolve(&mut s, &all);
        !s.failed
    }

    fn mref_params(&mut self, s: &mut BoundSet, params: &[Ty], formals: &[Ty]) {
        let unchecked = s.unchecked;
        for (param, formal) in params.iter().zip(formals) {
            self.compat(s, param, formal);
        }
        s.unchecked = unchecked;
    }

    fn method_ref_constraint_on(
        &mut self,
        s: &mut BoundSet,
        mref: &ast::MethodRef,
        target: &Ty,
        params: Vec<Ty>,
        ret: Ty,
    ) {
        let candidates = self.method_ref_candidates(mref);
        if let Some([(formals, produced, false, unbound, id, class)]) = candidates.as_deref() {
            let own = GenericOwner::Method(*id);
            let theta = self.open_method_params(s, formals, produced, own, class);
            let formals: &Vec<Ty> = &formals.iter().map(|t| t.subst(&theta)).collect();
            let produced = &produced.subst(&theta);
            if formals.len() == params.len()
                && !written_type_args(mref).any(|_| true)
                && !formals
                    .iter()
                    .any(|t| self.foreign(t) || t.contains_unknown())
                && !self.foreign(produced)
                && !raw_generic(self.db, produced, mref.is_constructor())
                && !(*unbound
                    && formals
                        .first()
                        .is_some_and(|t| raw_generic(self.db, t, true))
                    && {
                        // its members are those of the parameterization that the first value gives
                        let sig = method_sig_from(self.db, self.platform, *id);
                        let mut all = sig.params.iter().chain([&sig.ret]);
                        let name = mref.name_ref().map(|n| n.text());
                        !name.is_some_and(|n| is_get_class(self.db, *id, &n))
                            && all.any(|t| *t != t.erasure(self.db, self.platform))
                    })
            {
                self.mref_params(s, &params, formals);
                if produced.contains_unknown() {
                    s.taint(&ret);
                } else if ret != Ty::Void {
                    let produced = self.readable(produced);
                    self.compat(s, &produced, &ret);
                    if s.failed && produced == Ty::Void {
                        let mut names = Subst::empty();
                        for v in vars_of(&ret) {
                            names.set(v, Ty::TypeParam(declared(v)));
                        }
                        s.failure = Some((mref.syntax().text_range(), Ty::Void, ret.subst(&names)));
                    }
                }
                return;
            }
        }
        let input: Vec<TypeParamId> = params.iter().flat_map(vars_of).collect();
        let exact = matches!(candidates.as_deref(), Some([(_, _, false, _, id, _)]) if method_sig(self.db, *id).n_type_params == 0);
        if exact || candidates.is_none() && self.array_receiver(mref).is_none() {
            // an exact one bounds them, it does not wait for them
            let free = |v: &&TypeParamId| {
                s.bounds
                    .get(v)
                    .is_some_and(|b| b.eq.is_empty() && b.lower.is_empty())
            };
            let free: Vec<TypeParamId> = input.iter().filter(free).copied().collect();
            s.tainted.extend(free);
        }
        self.resolve(s, &input);
        if s.failed {
            return;
        }
        let mut open = s.sol.clone();
        for v in &s.order {
            if !s.solved.contains(v) {
                open.set(*v, Ty::Unknown);
            }
        }
        let n = self.result.diagnostics.len();
        self.guessed_method_ref = false;
        self.rejected_method_ref = false;
        let produced = self.infer_method_ref(mref, Some(&target.subst(&open)));
        self.result.diagnostics.truncate(n);
        let given = params.iter().map(|p| p.subst(&s.sol));
        if self.rejected_method_ref
            && !input.iter().any(|v| s.tainted.contains(v))
            && given
                .into_iter()
                .all(|p| proper(&p) && !p.contains_unknown())
        {
            s.misfit
                .get_or_insert_with(|| (ast::Expr::MethodRef(mref.clone()), target.clone()));
            return s.fail();
        }
        let ret = ret.subst(&s.sol);
        if ret == Ty::Void {
            return;
        }
        if self.guessed_method_ref {
            return s.taint(&ret);
        }
        if let (Some(array), Some("clone")) = (
            self.array_receiver(mref),
            mref.name_ref().as_ref().map(|n| n.text()).as_deref(),
        ) {
            return self.compat(s, &array, &ret);
        }
        if self.foreign(&produced)
            || produced.contains_unknown()
            || raw_generic(self.db, &produced, mref.is_constructor())
            || self.names_generic_method(mref)
        {
            if let Some((formals, produced, id, class)) = self.chosen_method_ref(
                mref,
                &params.iter().map(|p| p.subst(&s.sol)).collect::<Vec<_>>(),
            ) {
                let own = match &produced {
                    Ty::Class(c, _) if mref.is_constructor() => GenericOwner::Class(*c),
                    _ => GenericOwner::Method(id),
                };
                let theta = self.open_method_params(s, &formals, &produced, own, &class);
                let formals: Vec<Ty> = formals.iter().map(|f| f.subst(&theta)).collect();
                self.mref_params(s, &params, &formals);
                let produced = self.readable(&produced.subst(&theta));
                return self.compat(s, &produced, &ret);
            }
            if let (Ty::Class(c, _), true) = (&produced, mref.is_constructor()) {
                let class = *c;
                let mut theta = Subst::empty();
                s.open(class_params(self.db, class), &mut theta);
                let ty = this_ty(self.db, class).subst(&theta);
                return self.compat(s, &ty, &ret);
            }
            return s.taint(&ret);
        }
        let produced = self.readable(&produced);
        self.compat(s, &produced, &ret);
    }
}
