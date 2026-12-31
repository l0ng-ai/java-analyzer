//! A class cannot inherit different parameterizations of the same generic
//! interface (including raw versus parameterized inheritance, JLS 8.1.5 / 9.1.3).

use std::{collections::VecDeque, sync::Arc};

use base_db::{Db, Workspace};
use hir::{class_header, ClassId, GenericOwner, Platform, Subst, Ty, Wildcard};
use ide_db::overrides::same_ty;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::TextRange;

use crate::{Diagnostic, DiagnosticCode, Severity};

pub(crate) fn diagnose(
    db: &dyn Db,
    platform: Platform,
    class: ClassId,
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    // Object provides no generic superinterfaces. Most classes have at
    // most one other parent, so avoid creating a diagnostic query for them.
    let direct = hir::direct_supers_from(db, platform, class);
    if direct.len() < 2
        || (direct.len() == 2
            && direct
                .iter()
                .any(|id| id.binary_name(db) == "java/lang/Object"))
    {
        return;
    }
    let Some((target, left, right)) =
        conflicting_interfaces(db, base_db::workspace(db), platform, class)
    else {
        return;
    };
    let name = target.binary_name(db).replace('/', ".");
    let left = left.display_qualified(db);
    let right = right.display_qualified(db);
    out.push(Diagnostic {
        range,
        code: DiagnosticCode::InvalidSupertype,
        message: base_db::tr!(
            "`{name}` 不能以不同的类型实参继承：`{left}` 和 `{right}`",
            "`{name}` cannot be inherited with different type arguments: `{left}` and `{right}`"
        ),
        severity: Severity::Error,
        unused: false,
    });
}

/// Keep just the relevant erased identities; this is shared by all children
/// of a parent. Ordinary non-generic hierarchies never need substitution.
#[salsa::tracked(returns(clone))]
fn generic_interfaces(
    db: &dyn Db,
    _ws: Workspace,
    platform: Platform,
    class: ClassId,
) -> Arc<Vec<ClassId>> {
    Arc::new(
        std::iter::once(class)
            .chain(hir::all_supers_from(db, platform, class).iter().copied())
            .filter(|&id| {
                class_header(db, id).is_some_and(|d| d.is_interface() && !d.type_params.is_empty())
            })
            .collect(),
    )
}

#[salsa::tracked(returns(clone))]
fn conflicting_interfaces(
    db: &dyn Db,
    ws: Workspace,
    platform: Platform,
    class: ClassId,
) -> Option<(ClassId, Ty, Ty)> {
    let direct = hir::direct_supers_from(db, platform, class);
    if direct.len() < 2 {
        return None;
    }

    // Only compare a generic interface that is reachable from two distinct
    // immediate parents. Comparing declarations by name or using the usual
    // all-super-types traversal would lose the second instantiation.
    let mut first_parent = FxHashMap::default();
    for &parent in direct.iter() {
        for &target in generic_interfaces(db, ws, platform, parent).iter() {
            let previous = *first_parent.entry(target).or_insert(parent);
            if previous == parent {
                continue;
            }
            let supers = hir::class_supertypes_from(db, platform, class);
            let Some(first_ty) = supers.iter().find(|ty| ty.as_class() == Some(previous)) else {
                continue;
            };
            let Some(second_ty) = supers.iter().find(|ty| ty.as_class() == Some(parent)) else {
                continue;
            };
            let Some(left) = project_interface(db, platform, first_ty, target) else {
                continue;
            };
            let Some(right) = project_interface(db, platform, second_ty, target) else {
                continue;
            };
            if left.as_class() != Some(target)
                || right.as_class() != Some(target)
                || same_ty(db, platform, &left, &right)
            {
                continue;
            }
            // Only do the more expensive reliability checks on a possible
            // conflict. Incomplete or ambiguous classpaths must not create
            // errors on otherwise valid code.
            if reliable_argument(db, platform, class, &left)
                && reliable_argument(db, platform, class, &right)
                && reliable_hierarchy(db, platform, class)
            {
                return Some((target, left, right));
            }
        }
    }
    None
}

/// Preserve erasure along the entire superinterface path of a raw type.
/// Even a non-generic bridge such as `Raw<T> extends Fixed`,
/// `Fixed extends G<String>`, yields raw `G` when inherited through `Raw`.
/// The normal member lookup projection does not carry this path property.
fn project_interface(db: &dyn Db, platform: Platform, parent: &Ty, target: ClassId) -> Option<Ty> {
    let mut queue = VecDeque::from([(parent.clone(), false)]);
    let mut seen = FxHashSet::default();
    while let Some((current, erased)) = queue.pop_front() {
        let Ty::Class(class, args) = &current else {
            continue;
        };
        let count = class_header(db, *class)?.type_params.len();
        let erased = erased || (args.is_empty() && count != 0);
        if *class == target {
            return Some(if erased { Ty::class(target) } else { current });
        }
        if !seen.insert(*class) {
            continue;
        }
        let supers = hir::class_supertypes_from(db, platform, *class);
        if erased {
            queue.extend(
                supers
                    .iter()
                    .filter_map(|ty| ty.as_class().map(|id| (Ty::class(id), true))),
            );
        } else if args.is_empty() {
            queue.extend(supers.iter().cloned().map(|ty| (ty, false)));
        } else {
            let subst = Subst::for_class(db, platform, *class, args);
            queue.extend(supers.iter().map(|ty| (ty.subst(&subst), false)));
        }
    }
    None
}

fn reliable_class(db: &dyn Db, platform: Platform, class: ClassId) -> bool {
    !hir::has_copies(db, platform, &class.binary_name(db))
        && !hir::has_versioned_copy(db, class)
        && class_header(db, class).is_some_and(|data| {
            // Omitted enclosing-instance arguments are not reliably
            // represented in all paths; don't prove conflicts through them.
            (data.outer.is_none() || data.flags.is_static())
                && !data.annotations.iter().any(|a| a.contains("lombok"))
        })
}

fn reliable_hierarchy(db: &dyn Db, platform: Platform, root: ClassId) -> bool {
    if !crate::hierarchy_is_resolved(db, root) {
        return false;
    }
    std::iter::once(root)
        .chain(hir::all_supers_from(db, platform, root).iter().copied())
        .all(|class| {
            reliable_class(db, platform, class)
                && hir::class_supertypes_from(db, platform, class)
                    .iter()
                    .all(|ty| {
                        let Ty::Class(parent, args) = ty else {
                            return false;
                        };
                        // Reject malformed arities instead of relying on the
                        // substitution fallback, and avoid cycles.
                        !ty.contains_unknown()
                            && class_header(db, *parent).is_some_and(|data| {
                                args.is_empty() || args.len() == data.type_params.len()
                            })
                            && !hir::all_supers_from(db, platform, *parent).contains(&class)
                    })
        })
}

fn reliable_argument(db: &dyn Db, platform: Platform, root: ClassId, ty: &Ty) -> bool {
    match ty {
        Ty::Class(id, args) => {
            reliable_class(db, platform, *id)
                && class_header(db, *id)
                    .is_some_and(|data| args.is_empty() || args.len() == data.type_params.len())
                && args
                    .iter()
                    .all(|arg| reliable_argument(db, platform, root, arg))
        }
        // Root type parameters are rigid identities, not inference variables.
        Ty::TypeParam(param) => param.owner == GenericOwner::Class(root),
        Ty::Array(element) => {
            matches!(**element, Ty::Primitive(_)) || reliable_argument(db, platform, root, element)
        }
        Ty::Wildcard(Wildcard::Unbounded) => true,
        Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
            reliable_argument(db, platform, root, bound)
        }
        _ => false,
    }
}
