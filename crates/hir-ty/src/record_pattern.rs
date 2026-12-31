//! The type of a record pattern that leaves out the type arguments of a generic record (JLS 18.5.5):
//! `case Ok(var value)` on a `Result<String>` is `Ok<String>`.

use base_db::Db;
use hir_def::{class_data, class_header, ClassId, FieldId, GenericOwner, Platform, TypeParamId};

use crate::{
    infer::expr::call_inference::projected,
    lower::{field_ty_from, this_ty, type_param_bounds_from},
    subtype::{find_super_keeping_raw, same_class},
    ty::{Subst, Ty, Wildcard},
};

/// The types of the components of `record`, in declaration order, in a pattern with the type
/// arguments `args` that is matched against a value of type `matched`. Without `args` they are
/// inferred: `v` in `Box<String> b instanceof Box(var v)` is a `String`.
pub fn record_component_types(
    db: &dyn Db,
    platform: Platform,
    matched: &Ty,
    record: ClassId,
    args: &[Ty],
) -> Vec<Ty> {
    let Some(data) = class_data(db, record) else {
        return Vec::new();
    };
    let inferred;
    let args = if args.is_empty() {
        inferred = infer_record_type_args(db, platform, matched, record);
        &inferred
    } else {
        args
    };
    let raw = args.is_empty() && !data.type_params.is_empty();
    let subst = Subst::for_member_access(db, platform, record, args);
    data.fields
        .iter()
        .enumerate()
        .filter(|(_, field)| !field.flags.is_static())
        .map(|(idx, _)| {
            let ty = field_ty_from(
                db,
                platform,
                FieldId {
                    class: record,
                    idx: idx as u32,
                },
            );
            if raw {
                ty.erasure(db, platform)
            } else {
                projected(db, platform, &ty.subst(&subst))
            }
        })
        .collect()
}

/// The type arguments of the generic `record` in a pattern matched against a value of type
/// `matched`. An argument that the type of the value doesn't determine is `?`, and one that can't
/// be inferred here is unknown. Empty when the value has the raw type of the record.
pub fn infer_record_type_args(
    db: &dyn Db,
    platform: Platform,
    matched: &Ty,
    record: ClassId,
) -> Vec<Ty> {
    let count = class_header(db, record).map_or(0, |data| data.type_params.len());
    let own = this_ty(db, record);
    let mut inference = Inference {
        db,
        platform,
        record,
        args: vec![None; count],
    };
    for value in bounds(db, platform, matched) {
        let Ty::Class(class, args) = &value else {
            inference.give_up(&own);
            continue;
        };
        if args.is_empty() && same_class(db, *class, record) {
            return Vec::new();
        }
        // A record is final: without this supertype the pattern is an error, or a class is missing
        let Some(sup) = find_super_keeping_raw(db, platform, &own, *class) else {
            inference.give_up(&own);
            continue;
        };
        let formals = sup.type_args();
        if formals.len() == args.len() {
            inference.unify_all(formals, args);
        } else if !args.is_empty() {
            // Only one of the two names the type arguments of the enclosing class
            inference.give_up(&own);
        }
    }
    inference
        .args
        .into_iter()
        .map(|arg| arg.unwrap_or(Ty::Wildcard(Wildcard::Unbounded)))
        .collect()
}

/// `ty` itself, or the bounds of a type variable, a captured wildcard or an intersection.
fn bounds(db: &dyn Db, platform: Platform, ty: &Ty) -> Vec<Ty> {
    let mut bounds = Vec::new();
    let mut seen = Vec::new();
    let mut stack = vec![ty.clone()];
    while let Some(ty) = stack.pop() {
        match &ty {
            Ty::Intersection(parts) => stack.extend(parts.iter().cloned()),
            Ty::Wildcard(_) => stack.push(ty.upper_bound(db, platform)),
            Ty::TypeParam(param) => {
                if !seen.contains(param) {
                    seen.push(*param);
                    stack.extend(type_param_bounds_from(db, platform, *param).iter().cloned());
                }
            }
            _ => bounds.push(ty),
        }
    }
    bounds
}

struct Inference<'db> {
    db: &'db dyn Db,
    platform: Platform,
    record: ClassId,
    args: Vec<Option<Ty>>,
}

impl Inference<'_> {
    /// Makes `formal`, a type argument that names type parameters of the record, equal to the type
    /// argument `actual` of the value.
    fn unify(&mut self, formal: &Ty, actual: &Ty) {
        match (formal, actual) {
            (Ty::TypeParam(param), _) if self.owns(*param) => self.bind(*param, actual),
            // The captured variable has the supertypes of its bound
            (
                Ty::Class(..),
                Ty::Wildcard(Wildcard::Extends(upper) | Wildcard::Capture { upper, .. }),
            ) => {
                let sup = upper.as_class().and_then(|class| {
                    find_super_keeping_raw(self.db, self.platform, formal, class)
                });
                match sup {
                    Some(sup) if sup.type_args().len() == upper.type_args().len() => {
                        self.unify_all(sup.type_args(), upper.type_args())
                    }
                    _ => self.give_up(formal),
                }
            }
            (_, Ty::Wildcard(Wildcard::Unbounded)) => {}
            (Ty::Class(a, formals), Ty::Class(b, actuals))
                if same_class(self.db, *a, *b) && formals.len() == actuals.len() =>
            {
                for (formal, actual) in formals.iter().zip(actuals.iter()) {
                    // `List<X>` is not `List<?>` for any `X`
                    let exact = !actual.is_wildcard()
                        || matches!(actual, Ty::Wildcard(Wildcard::Capture { .. }));
                    if !exact && !formal.is_wildcard() {
                        self.give_up(formal);
                    } else {
                        self.unify(formal, actual);
                    }
                }
            }
            (Ty::Array(formal), Ty::Array(actual)) => self.unify(formal, actual),
            (Ty::Wildcard(Wildcard::Extends(formal)), Ty::Wildcard(Wildcard::Extends(actual)))
            | (Ty::Wildcard(Wildcard::Super(formal)), Ty::Wildcard(Wildcard::Super(actual))) => {
                self.unify(formal, actual)
            }
            _ => self.give_up(formal),
        }
    }

    fn unify_all(&mut self, formals: &[Ty], actuals: &[Ty]) {
        for (formal, actual) in formals.iter().zip(actuals) {
            self.unify(formal, actual);
        }
    }

    fn owns(&self, param: TypeParamId) -> bool {
        param.owner == GenericOwner::Class(self.record)
    }

    fn bind(&mut self, param: TypeParamId, ty: &Ty) {
        let Some(slot) = self.args.get_mut(param.idx as usize) else {
            return;
        };
        let replace = match slot {
            None | Some(Ty::Wildcard(Wildcard::Unbounded)) => true,
            // An exact type says more than a wildcard
            Some(known) => (known.is_wildcard() || known.is_unknown()) && !ty.is_wildcard(),
        };
        if replace {
            *slot = Some(ty.clone());
        }
    }

    fn give_up(&mut self, formal: &Ty) {
        for (idx, slot) in self.args.iter_mut().enumerate() {
            let param = TypeParamId {
                owner: GenericOwner::Class(self.record),
                idx: idx as u32,
            };
            if slot.is_none() && formal.mentions_params_where(&|p| p == param) {
                *slot = Some(Ty::Unknown);
            }
        }
    }
}
