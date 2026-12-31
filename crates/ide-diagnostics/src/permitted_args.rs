//! Whether a permitted subtype can hold a value of a parameterized sealed type (JLS 14.11.1.1):
//! `record Text(String s) implements Expr<String>` is never an `Expr<Integer>`.

use base_db::Db;
use hir::{
    class_header, find_super_keeping_raw, is_subtype, type_param_bounds_from, ClassId,
    GenericOwner, Platform, Ty, TypeParamId, Wildcard,
};

use crate::{
    hierarchy_is_resolved,
    typeck::{invalid_wildcard_upper, wildcard_bound_certain},
};

/// `formals` are the type arguments that `sub` gives to the sealed type, in terms of its own type
/// parameters, and `actuals` those of the matched value. Returns `true` only when no type
/// arguments of `sub` make the two agree.
pub(crate) fn exclude(
    db: &dyn Db,
    platform: Platform,
    sub: ClassId,
    formals: &[Ty],
    actuals: &[Ty],
) -> bool {
    let mut matcher = Matcher {
        db,
        platform,
        sub: Some(sub),
        bindings: Vec::new(),
        budget: 256,
    };
    formals.len() == actuals.len()
        && formals
            .iter()
            .zip(actuals)
            .any(|(formal, actual)| matcher.differs(formal, actual))
}

struct Matcher<'db> {
    db: &'db dyn Db,
    platform: Platform,
    /// The class whose type parameters can still be chosen; `None` when both sides are fixed
    sub: Option<ClassId>,
    bindings: Vec<(TypeParamId, Ty)>,
    /// Types can be recursive or grow exponentially through substitution: nothing is concluded
    /// after this many steps
    budget: u32,
}

impl Matcher<'_> {
    /// No type is both `formal` and `actual`, where a wildcard or a type variable in `actual`
    /// stands for any type within its bounds.
    fn differs(&mut self, formal: &Ty, actual: &Ty) -> bool {
        if self.budget == 0 {
            return false;
        }
        self.budget -= 1;
        match (formal, actual) {
            (Ty::TypeParam(param), _)
                if self
                    .sub
                    .is_some_and(|sub| param.owner == GenericOwner::Class(sub)) =>
            {
                self.bind(*param, actual)
            }
            // javac still asks for the subtype when the type variable has several bounds
            (Ty::Class(..) | Ty::Array(_), Ty::TypeParam(param)) => {
                match type_param_bounds_from(self.db, self.platform, *param).as_slice() {
                    [bound] => self.outside(formal, bound),
                    _ => false,
                }
            }
            (
                Ty::Class(..) | Ty::Array(_),
                Ty::Wildcard(Wildcard::Extends(upper) | Wildcard::Capture { upper, .. }),
            ) => self.outside(formal, upper),
            (Ty::Class(..) | Ty::Array(_), Ty::Wildcard(Wildcard::Super(lower))) => {
                self.outside(lower, formal)
            }
            (Ty::Class(a, formals), Ty::Class(b, actuals)) => {
                if !self.has_own_args(*a, formals) || !self.has_own_args(*b, actuals) {
                    return false;
                }
                let (raw_a, raw_b) = (Ty::class(*a), Ty::class(*b));
                !(is_subtype(self.db, self.platform, &raw_a, &raw_b)
                    && is_subtype(self.db, self.platform, &raw_b, &raw_a))
                    || self.any_differs(formals, actuals)
            }
            (Ty::Array(a), Ty::Array(b)) => match (&**a, &**b) {
                (Ty::Primitive(a), Ty::Primitive(b)) => a != b,
                (Ty::Primitive(_), Ty::Class(..) | Ty::Array(_))
                | (Ty::Class(..) | Ty::Array(_), Ty::Primitive(_)) => true,
                (a, b) => self.differs(a, b),
            },
            (Ty::Class(..), Ty::Array(_)) | (Ty::Array(_), Ty::Class(..)) => true,
            _ => false,
        }
    }

    fn any_differs(&mut self, formals: &[Ty], actuals: &[Ty]) -> bool {
        formals.len() == actuals.len()
            && formals
                .iter()
                .zip(actuals)
                .any(|(formal, actual)| self.differs(formal, actual))
    }

    /// Not a raw type, and no type arguments of an enclosing class: those may belong to another
    /// class with the same name.
    fn has_own_args(&self, class: ClassId, args: &[Ty]) -> bool {
        class_header(self.db, class).is_some_and(|data| data.type_params.len() == args.len())
    }

    /// The type parameter of the subtype has to be `actual`: `true` if it already is another type,
    /// or if `actual` is not within its bounds. Like javac, doesn't compare the bound of
    /// `? extends String` with that of the type parameter.
    fn bind(&mut self, param: TypeParamId, actual: &Ty) -> bool {
        let known: Vec<Ty> = self
            .bindings
            .iter()
            .filter(|(p, _)| *p == param)
            .map(|(_, ty)| ty.clone())
            .collect();
        let sub = self.sub.take();
        let conflict = known.iter().any(|known| {
            if known.is_wildcard() {
                self.differs(actual, known)
            } else {
                self.differs(known, actual)
            }
        });
        self.sub = sub;
        if conflict {
            return true;
        }
        self.bindings.push((param, actual.clone()));
        type_param_bounds_from(self.db, self.platform, param)
            .iter()
            .any(|bound| match actual {
                Ty::Class(..) | Ty::Array(_) => self.outside(actual, bound),
                Ty::Wildcard(Wildcard::Super(lower)) => self.outside(lower, bound),
                Ty::TypeParam(actual) => type_param_bounds_from(self.db, self.platform, *actual)
                    .iter()
                    .any(|upper| self.disjoint_bounds(upper, bound)),
                _ => false,
            })
    }

    /// No type is a subtype of both. The type arguments of a bound that mentions type variables
    /// aren't compared.
    fn disjoint_bounds(&self, a: &Ty, b: &Ty) -> bool {
        let known = |ty: &Ty| match ty {
            Ty::Class(class, _) if mentions_type_param(ty) => Ty::class(*class),
            ty => ty.clone(),
        };
        let (a, b) = (known(a), known(b));
        wildcard_bound_certain(self.db, &a)
            && wildcard_bound_certain(self.db, &b)
            && invalid_wildcard_upper(self.db, self.platform, &a, &b)
    }

    /// `ty` is not a subtype of `bound`, whatever the type parameters in it are.
    fn outside(&mut self, ty: &Ty, bound: &Ty) -> bool {
        if self.budget == 0 {
            return false;
        }
        self.budget -= 1;
        match (ty, bound) {
            (_, Ty::Intersection(parts)) => parts.iter().any(|part| self.outside(ty, part)),
            (Ty::Class(..) | Ty::Array(_), Ty::TypeParam(param)) => {
                type_param_bounds_from(self.db, self.platform, *param)
                    .iter()
                    .any(|bound| self.outside(ty, bound))
            }
            (Ty::Class(class, _), Ty::Class(target, args)) => {
                if !hierarchy_is_resolved(self.db, *class) {
                    return false;
                }
                let Some(sup) = find_super_keeping_raw(self.db, self.platform, ty, *target) else {
                    return true;
                };
                self.has_own_args(*target, args)
                    && !mentions_type_param(bound)
                    && self.any_differs(sup.type_args(), args)
            }
            (Ty::Class(..), Ty::Array(_)) => true,
            (Ty::Array(_), Ty::Class(class, _)) => !matches!(
                &*class.binary_name(self.db),
                "java/lang/Object" | "java/lang/Cloneable" | "java/io/Serializable"
            ),
            (Ty::Array(a), Ty::Array(b)) => match (&**a, &**b) {
                (Ty::Primitive(a), Ty::Primitive(b)) => a != b,
                (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => true,
                (a, b) => self.outside(a, b),
            },
            _ => false,
        }
    }
}

fn mentions_type_param(ty: &Ty) -> bool {
    ty.mentions_params_where(&|_| true)
}
