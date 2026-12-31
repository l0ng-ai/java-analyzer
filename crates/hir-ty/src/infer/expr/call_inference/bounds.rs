//! Inference variables and their bounds: JLS 18.2 (reduction), 18.3 (incorporation), 18.4 (resolution).

use hir_def::{GenericOwner, MethodId, TypeParamId};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    TextRange,
};

use super::Scopes;
use crate::{
    infer::InferCtx,
    lower::{method_sig_from, type_param_bounds_from},
    subtype::{find_super_keeping_raw, is_assignable, is_subtype},
    ty::{bound_leads_to, Subst, Ty, Wildcard, MAX_DEPENDENT_BOUNDS},
};

/// An inference variable is the type parameter it stands for, its index moved up by a multiple of this: one
/// multiple for every call that takes part.
const FRESH: u32 = 1000;
/// Reductions after which the inference gives up without an answer.
pub(super) const MAX_STEPS: u32 = 4000;

pub(super) fn is_var(p: TypeParamId) -> bool {
    p.idx >= FRESH
}

/// The type parameter an inference variable stands for.
pub(super) fn declared(v: TypeParamId) -> TypeParamId {
    TypeParamId {
        owner: v.owner,
        idx: v.idx % FRESH,
    }
}

pub(super) fn class_params(
    db: &dyn base_db::Db,
    class: hir_def::ClassId,
) -> impl Iterator<Item = TypeParamId> {
    let n = hir_def::class_header(db, class).map_or(0, |d| d.type_params.len());
    (0..n as u32).map(move |idx| TypeParamId {
        owner: GenericOwner::Class(class),
        idx,
    })
}

pub(super) fn proper(ty: &Ty) -> bool {
    !ty.mentions_params_where(&is_var)
}

pub(super) fn vars_of(ty: &Ty) -> Vec<TypeParamId> {
    let out = std::cell::RefCell::new(Vec::new());
    ty.mentions_params_where(&|p| {
        if is_var(p) && !out.borrow().contains(&p) {
            out.borrow_mut().push(p);
        }
        false
    });
    out.into_inner()
}

#[derive(Default, Clone, Debug)]
pub(super) struct Bounds {
    pub(super) eq: Vec<Ty>,
    pub(super) lower: Vec<Ty>,
    pub(super) upper: Vec<Ty>,
}

/// What a type is to the variable it bounds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BoundKind {
    Eq,
    Lower,
    Upper,
}

/// ‹S <: T› and ‹S = T›, still to be reduced.
#[derive(Clone, Debug)]
pub(super) enum Constraint {
    Sub(Ty, Ty),
    Eq(Ty, Ty),
}

/// A lambda or method reference that waits for its target.
#[derive(Clone)]
pub(super) struct Deferred {
    pub(super) expr: ast::Expr,
    pub(super) target: Ty,
    pub(super) scopes: Scopes,
    pub(super) within_generic: bool,
}

/// The bounds of everything that is inferred together (JLS 18.1.3), and what became of them.
#[derive(Default, Clone)]
pub(super) struct BoundSet {
    pub(super) calls_opened: u32,
    pub(super) order: Vec<TypeParamId>,
    pub(super) bounds: FxHashMap<TypeParamId, Bounds>,
    pub(super) sol: Subst,
    pub(super) solved: FxHashSet<TypeParamId>,
    pub(super) tainted: FxHashSet<TypeParamId>,
    /// Variables of a method with a parameter whose type is not resolved: that type can mention them.
    pub(super) unseen: FxHashSet<TypeParamId>,
    /// Variables that appear in a throws clause.
    pub(super) thrown: FxHashSet<TypeParamId>,
    /// Lambdas and method references: they wait until the variables of their parameter types can be resolved.
    pub(super) deferred: Vec<Deferred>,
    /// The generic calls that take part, with the variable of each type parameter.
    pub(super) calls: Vec<(TextRange, Vec<(TypeParamId, TypeParamId)>)>,
    pub(super) work: Vec<Constraint>,
    pub(super) steps: u32,
    /// Calls that needed an unchecked conversion: their types are erased (JLS 15.12.2.6).
    pub(super) erased: Vec<TextRange>,
    /// Generic calls whose method is not known: they are inferred on their own.
    pub(super) skipped: Vec<ast::Expr>,
    /// What is looked at is an argument of a generic call.
    pub(super) within_generic: bool,
    /// Whose type parameters are types of their own here (JLS 18.5.4).
    pub(super) fixed: Vec<GenericOwner>,
    /// Variables for what a wildcard in the return type of an argument captures, with its bound.
    pub(super) captured: Vec<(TypeParamId, Ty)>,
    /// Something here is not known for certain: the solution is a guess.
    pub(super) doubt: bool,
    /// Captured variables made so far.
    pub(super) captures: u32,
    pub(super) failed: bool,
    /// The expression that made it fail, its type and the type it had to fit.
    pub(super) failure: Option<(TextRange, Ty, Ty)>,
    /// The first lambda or method reference that its target cannot take.
    pub(super) misfit: Option<(ast::Expr, Ty)>,
    pub(super) unchecked: bool,
    /// An unchecked conversion in the body of a lambda whose parameter types were known from the start.
    pub(super) unchecked_body: bool,
    /// An unchecked conversion of a nested call whose type was not inferred yet.
    pub(super) unchecked_nested: bool,
    /// The call is an argument and its target is not known yet: a variable without a bound of its own stays unknown.
    pub(super) open_ended: bool,
}

impl BoundSet {
    pub(super) fn fail(&mut self) {
        self.failed = true;
    }

    /// What the bound of a captured variable names.
    pub(super) fn captured_vars(&self, v: TypeParamId) -> Vec<TypeParamId> {
        let bound = self.captured.iter().find(|(var, _)| *var == v);
        bound.map_or_else(Vec::new, |(_, bound)| vars_of(&bound.subst(&self.sol)))
    }

    /// New inference variables for these type parameters, which `theta` then maps to them.
    pub(super) fn open(
        &mut self,
        params: impl IntoIterator<Item = TypeParamId>,
        theta: &mut Subst,
    ) -> Vec<(TypeParamId, TypeParamId)> {
        self.calls_opened += 1;
        let base = FRESH * self.calls_opened;
        let fresh = |param: TypeParamId| {
            let var = TypeParamId {
                owner: param.owner,
                idx: param.idx + base,
            };
            theta.set(param, Ty::TypeParam(var));
            self.order.push(var);
            self.bounds.insert(var, Bounds::default());
            (param, var)
        };
        params.into_iter().map(fresh).collect()
    }

    pub(super) fn taint(&mut self, ty: &Ty) {
        self.doubt = true;
        self.tainted.extend(vars_of(ty));
    }
}

/// Outside the solver captured variables are told apart by their bounds only.
pub(super) fn unnumbered(ty: &Ty) -> Ty {
    let arc = std::sync::Arc::new;
    match ty {
        Ty::Class(c, args) => Ty::Class(*c, args.iter().map(unnumbered).collect()),
        Ty::Array(e) => Ty::array(unnumbered(e)),
        Ty::Intersection(parts) => Ty::Intersection(parts.iter().map(unnumbered).collect()),
        Ty::Wildcard(Wildcard::Extends(b)) => Ty::Wildcard(Wildcard::Extends(arc(unnumbered(b)))),
        Ty::Wildcard(Wildcard::Super(b)) => Ty::Wildcard(Wildcard::Super(arc(unnumbered(b)))),
        Ty::Wildcard(Wildcard::Capture { upper, lower, .. }) => Ty::Wildcard(Wildcard::Capture {
            upper: arc(unnumbered(upper)),
            lower: lower.as_ref().map(|l| arc(unnumbered(l))),
            id: 0,
        }),
        ty => ty.clone(),
    }
}

/// The variables that the wildcards of one type are captured as.
struct Captured<'a> {
    db: &'a dyn base_db::Db,
    platform: hir_def::Platform,
    args: &'a [Ty],
    /// the number of the one for the first argument
    first: u32,
}

impl Captured<'_> {
    /// The bound of the variable for `param`, in which the others that its declaration names have their number: with
    /// `M extends Map<K, V>` it is a map of just those two. Their bounds do not tell `K` and `V` apart.
    fn bound(&self, param: TypeParamId, bound: &Ty, depth: u32) -> Ty {
        let declared = type_param_bounds_from(self.db, self.platform, param);
        let number = |ty: &Ty| {
            declared
                .iter()
                .find(|d| d.as_class().is_some() && d.as_class() == ty.as_class())
                .map_or_else(|| ty.clone(), |d| self.numbered(param, d, ty, depth))
        };
        match bound {
            Ty::Intersection(parts) => Ty::Intersection(parts.iter().map(number).collect()),
            ty => number(ty),
        }
    }

    fn numbered(&self, param: TypeParamId, declared: &Ty, ty: &Ty, depth: u32) -> Ty {
        let arc = std::sync::Arc::new;
        let inner = |declared: &Ty, ty: &Ty| self.numbered(param, declared, ty, depth);
        match (declared, ty) {
            (Ty::TypeParam(other), Ty::Wildcard(_))
                if other.owner == param.owner
                    && *other != param
                    && depth < MAX_DEPENDENT_BOUNDS
                    && !ty.contains_unknown()
                    && !bound_leads_to(self.db, *other, param) =>
            {
                match self.args.get(other.idx as usize) {
                    Some(Ty::Wildcard(Wildcard::Capture { upper, lower, .. }))
                        if lower.as_ref() != Some(upper) =>
                    {
                        Ty::Wildcard(Wildcard::Capture {
                            upper: arc(self.bound(*other, upper, depth + 1)),
                            lower: lower.clone(),
                            id: self.first + other.idx,
                        })
                    }
                    _ => ty.clone(),
                }
            }
            (Ty::Class(_, named), Ty::Class(c, args)) if named.len() == args.len() => Ty::Class(
                *c,
                named
                    .iter()
                    .zip(args.iter())
                    .map(|(d, t)| inner(d, t))
                    .collect(),
            ),
            (Ty::Array(d), Ty::Array(t)) => Ty::array(inner(d, t)),
            (Ty::Wildcard(Wildcard::Extends(d)), Ty::Wildcard(Wildcard::Extends(t))) => {
                Ty::Wildcard(Wildcard::Extends(arc(inner(d, t))))
            }
            (Ty::Wildcard(Wildcard::Super(d)), Ty::Wildcard(Wildcard::Super(t))) => {
                Ty::Wildcard(Wildcard::Super(arc(inner(d, t))))
            }
            _ => ty.clone(),
        }
    }
}

/// A captured variable and the same one in the type of a lambda parameter, which has no number.
fn same_capture(a: &Ty, b: &Ty) -> bool {
    let number = |t: &Ty| match t {
        Ty::Wildcard(Wildcard::Capture { id, .. }) => Some(*id),
        _ => None,
    };
    matches!(
        (number(a), number(b)),
        (Some(0), Some(_)) | (Some(_), Some(0))
    ) && unnumbered(a) == unnumbered(b)
}

/// The upward projection of a type with respect to its captured variables (JLS 4.10.5).
pub(crate) fn projected(db: &dyn base_db::Db, platform: hir_def::Platform, ty: &Ty) -> Ty {
    fn captured(ty: &Ty) -> bool {
        match ty {
            Ty::Wildcard(Wildcard::Capture { .. }) => true,
            Ty::Wildcard(Wildcard::Extends(t) | Wildcard::Super(t)) | Ty::Array(t) => captured(t),
            Ty::Class(_, parts) => parts.iter().any(captured),
            Ty::Intersection(parts) => parts.iter().any(captured),
            _ => false,
        }
    }
    let up = |t: &Ty| projected(db, platform, t);
    let below = |t: &Ty| match t {
        t if !captured(t) => Some(t.clone()),
        Ty::Wildcard(Wildcard::Capture {
            lower: Some(lower), ..
        }) if !captured(lower) => Some((**lower).clone()),
        _ => None,
    };
    let arc = std::sync::Arc::new;
    match ty {
        ty if !captured(ty) => ty.clone(),
        Ty::Class(c, args) => {
            let project = |(idx, arg): (usize, &Ty)| {
                let from_below = |t: &Ty| {
                    Ty::Wildcard(below(t).map_or(Wildcard::Unbounded, |t| Wildcard::Super(arc(t))))
                };
                match arg {
                    arg if !captured(arg) => arg.clone(),
                    Ty::Wildcard(Wildcard::Extends(b)) => {
                        Ty::Wildcard(Wildcard::Extends(arc(up(b))))
                    }
                    Ty::Wildcard(Wildcard::Super(b)) => from_below(b),
                    arg => {
                        let upper = up(arg);
                        let own = TypeParamId {
                            owner: GenericOwner::Class(*c),
                            idx: idx as u32,
                        };
                        let declared = type_param_bounds_from(db, platform, own);
                        // the bound of the class says as much
                        let mut itself = Subst::empty();
                        itself.set(own, Ty::Wildcard(Wildcard::Unbounded));
                        let implied = upper == Ty::object(db, platform)
                            || declared.iter().map(|b| b.subst(&itself)).any(|b| {
                                b == upper
                                    || !b.mentions_params_where(&|_| true)
                                        && !upper.mentions_params_where(&|_| true)
                                        && is_subtype(db, platform, &b, &upper)
                            });
                        if implied {
                            from_below(arg)
                        } else {
                            Ty::Wildcard(Wildcard::Extends(arc(upper)))
                        }
                    }
                }
            };
            Ty::Class(*c, args.iter().enumerate().map(project).collect())
        }
        Ty::Wildcard(Wildcard::Capture { upper, .. }) => up(upper),
        Ty::Array(e) => Ty::array(up(e)),
        Ty::Intersection(parts) => Ty::Intersection(parts.iter().map(up).collect()),
        ty => ty.clone(),
    }
}

impl InferCtx<'_> {
    /// Fresh inference variables for one call. Returns the substitution of its type parameters.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_call(
        &mut self,
        s: &mut BoundSet,
        arg_list: &ast::ArgList,
        method: MethodId,
        class: Option<hir_def::ClassId>,
        receiver: &Subst,
        generic: bool,
        fixed: &[Ty],
    ) -> Subst {
        let sig = method_sig_from(self.db, self.platform, method);
        let mut origs: Vec<TypeParamId> = Vec::new();
        let owner = GenericOwner::Method(method);
        if generic {
            origs.extend((0..sig.n_type_params).map(|idx| TypeParamId { owner, idx }));
        }
        if let Some(class) = class {
            origs.extend(class_params(self.db, class));
        }
        let mut theta = Subst::empty();
        for (idx, ty) in fixed.iter().enumerate() {
            theta.set(
                TypeParamId {
                    owner,
                    idx: idx as u32,
                },
                ty.clone(),
            );
        }
        let map = s.open(origs, &mut theta);
        if sig.params.iter().any(Ty::contains_unknown) {
            s.unseen.extend(map.iter().map(|(_, f)| *f));
        }
        for (o, f) in &map {
            if sig.throws.contains(&Ty::TypeParam(*o)) {
                s.thrown.insert(*f);
            }
        }
        for (o, f) in &map {
            if type_param_bounds_from(self.db, self.platform, *o).is_empty() {
                let object = Ty::object(self.db, self.platform);
                self.add_bound(s, *f, BoundKind::Upper, object);
            }
            for bound in type_param_bounds_from(self.db, self.platform, *o).iter() {
                // own variables first: the receiver's arguments may name the same parameters (a recursive call)
                let bound = bound.subst(&theta).subst(receiver);
                self.add_bound(s, *f, BoundKind::Upper, bound);
            }
        }
        if fixed.is_empty() {
            s.calls.push((arg_list.syntax().text_range(), map));
        }
        theta
    }

    /// JLS 18.5.2.1: a return type that is an inference variable is resolved before it meets the target when
    /// its bounds name a wildcard-parameterized type, two parameterizations of one class, a raw type for a
    /// parameterized target, or a boxed type for a primitive one. The call's own lambdas and method
    /// references are those from `first` on.
    pub(super) fn settled_return(
        &mut self,
        s: &mut BoundSet,
        ret: Ty,
        target: &Ty,
        first: usize,
    ) -> Ty {
        let Ty::TypeParam(v) = ret else { return ret };
        if is_var(v) {
            self.infer_pertinent(s, first);
        }
        let Some(b) = s.bounds.get(&v).filter(|_| is_var(v) && !s.failed).cloned() else {
            return ret;
        };
        let db = self.db;
        let wild = |t: &Ty| matches!(t, Ty::Class(_, args) if args.iter().any(|a| matches!(a, Ty::Wildcard(Wildcard::Extends(_) | Wildcard::Super(_) | Wildcard::Unbounded))));
        let differ = |a: &Ty, b: &Ty| {
            std::iter::once(a.clone())
                .chain(crate::subtype::all_super_tys(db, self.platform, a))
                .any(|sup| match &sup {
                    Ty::Class(c, args) if !args.is_empty() => {
                        find_super_keeping_raw(db, self.platform, b, *c)
                            .is_some_and(|other| !other.type_args().is_empty() && other != sup)
                    }
                    _ => false,
                })
        };
        let eager = match target {
            Ty::Primitive(_) => {
                b.eq.iter()
                    .chain(&b.lower)
                    .chain(&b.upper)
                    .flat_map(|t| self.seen_as(t))
                    .any(|t| t.unboxed(db).is_some())
            }
            _ => {
                !wild(target)
                    && (b.eq.iter().chain(&b.lower).any(wild)
                        || b.lower.iter().enumerate().any(|(i, x)| {
                            b.lower[i + 1..].iter().any(|y| {
                                matches!((x, y), (Ty::Class(..), Ty::Class(..)))
                                    && proper(x)
                                    && proper(y)
                                    && differ(x, y)
                            })
                        }))
                    || matches!(target, Ty::Class(c, args) if !args.is_empty()
                        && b.lower.iter().any(|t| find_super_keeping_raw(db, self.platform, t, *c).is_some_and(|t| t.type_args().is_empty())))
            }
        };
        if eager {
            self.resolve(s, &[v]);
        }
        ret.subst(&s.sol)
    }

    /// The types a value has when it is unboxed: those that bound a type variable or a wildcard.
    fn seen_as(&self, ty: &Ty) -> Vec<Ty> {
        let (mut open, mut seen, mut out) = (vec![ty.clone()], Vec::new(), Vec::new());
        while let Some(ty) = open.pop() {
            match &ty {
                Ty::TypeParam(p) if !is_var(*p) => {
                    // `T extends T` does not compile
                    if !seen.contains(p) {
                        seen.push(*p);
                        open.extend(
                            type_param_bounds_from(self.db, self.platform, *p)
                                .iter()
                                .cloned(),
                        );
                    }
                }
                Ty::Wildcard(_) => open.push(ty.upper_bound(self.db, self.platform)),
                Ty::Intersection(parts) => out.extend(parts.iter().cloned()),
                _ => out.push(ty),
            }
        }
        out
    }

    /// JLS 5.1.10. Each capture has a number of its own.
    pub(super) fn capture_value(&mut self, s: &mut BoundSet, ty: &Ty) -> Ty {
        let Ty::Class(_, written) = ty else {
            return ty.clone();
        };
        let Ty::Class(class, args) = Subst::capture_receiver(self.db, self.platform, ty) else {
            return ty.clone();
        };
        let first = s.captures + 1;
        s.captures += args.len() as u32;
        let captured = Captured {
            platform: self.platform,
            db: self.db,
            args: &args,
            first,
        };
        let owner = GenericOwner::Class(class);
        let mut args: Vec<Ty> = args
            .iter()
            .enumerate()
            .map(|(idx, arg)| match arg {
                Ty::Wildcard(Wildcard::Capture {
                    upper,
                    lower: Some(lower),
                    ..
                }) if upper == lower => (**upper).clone(),
                Ty::Wildcard(Wildcard::Capture { upper, lower, .. }) => {
                    Ty::Wildcard(Wildcard::Capture {
                        upper: std::sync::Arc::new(captured.bound(
                            TypeParamId {
                                owner,
                                idx: idx as u32,
                            },
                            upper,
                            0,
                        )),
                        lower: lower.clone(),
                        id: first + idx as u32,
                    })
                }
                arg => arg.clone(),
            })
            .collect();
        // `S extends A`: what `S` captures is below what `A` captures
        for (idx, param) in class_params(self.db, class).enumerate() {
            let other = type_param_bounds_from(self.db, self.platform, param)
                .iter()
                .find_map(|b| match b {
                    Ty::TypeParam(p) if p.owner == param.owner => args.get(p.idx as usize),
                    _ => None,
                })
                .filter(|t| matches!(t, Ty::Wildcard(Wildcard::Capture { .. })))
                .cloned();
            let bound = match (written.get(idx), other) {
                (Some(Ty::Wildcard(Wildcard::Extends(b))), Some(other)) => {
                    Ty::Intersection([(**b).clone(), other].into())
                }
                (Some(Ty::Wildcard(_)), Some(other)) => other,
                _ => continue,
            };
            if let Some(Ty::Wildcard(Wildcard::Capture { upper, .. })) = args.get_mut(idx) {
                *upper = std::sync::Arc::new(bound);
            }
        }
        Ty::Class(class, args.into())
    }

    /// ‹S → T›: compatible in a loose invocation context
    pub(super) fn compat(&mut self, s: &mut BoundSet, sub: &Ty, sup: &Ty) {
        if s.failed {
            return;
        }
        let (sub, sup) = (sub.subst(&s.sol), sup.subst(&s.sol));
        match (&sub, &sup) {
            (Ty::Unknown, _) => s.taint(&sup),
            (_, Ty::Unknown) => s.taint(&sub),
            (Ty::Null, _) => {}
            (Ty::Void, _) => s.fail(),
            (Ty::Primitive(_), Ty::Primitive(_)) => {
                if !is_assignable(self.db, self.platform, &sub, &sup) {
                    s.fail();
                }
            }
            (Ty::Primitive(_), _) => {
                let boxed = sub.boxed(self.db, self.platform);
                s.work.push(Constraint::Sub(boxed, sup));
            }
            (Ty::TypeParam(v), Ty::Primitive(_)) if is_var(*v) => {
                // no bound of it is a boxed type: `settled_return` resolves it otherwise
                let boxed = sup.boxed(self.db, self.platform);
                s.work.push(Constraint::Sub(sub, boxed));
            }
            (_, Ty::Primitive(_)) => {
                let all = self.seen_as(&sub);
                // whatever its type arguments are, a class that is not a box is not unboxed
                if (proper(&sub) || matches!(sub, Ty::Class(..)))
                    && !all
                        .iter()
                        .any(|t| is_assignable(self.db, self.platform, t, &sup))
                {
                    s.doubt |= !self.settled(&sub);
                    s.fail();
                }
            }
            _ => s.work.push(Constraint::Sub(sub, sup)),
        }
        self.run(s);
    }

    pub(super) fn run(&mut self, s: &mut BoundSet) {
        while let Some(c) = s.work.pop() {
            if s.failed {
                return;
            }
            s.steps += 1;
            if s.steps > MAX_STEPS {
                s.doubt = true;
                s.fail();
                return;
            }
            match c {
                Constraint::Sub(a, b) => {
                    let (a, b) = (a.subst(&s.sol), b.subst(&s.sol));
                    self.reduce_sub(s, &a, &b);
                    s.doubt |= s.failed && !(self.settled(&a) && self.settled(&b));
                }
                Constraint::Eq(a, b) => {
                    let (a, b) = (a.subst(&s.sol), b.subst(&s.sol));
                    self.reduce_eq(s, &a, &b);
                    s.doubt |= s.failed && !(self.settled(&a) && self.settled(&b));
                }
            }
        }
    }

    /// All that the type mentions is known: its classes and their supertypes.
    pub(super) fn settled(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(c, args) => {
                self.supertypes_are_certain(*c) && args.iter().all(|a| self.settled(a))
            }
            Ty::Array(t) | Ty::Wildcard(Wildcard::Extends(t) | Wildcard::Super(t)) => {
                self.settled(t)
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower, .. }) => {
                self.settled(upper) && lower.as_ref().is_none_or(|l| self.settled(l))
            }
            Ty::Intersection(parts) => parts.iter().all(|t| self.settled(t)),
            Ty::TypeParam(p) => {
                let mut seen = vec![*p];
                is_var(*p) || self.bounds_settled(&mut seen)
            }
            Ty::Unknown => false,
            _ => true,
        }
    }

    /// The bounds of the last type variable are known and do not lead back to one of them.
    fn bounds_settled(&self, seen: &mut Vec<TypeParamId>) -> bool {
        let Some(p) = seen.last().copied() else {
            return false;
        };
        self.type_param_in_scope(p)
            && type_param_bounds_from(self.db, self.platform, p)
                .iter()
                .all(|bound| {
                    let parts = if let Ty::Intersection(parts) = bound {
                        &parts[..]
                    } else {
                        std::slice::from_ref(bound)
                    };
                    parts.iter().all(|t| match t {
                        Ty::Class(c, _) => self.supertypes_are_certain(*c),
                        Ty::TypeParam(q) if !seen.contains(q) => {
                            seen.push(*q);
                            let settled = self.bounds_settled(seen);
                            seen.pop();
                            settled
                        }
                        _ => false,
                    })
                })
    }

    fn reduce_sub(&mut self, s: &mut BoundSet, sub: &Ty, sup: &Ty) {
        let db = self.db;
        if sub == sup || matches!(sub, Ty::Null) || same_capture(sub, sup) {
            return;
        }
        if matches!(sub, Ty::Unknown) {
            return s.taint(sup);
        }
        if matches!(sup, Ty::Unknown) {
            return s.taint(sub);
        }
        if let Ty::TypeParam(v) = sub {
            if is_var(*v) {
                return self.add_bound(s, *v, BoundKind::Upper, sup.clone());
            }
        }
        if let Ty::TypeParam(v) = sup {
            if is_var(*v) {
                return self.add_bound(s, *v, BoundKind::Lower, sub.clone());
            }
        }
        if let Ty::Wildcard(Wildcard::Capture {
            upper, lower: None, ..
        }) = sup
        {
            // the type of an expression shows a captured variable as its bound
            if proper(sub) && !sub.is_wildcard() && is_subtype(db, self.platform, upper, sub) {
                s.doubt = true;
                return;
            }
        }
        if let (Ty::Wildcard(Wildcard::Capture { upper, .. }), Ty::Class(class, args)) = (sub, sup)
        {
            // the bound of a captured variable that names the variable itself (`E extends Enum<E>`) is kept as `?`
            let own = |t: &Ty| matches!(t, Ty::Wildcard(Wildcard::Unbounded));
            if let Some(Ty::Class(_, actual)) =
                find_super_keeping_raw(db, self.platform, upper, *class)
                    .filter(|t| t.type_args().iter().any(own))
            {
                for (t, a) in args.iter().zip(actual.iter()) {
                    if !own(a) {
                        self.contained(s, a, t);
                    } else if !own(t) {
                        s.doubt = true;
                    }
                }
                return;
            }
        }
        let has_param = crate::method_resolution::mentions_type_param;
        if proper(sub)
            && proper(sup)
            && !has_param(sup)
            && (!has_param(sub) || sup.type_args().is_empty())
        {
            // the value's type is captured first (JLS 5.1.10)
            if !is_assignable(db, self.platform, sub, sup)
                && !is_assignable(
                    db,
                    self.platform,
                    &Subst::capture_receiver(db, self.platform, sub),
                    sup,
                )
            {
                s.doubt |= !self.certainly_incompatible(sub, sup);
                s.fail();
                return;
            }
            // `I[]` to `I<String>[]` converts the elements
            let (mut from, mut to) = (sub, sup);
            while let (Ty::Array(a), Ty::Array(b)) = (from, to) {
                (from, to) = (a, b);
            }
            if let (Ty::Class(..), Ty::Class(class, args)) = (from, to) {
                s.unchecked |= !args.iter().all(|a| {
                    crate::subtype::same_type(
                        self.db,
                        self.platform,
                        a,
                        &Ty::Wildcard(Wildcard::Unbounded),
                    )
                }) && find_super_keeping_raw(db, self.platform, from, *class)
                    .is_some_and(|t| t.type_args().is_empty());
            }
            return;
        }
        match (sub, sup) {
            (_, Ty::TypeParam(_)) if self.foreign_in(s, sup) => s.doubt = true,
            (Ty::TypeParam(_), _) if self.foreign_in(s, sub) => s.doubt = true,
            (_, Ty::Wildcard(Wildcard::Capture { lower: Some(l), .. })) => {
                s.work.push(Constraint::Sub(sub.clone(), (**l).clone()));
            }
            // its bound can be a variable of the call (`Class<? extends U> asSubclass(Class<U>)`)
            (Ty::Wildcard(_), _) => {
                s.work.push(Constraint::Sub(
                    sub.upper_bound(db, self.platform),
                    sup.clone(),
                ));
            }
            (_, Ty::TypeParam(p)) => {
                // only the variables bounded by it are below a type variable
                let mut below = vec![sub.clone()];
                let mut i = 0;
                while let Some(t) = below.get(i).cloned() {
                    let more = match &t {
                        Ty::TypeParam(q) if q == p => return,
                        Ty::TypeParam(q) => type_param_bounds_from(db, self.platform, *q).to_vec(),
                        Ty::Intersection(parts) => parts.to_vec(),
                        Ty::Wildcard(_) => vec![t.upper_bound(db, self.platform)],
                        _ => Vec::new(),
                    };
                    below.extend(
                        more.into_iter()
                            .filter(|t| !below.contains(t))
                            .collect::<Vec<_>>(),
                    );
                    i += 1;
                }
                s.fail();
            }
            (_, Ty::Intersection(parts)) => {
                for p in parts.iter() {
                    s.work.push(Constraint::Sub(sub.clone(), p.clone()));
                }
            }
            (Ty::Array(a), Ty::Array(b)) if a.is_primitive() || b.is_primitive() => {
                s.fail();
            }
            (Ty::Array(a), Ty::Array(b)) => {
                s.work.push(Constraint::Sub((**a).clone(), (**b).clone()))
            }
            (Ty::Array(_), Ty::Class(..)) => {
                if !is_assignable(db, self.platform, &sub.erasure(db, self.platform), sup) {
                    s.fail();
                }
            }
            (_, Ty::Class(class, args)) => {
                // capture the wildcards of the value's type first: its class can bound them further
                let mut from = vec![sub.clone()];
                let mut i = 0;
                while let Some(t) = from.get(i).cloned() {
                    let more = match &t {
                        Ty::TypeParam(p) => type_param_bounds_from(db, self.platform, *p).to_vec(),
                        Ty::Intersection(parts) => parts.to_vec(),
                        _ => Vec::new(),
                    };
                    from.extend(
                        more.into_iter()
                            .filter(|t| !from.contains(t))
                            .collect::<Vec<_>>(),
                    );
                    i += 1;
                }
                // the classes among the bounds before the variables, which show them without capture
                from.sort_by_key(|t| !matches!(t, Ty::Class(..)));
                let Some(lifted) = from.iter().find_map(|t| {
                    let captured = Subst::capture_receiver(db, self.platform, t);
                    find_super_keeping_raw(db, self.platform, &captured, *class)
                }) else {
                    // `T & Number`: what the known part does not give has to come from the variable
                    return match from
                        .iter()
                        .find(|t| matches!(t, Ty::TypeParam(p) if is_var(*p)))
                    {
                        Some(var) => s.work.push(Constraint::Sub(var.clone(), sup.clone())),
                        None => s.fail(),
                    };
                };
                let Ty::Class(_, actual) = &lifted else {
                    return;
                };
                if args.is_empty() {
                    return;
                }
                if actual.is_empty() {
                    // to a reifiable type no unchecked conversion is needed, and in a call with a target
                    // javac sees none while the type of a nested call is not inferred yet
                    let converts = !args.iter().all(|a| {
                        crate::subtype::same_type(
                            self.db,
                            self.platform,
                            a,
                            &Ty::Wildcard(Wildcard::Unbounded),
                        )
                    });
                    if vars_of(sub).is_empty() {
                        s.unchecked |= converts;
                    } else {
                        s.unchecked_nested |= converts;
                    }
                    return;
                }
                for (t, a) in args.iter().zip(actual.iter()) {
                    self.contained(s, a, t);
                }
            }
            _ => s.fail(),
        }
    }

    /// ‹S <= T›: the type argument S is contained by T
    pub(super) fn contained(&mut self, s: &mut BoundSet, arg: &Ty, by: &Ty) {
        match by {
            Ty::Wildcard(Wildcard::Unbounded) => {}
            Ty::Wildcard(Wildcard::Extends(b)) => match arg {
                Ty::Wildcard(Wildcard::Extends(a)) => {
                    s.work.push(Constraint::Sub((**a).clone(), (**b).clone()))
                }
                Ty::Wildcard(Wildcard::Unbounded | Wildcard::Super(_)) => {
                    let object = Ty::object(self.db, self.platform);
                    s.work.push(Constraint::Eq(object, (**b).clone()));
                }
                // no unchecked conversion inside type arguments
                Ty::Class(..)
                    if matches!(&**b, Ty::Class(c, args) if !args.is_empty()
                    && find_super_keeping_raw(self.db, self.platform, arg, *c).is_some_and(|t| t.type_args().is_empty())) =>
                {
                    s.fail();
                }
                _ => s.work.push(Constraint::Sub(arg.clone(), (**b).clone())),
            },
            Ty::Wildcard(Wildcard::Super(b)) => match arg {
                Ty::Wildcard(Wildcard::Super(a)) => {
                    s.work.push(Constraint::Sub((**b).clone(), (**a).clone()))
                }
                // nothing but null is below a captured variable without a lower bound
                Ty::Wildcard(Wildcard::Unbounded | Wildcard::Extends(_)) => s.fail(),
                Ty::Wildcard(Wildcard::Capture { lower: Some(l), .. }) => {
                    s.work.push(Constraint::Sub((**b).clone(), (**l).clone()))
                }
                _ => s.work.push(Constraint::Sub((**b).clone(), arg.clone())),
            },
            _ => s.work.push(Constraint::Eq(arg.clone(), by.clone())),
        }
    }

    fn reduce_eq(&mut self, s: &mut BoundSet, a: &Ty, b: &Ty) {
        let db = self.db;
        if a == b || same_capture(a, b) {
            return;
        }
        if matches!(a, Ty::Unknown) {
            return s.taint(b);
        }
        if matches!(b, Ty::Unknown) {
            return s.taint(a);
        }
        for (x, y) in [(a, b), (b, a)] {
            // `?` is `? extends Object`
            if let (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Extends(bound))) =
                (x, y)
            {
                s.work.push(Constraint::Eq(
                    (**bound).clone(),
                    Ty::object(db, self.platform),
                ));
                return;
            }
        }
        for (x, y) in [(a, b), (b, a)] {
            if let Ty::TypeParam(v) = x {
                if is_var(*v) {
                    if y.is_primitive() {
                        return s.fail();
                    }
                    return self.add_bound(s, *v, BoundKind::Eq, y.clone());
                }
            }
        }
        match (a, b) {
            (Ty::Class(c, xs), Ty::Class(d, ys)) if crate::subtype::same_class(db, *c, *d) => {
                if xs.len() == ys.len() {
                    for (x, y) in xs.iter().zip(ys.iter()) {
                        s.work.push(Constraint::Eq(x.clone(), y.clone()));
                    }
                } else {
                    s.fail();
                }
            }
            (Ty::Array(x), Ty::Array(y)) => {
                s.work.push(Constraint::Eq((**x).clone(), (**y).clone()))
            }
            (Ty::Wildcard(Wildcard::Extends(x)), Ty::Wildcard(Wildcard::Extends(y)))
            | (Ty::Wildcard(Wildcard::Super(x)), Ty::Wildcard(Wildcard::Super(y))) => {
                s.work.push(Constraint::Eq((**x).clone(), (**y).clone()));
            }
            _ => {
                if self.foreign_in(s, a) || self.foreign_in(s, b) {
                    s.doubt = true;
                    return;
                }
                let has_param = crate::method_resolution::mentions_type_param;
                let same = !has_param(a)
                    && !has_param(b)
                    && is_subtype(db, self.platform, a, b)
                    && is_subtype(db, self.platform, b, a);
                if !(proper(a) && proper(b) && same) {
                    s.doubt |=
                        !self.certainly_incompatible(a, b) && !self.certainly_incompatible(b, a);
                    s.fail();
                }
            }
        }
    }

    pub(super) fn add_bound(&mut self, s: &mut BoundSet, v: TypeParamId, kind: BoundKind, ty: Ty) {
        if ty == Ty::TypeParam(v) {
            return;
        }
        if ty.contains_unknown() {
            s.doubt = true;
            // an upper bound known in part takes nothing away from what the variable holds
            if kind != BoundKind::Upper || ty.is_unknown() {
                s.tainted.insert(v);
                s.taint(&ty);
            }
            if ty.is_unknown() {
                return;
            }
        }
        if s.solved.contains(&v) {
            let sol = s.sol.get(v).cloned().unwrap_or(Ty::Unknown);
            s.work.push(match kind {
                BoundKind::Eq => Constraint::Eq(sol, ty),
                BoundKind::Lower => Constraint::Sub(ty, sol),
                BoundKind::Upper => Constraint::Sub(sol, ty),
            });
            return;
        }
        let b = s.bounds.entry(v).or_default();
        let list = match kind {
            BoundKind::Eq => &mut b.eq,
            BoundKind::Lower => &mut b.lower,
            BoundKind::Upper => &mut b.upper,
        };
        if list.contains(&ty) {
            return;
        }
        list.push(ty.clone());
        let b = b.clone();
        match kind {
            BoundKind::Eq => {
                for e in b.eq.iter().filter(|e| **e != ty) {
                    s.work.push(Constraint::Eq(e.clone(), ty.clone()));
                }
                for l in &b.lower {
                    s.work.push(Constraint::Sub(l.clone(), ty.clone()));
                }
                for u in &b.upper {
                    s.work.push(Constraint::Sub(ty.clone(), u.clone()));
                }
            }
            BoundKind::Lower => {
                for e in &b.eq {
                    s.work.push(Constraint::Sub(ty.clone(), e.clone()));
                }
                for u in &b.upper {
                    s.work.push(Constraint::Sub(ty.clone(), u.clone()));
                }
            }
            BoundKind::Upper => {
                for e in &b.eq {
                    s.work.push(Constraint::Sub(e.clone(), ty.clone()));
                }
                for l in &b.lower {
                    s.work.push(Constraint::Sub(l.clone(), ty.clone()));
                }
                // two parameterizations of one generic class among the upper bounds
                let object = Ty::object(self.db, self.platform);
                for u in b
                    .upper
                    .iter()
                    .filter(|u| **u != ty && **u != object && ty != object)
                {
                    let pair = [u.clone(), ty.clone()];
                    for class in
                        crate::subtype::minimal_common_supertypes(self.db, self.platform, &pair)
                            .unwrap_or_default()
                    {
                        let [one, two] = pair
                            .each_ref()
                            .map(|t| find_super_keeping_raw(self.db, self.platform, t, class));
                        let (Some(one), Some(two)) = (one, two) else {
                            continue;
                        };
                        for (x, y) in one.type_args().iter().zip(two.type_args()) {
                            if !matches!(x, Ty::Wildcard(w) if !matches!(w, Wildcard::Capture { .. }))
                                && !matches!(y, Ty::Wildcard(w) if !matches!(w, Wildcard::Capture { .. }))
                            {
                                s.work.push(Constraint::Eq(x.clone(), y.clone()));
                            }
                        }
                    }
                }
            }
        }
        // the mirror bound of the other variable
        if let Ty::TypeParam(w) = &ty {
            if is_var(*w) {
                let me = Ty::TypeParam(v);
                let mirror = match kind {
                    BoundKind::Eq => BoundKind::Eq,
                    BoundKind::Lower => BoundKind::Upper,
                    BoundKind::Upper => BoundKind::Lower,
                };
                self.add_bound(s, *w, mirror, me);
            }
        }
    }

    pub(super) fn resolve(&mut self, s: &mut BoundSet, wanted: &[TypeParamId]) {
        loop {
            self.run(s);
            if s.failed {
                return;
            }
            // the variables that the wanted ones depend on
            let mut open: Vec<TypeParamId> = Vec::new();
            let mut stack: Vec<TypeParamId> = wanted.to_vec();
            while let Some(v) = stack.pop() {
                if s.solved.contains(&v) || open.contains(&v) {
                    continue;
                }
                open.push(v);
                stack.extend(s.captured_vars(v));
                if let Some(b) = s.bounds.get(&v) {
                    for t in b.eq.iter().chain(&b.lower).chain(&b.upper) {
                        stack.extend(vars_of(t));
                    }
                }
            }
            if open.is_empty() {
                return;
            }
            // a smallest set of variables that depend on no others (JLS 18.4)
            let closure = |v: TypeParamId| {
                let mut seen = vec![v];
                let mut i = 0;
                while let Some(v) = seen.get(i).copied() {
                    let b = s.bounds.get(&v);
                    for w in s.captured_vars(v) {
                        if !seen.contains(&w) && !s.solved.contains(&w) {
                            seen.push(w);
                        }
                    }
                    for t in b
                        .into_iter()
                        .flat_map(|b| b.eq.iter().chain(&b.lower).chain(&b.upper))
                    {
                        for w in vars_of(t) {
                            if !seen.contains(&w) && !s.solved.contains(&w) {
                                seen.push(w);
                            }
                        }
                    }
                    i += 1;
                }
                seen
            };
            if open.len() > 1 {
                if let Some(least) = open.iter().map(|v| closure(*v)).min_by_key(Vec::len) {
                    open = least;
                }
            }
            open.sort_by_key(|v| s.order.iter().position(|o| o == v));
            let around: Vec<TypeParamId> = open
                .iter()
                .copied()
                .filter(|v| {
                    s.bounds[v]
                        .upper
                        .iter()
                        .any(|t| vars_of(t).iter().any(|w| open.contains(w)))
                })
                .collect();
            let given =
                |v: &TypeParamId| s.bounds[v].eq.iter().chain(&s.bounds[v].lower).any(proper);
            // several lower bounds may have no common supertype below an upper bound
            let object = Ty::object(self.db, self.platform);
            let several = |v: &TypeParamId| {
                s.bounds[v].lower.len() > 1 && s.bounds[v].upper.iter().any(|u| *u != object)
            };
            let retry = if around.is_empty() {
                open.iter().any(several)
            } else {
                !around.iter().any(given)
            };
            let before = retry.then(|| s.clone());
            self.resolve_set(s, open.clone());
            if let Some(before) = before.filter(|_| s.failed) {
                // javac takes fresh type variables for those bounded by another one, and the upper bounds
                // of the rest (JLS 18.4)
                *s = before;
                s.doubt |= !around.is_empty();
                for v in open {
                    let value = if around.contains(&v) {
                        s.tainted.insert(v);
                        Ty::Unknown
                    } else {
                        let lower = s
                            .bounds
                            .get_mut(&v)
                            .map(|b| std::mem::take(&mut b.lower))
                            .unwrap_or_default();
                        let value = self.instantiate(s, v);
                        if let Some(b) = s.bounds.get_mut(&v) {
                            b.lower = lower;
                        }
                        value
                    };
                    self.fix(s, v, value);
                }
            }
        }
    }

    /// Resolve variables that depend on no others but themselves.
    fn resolve_set(&mut self, s: &mut BoundSet, mut open: Vec<TypeParamId>) {
        loop {
            self.run(s);
            open.retain(|v| !s.solved.contains(v));
            if s.failed || open.is_empty() {
                return;
            }
            self.spread_unknown(s, &open);
            // the steps of javac: variables with a proper equality, then those with a proper lower bound, then
            // all that can be chosen at all
            let ready = |v: &TypeParamId, step: u8| {
                let b = &s.bounds[v];
                let structured = b.eq.iter().any(|t| !matches!(t, Ty::TypeParam(_)));
                match step {
                    0 => b.eq.iter().any(proper),
                    1 => b.lower.iter().any(proper) && !structured,
                    2 => {
                        !structured
                            && (b.upper.iter().any(proper)
                                || b.eq.is_empty() && b.lower.is_empty() && b.upper.is_empty())
                    }
                    _ => true,
                }
            };
            let Some(chosen) = (0..4)
                .map(|step| {
                    open.iter()
                        .copied()
                        .filter(|v| ready(v, step))
                        .collect::<Vec<_>>()
                })
                .find(|c| !c.is_empty())
            else {
                return;
            };
            let last = !chosen
                .iter()
                .any(|v| ready(v, 0) || ready(v, 1) || ready(v, 2));
            let mut values = Vec::new();
            for v in chosen.into_iter().take(if last { 1 } else { usize::MAX }) {
                // it gets the value of the variable it equals
                if s.bounds[&v]
                    .eq
                    .iter()
                    .any(|e| values.iter().any(|(w, _)| *e == Ty::TypeParam(*w)))
                {
                    continue;
                }
                let value = self.instantiate(s, v);
                if let Ty::Intersection(parts) = &value {
                    // two classes have no greatest lower bound (JLS 5.1.10)
                    let classes = parts.iter().filter(|p| match p {
                        Ty::Class(c, _) => {
                            !hir_def::class_header(self.db, *c).is_some_and(|d| d.is_interface())
                        }
                        Ty::TypeParam(_) | Ty::Array(_) => true,
                        _ => false,
                    });
                    if s.bounds[&v].lower.is_empty() && classes.count() > 1 {
                        return s.fail();
                    }
                }
                values.push((v, value));
            }
            for (v, value) in values {
                self.fix(s, v, value);
            }
        }
    }

    /// What accepts a variable of an unknown type is not known either.
    fn spread_unknown(&self, s: &mut BoundSet, open: &[TypeParamId]) {
        loop {
            let unknown = |t: &Ty| {
                matches!(t, Ty::TypeParam(w) if s.tainted.contains(w) || s.unseen.contains(w)
                    && s.bounds.get(w).is_some_and(|b| !b.eq.iter().chain(&b.lower).any(proper)))
            };
            let more = open.iter().copied().find(|v| {
                let b = &s.bounds[v];
                !s.tainted.contains(v) && b.eq.iter().chain(&b.lower).any(unknown)
            });
            let Some(v) = more else { return };
            s.tainted.insert(v);
        }
    }

    fn instantiate(&mut self, s: &BoundSet, v: TypeParamId) -> Ty {
        let b = &s.bounds[&v];
        if let Some(e) =
            b.eq.iter()
                .find(|t| proper(t) && !t.contains_unknown())
                .or_else(|| b.eq.iter().find(|t| proper(t)))
        {
            return e.clone();
        }
        if s.tainted.contains(&v) {
            return Ty::Unknown;
        }
        if let [only @ Ty::Wildcard(Wildcard::Capture { lower: Some(_), .. })] = b.lower.as_slice()
        {
            return only.clone();
        }
        let lower: Vec<Ty> = b
            .lower
            .iter()
            .filter(|t| proper(t))
            .map(|t| self.readable(t))
            .collect();
        if !lower.is_empty() {
            return self.whole_lub(&lower, 0);
        }
        if s.open_ended || s.unseen.contains(&v) {
            return Ty::Unknown;
        }
        // JLS 18.4: what is thrown is unchecked when its bounds allow it
        if s.thrown.contains(&v)
            && b.upper.iter().filter(|u| proper(u)).all(|u| {
                matches!(
                    u.as_class()
                        .map(|c| c.binary_name(self.db).to_string())
                        .as_deref(),
                    Some(
                        "java/lang/Object"
                            | "java/lang/Throwable"
                            | "java/lang/Exception"
                            | "java/lang/RuntimeException"
                    )
                )
            })
        {
            return Ty::well_known(self.db, self.platform, "java/lang/RuntimeException");
        }
        let mut upper: Vec<Ty> = Vec::new();
        let bounds: Vec<Ty> = b.upper.iter().filter(|t| proper(t)).map(|t| match t {
            // a captured variable and a class: what is below both is below its lower bound
            Ty::Wildcard(Wildcard::Capture { lower: Some(l), .. }) if b.upper.iter().any(|o| o != t && matches!(o, Ty::Class(c, _) if &*c.binary_name(self.db) != "java/lang/Object")) => (**l).clone(),
            t => t.clone(),
        }).collect();
        for u in &bounds {
            if upper.iter().any(|x| self.below(x, u)) {
                continue;
            }
            upper.retain(|x| !self.below(u, x));
            upper.push(u.clone());
        }
        if b.upper.iter().any(|t| !proper(t)) && upper.is_empty() {
            // a fresh type variable that satisfies the bounds on itself (JLS 18.4), shown as `?` in them
            let mut itself = Subst::empty();
            itself.set(v, Ty::Wildcard(Wildcard::Unbounded));
            return match b.upper.as_slice() {
                [bound @ Ty::Class(..)]
                    if b.eq.is_empty() && b.lower.is_empty() && proper(&bound.subst(&itself)) =>
                {
                    Ty::Wildcard(Wildcard::Capture {
                        upper: std::sync::Arc::new(bound.subst(&itself)),
                        lower: None,
                        id: 0,
                    })
                }
                _ => Ty::Unknown,
            };
        }
        match upper.len() {
            0 => Ty::object(self.db, self.platform),
            1 => upper.remove(0),
            _ => Ty::Intersection(upper.into()),
        }
    }

    pub(super) fn fix(&mut self, s: &mut BoundSet, v: TypeParamId, value: Ty) {
        s.sol.set(v, value.clone());
        s.solved.insert(v);
        let old = s.bounds.remove(&v).unwrap_or_default();
        if !value.is_unknown() {
            // chosen from its upper bounds alone: javac takes a fresh variable that satisfies a bound on
            // itself (JLS 18.4)
            let free = old.eq.is_empty() && old.lower.is_empty();
            for t in old.eq {
                s.work.push(Constraint::Eq(value.clone(), t));
            }
            for t in old.lower {
                s.work.push(Constraint::Sub(t, value.clone()));
            }
            for t in old.upper {
                if !(free && vars_of(&t).contains(&v)) {
                    s.work.push(Constraint::Sub(value.clone(), t));
                }
            }
        } else {
            for t in old.eq.iter().chain(&old.lower).chain(&old.upper) {
                s.taint(t);
            }
        }
        let mut one = Subst::empty();
        one.set(v, value);
        let mut changed = Vec::new();
        let others: Vec<TypeParamId> = s.bounds.keys().copied().collect();
        for w in others {
            let Some(b) = s.bounds.get_mut(&w) else {
                continue;
            };
            // the bounds that do not name it have met each other already
            for (kind, list) in [
                (BoundKind::Eq, &mut b.eq),
                (BoundKind::Lower, &mut b.lower),
                (BoundKind::Upper, &mut b.upper),
            ] {
                list.retain(|t| {
                    let names = t.mentions_params_where(&|p| p == v);
                    if names {
                        changed.push((w, kind, t.subst(&one)));
                    }
                    !names
                });
            }
        }
        for (w, kind, t) in changed {
            self.add_bound(s, w, kind, t);
        }
    }

    /// JLS 4.10.4 with the type arguments kept: lub(Map<A, S>, Map<B, S>) is Map<? extends lub(A, B), S>
    /// `is_subtype` takes anything for a type variable; here a type variable is a type of its own.
    fn below(&mut self, sub: &Ty, sup: &Ty) -> bool {
        let has_param = crate::method_resolution::mentions_type_param;
        if !has_param(sub) && !has_param(sup) {
            return is_subtype(self.db, self.platform, sub, sup);
        }
        let mut s = BoundSet::default();
        s.work.push(Constraint::Sub(sub.clone(), sup.clone()));
        self.run(&mut s);
        !s.failed && !s.unchecked && !s.doubt
    }

    pub(in crate::infer) fn whole_lub(&mut self, tys: &[Ty], depth: u32) -> Ty {
        let (db, platform) = (self.db, self.platform);
        // with a raw type the upper bound is raw as well
        let as_raw = |ty: &Ty, top: &Ty| match top {
            Ty::Class(class, args) if !args.is_empty() => {
                find_super_keeping_raw(db, platform, ty, *class)
                    .is_some_and(|t| t.type_args().is_empty())
            }
            _ => false,
        };
        if let Some(top) = tys
            .iter()
            .find(|top| tys.iter().all(|ty| self.below(ty, top) && !as_raw(ty, top)))
        {
            return top.clone();
        }
        let tys: Vec<Ty> = tys
            .iter()
            .map(|t| match t {
                Ty::Wildcard(_) => t.upper_bound(db, self.platform),
                t => t.clone(),
            })
            .collect();
        if let Some(elements) = crate::subtype::reference_elements(&tys) {
            return match self.whole_lub(&elements, depth) {
                Ty::Unknown => Ty::Unknown,
                element => Ty::array(element),
            };
        }
        let Some(classes) = crate::subtype::minimal_common_supertypes(db, platform, &tys) else {
            return Ty::Unknown;
        };
        let parts: Vec<Ty> = classes
            .into_iter()
            .map(|class| {
                let lifted: Vec<Ty> = tys
                    .iter()
                    .filter_map(|t| find_super_keeping_raw(db, self.platform, t, class))
                    .collect();
                let n = lifted.first().map_or(0, |t| t.type_args().len());
                if n == 0
                    || lifted.len() != tys.len()
                    || lifted.iter().any(|t| t.type_args().len() != n)
                {
                    return Ty::class(class);
                }
                let args: Vec<Ty> = (0..n)
                    .map(|i| {
                        let column: Vec<Ty> =
                            lifted.iter().map(|t| t.type_args()[i].clone()).collect();
                        if column
                            .iter()
                            .all(|t| crate::subtype::same_type(db, platform, t, &column[0]))
                        {
                            return column[0].clone();
                        }
                        if depth >= 2
                            || column.iter().any(|t| {
                                matches!(t, Ty::Wildcard(Wildcard::Super(_) | Wildcard::Unbounded))
                            })
                        {
                            return Ty::Wildcard(Wildcard::Unbounded);
                        }
                        let uppers: Vec<Ty> = column
                            .iter()
                            .map(|t| t.upper_bound(db, self.platform))
                            .collect();
                        match self.whole_lub(&uppers, depth + 1) {
                            Ty::Unknown => Ty::Wildcard(Wildcard::Unbounded),
                            bound => Ty::Wildcard(Wildcard::Extends(std::sync::Arc::new(bound))),
                        }
                    })
                    .collect();
                Ty::class_with_args(class, args)
            })
            .collect();
        match parts.len() {
            0 => Ty::object(db, self.platform),
            1 => parts.into_iter().next().unwrap_or_default(),
            _ => Ty::Intersection(parts.into()),
        }
    }

    pub(super) fn depends_on(&self, s: &BoundSet, v: TypeParamId, on: &[TypeParamId]) -> bool {
        let mut seen = FxHashSet::default();
        let mut stack = vec![v];
        while let Some(v) = stack.pop() {
            if !seen.insert(v) {
                continue;
            }
            if on.contains(&v) {
                return true;
            }
            stack.extend(s.captured_vars(v));
            if let Some(b) = s.bounds.get(&v) {
                if b.eq.iter().any(proper) {
                    continue;
                }
                stack.extend(
                    b.eq.iter()
                        .chain(&b.lower)
                        .chain(&b.upper)
                        .flat_map(vars_of),
                );
            }
        }
        false
    }

    /// The type of a value whose type is a type variable captured from a wildcard.
    pub(super) fn readable(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Wildcard(_) => ty.upper_bound(self.db, self.platform),
            other => other.clone(),
        }
    }

    fn foreign_in(&self, s: &BoundSet, t: &Ty) -> bool {
        t.mentions_params_where(&|p| {
            !is_var(p) && !s.fixed.contains(&p.owner) && !self.type_param_in_scope(p)
        })
    }

    pub(super) fn foreign(&self, t: &Ty) -> bool {
        t.mentions_params_where(&|p| !is_var(p) && !self.type_param_in_scope(p))
    }
}
