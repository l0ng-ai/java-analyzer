//! 子类型、可赋值性与父类型遍历（JLS §4.10、§5）。
//!
//! 这里的判断在遇到 `Unknown` 或尚未推断出的类型参数时一律从宽：
//! 宁可漏报，不可误报。

use std::{cell::Cell, cmp::Reverse, collections::VecDeque};

use base_db::Db;
use hir_def::{ClassId, ClassKey, PrimitiveType};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    lower::{class_supertypes, diamond_super, type_param_bounds_from},
    ty::{Subst, Ty, Wildcard},
};

/// `ty` 自身（如果是类类型）及其全部父类型，类型实参已按继承链代换。
/// 广度优先，`Object` 在最后。
pub fn all_super_tys(db: &dyn Db, platform: hir_def::Platform, ty: &Ty) -> Vec<Ty> {
    all_super_tys_impl::<Ty>(db, platform, ty)
}

/// Instance member lookup follows erased supertypes of a raw receiver (JLS 4.8),
/// rather than substituting its missing arguments with Object. Keep the more
/// permissive existing subtype traversal independent of member signatures.
pub fn member_super_tys(db: &dyn Db, platform: hir_def::Platform, ty: &Ty) -> Vec<Ty> {
    all_super_tys_impl::<(Ty, bool)>(db, platform, ty)
}

/// The ordinary subtype traversal carries just a type; the raw-aware member
/// traversal additionally remembers whether the path has crossed a raw type.
/// Keep the normal traversal's queue layout unchanged.
trait SuperEntry: Sized {
    const ERASE_RAW: bool;
    fn new(ty: Ty, erased: bool) -> Self;
    fn into_parts(self) -> (Ty, bool);
}

impl SuperEntry for Ty {
    const ERASE_RAW: bool = false;

    fn new(ty: Ty, _erased: bool) -> Self {
        ty
    }

    fn into_parts(self) -> (Ty, bool) {
        (self, false)
    }
}

impl SuperEntry for (Ty, bool) {
    const ERASE_RAW: bool = true;

    fn new(ty: Ty, erased: bool) -> Self {
        (ty, erased)
    }

    fn into_parts(self) -> (Ty, bool) {
        self
    }
}

fn all_super_tys_impl<E: SuperEntry>(db: &dyn Db, platform: hir_def::Platform, ty: &Ty) -> Vec<Ty> {
    let mut res = Vec::new();
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    // 上界可以互相引用（`<T extends U, U extends T>`，已报循环继承），每个类型参数只展开一次
    let mut seen_params = FxHashSet::default();
    let mut queue: VecDeque<E> = VecDeque::new();
    queue.push_back(E::new(ty.clone(), false));

    while let Some(entry) = queue.pop_front() {
        let (current, erased) = entry.into_parts();
        match &current {
            Ty::Class(class, args) => {
                if !seen.insert(*class) {
                    continue;
                }
                let key = ClassKey::new(db, *class);
                let n = own_type_params(db, key);
                let supertypes = crate::lower::seen_supertypes(db, platform, key);
                // An erased path stays erased beyond a non-generic bridge:
                // Raw<T> extends Fixed, Fixed extends Box<String>.
                if E::ERASE_RAW && (erased || args.len() < n) {
                    for sup in supertypes.iter() {
                        queue.push_back(E::new(sup.erasure(db, platform), true));
                    }
                } else if E::ERASE_RAW && args.is_empty() {
                    // 不是泛型类，没有要替换的
                    queue.extend(supertypes.iter().cloned().map(|sup| E::new(sup, false)));
                } else if let Some(sup) =
                    (n == 0).then(|| diamond_super(db, *class, args)).flatten()
                {
                    queue.push_back(E::new(sup, false));
                } else {
                    let subst = Subst::for_class_with(db, platform, *class, n, args);
                    for sup in supertypes.iter() {
                        queue.push_back(E::new(sup.subst(&subst), false));
                    }
                }
                res.push(current);
            }
            Ty::TypeParam(param) => {
                if !seen_params.insert(*param) {
                    continue;
                }
                for bound in type_param_bounds_from(db, platform, *param).iter() {
                    queue.push_back(E::new(bound.clone(), false));
                }
            }
            Ty::Intersection(parts) => {
                queue.extend(parts.iter().cloned().map(|part| E::new(part, false)))
            }
            Ty::Wildcard(_) => queue.push_back(E::new(
                Subst::capture_receiver(db, platform, &current),
                false,
            )),
            Ty::Array(_) => {
                queue.push_back(E::new(
                    Ty::well_known(db, platform, "java/lang/Cloneable"),
                    false,
                ));
                queue.push_back(E::new(
                    Ty::well_known(db, platform, "java/io/Serializable"),
                    false,
                ));
            }
            _ => {}
        }
    }

    // Object 放在最后：接口、类型参数、数组的成员查找都要落到它上面
    let object = Ty::object(db, platform);
    if let Ty::Class(object_id, _) = &object {
        if ty.is_reference() && !matches!(ty, Ty::Null) {
            res.retain(|t| t.as_class() != Some(*object_id));
            res.push(object);
        }
    }
    res
}

/// 类型相容性里的"同一个类"：同一个 id，或者同名类的两份副本。
///
/// javac 在一次编译里只按名字认类：别的模块的签名里出现的同名类和本模块看到的是同一个，
/// 所以副本之间互相赋值不报错（宁可漏报）。
pub(crate) fn same_class(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    a == b || ((a.is_copy() || b.is_copy()) && a.binary_name(db) == b.binary_name(db))
}

/// `ty` 作为 `target` 的子类型时，`target` 的实例化形式（带代换后的类型实参）。
pub fn find_super(
    db: &dyn Db,
    platform: hir_def::Platform,
    ty: &Ty,
    target: ClassId,
) -> Option<Ty> {
    if let Ty::Class(class, _) = ty {
        if same_class(db, *class, target) {
            return Some(ty.clone());
        }
    }
    all_super_tys(db, platform, ty).into_iter().find(|t| {
        t.as_class()
            .is_some_and(|class| same_class(db, class, target))
    })
}

/// 泛型类的原始类型（本类自己的类型实参没写全）。
fn is_raw(db: &dyn Db, class: ClassId, args: &[Ty]) -> bool {
    args.len() < own_type_params(db, ClassKey::new(db, class))
}

/// 本类自己（不含外层类）的类型参数个数。
fn own_type_params(db: &dyn Db, key: ClassKey<'_>) -> usize {
    hir_def::class_header_by_key(db, key).map_or(0, |d| d.type_params.len())
}

/// 类型本身是原始类型，或者它的父类型链上经过了原始类型（`class TreeList extends AbstractList`）：
/// 这样的值转换成参数化的父类型要靠未经检查的转换。
pub fn involves_raw(db: &dyn Db, platform: hir_def::Platform, ty: &Ty) -> bool {
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    let mut queue: VecDeque<Ty> = VecDeque::new();
    queue.push_back(ty.clone());
    while let Some(current) = queue.pop_front() {
        let Ty::Class(class, args) = &current else {
            continue;
        };
        let key = ClassKey::new(db, *class);
        if args.len() < own_type_params(db, key) {
            return true;
        }
        if !seen.insert(*class) || seen.len() > 64 {
            continue;
        }
        queue.extend(
            crate::lower::seen_supertypes(db, platform, key)
                .iter()
                .cloned(),
        );
    }
    false
}

/// 和 [`find_super`] 一样，但保留原始类型：继承链上经过原始类型时，它的父类型都是擦除后的
/// （JLS §4.8），找到的 `target` 也是原始类型（类型实参为空）。
pub fn find_super_keeping_raw(
    db: &dyn Db,
    platform: hir_def::Platform,
    ty: &Ty,
    target: ClassId,
) -> Option<Ty> {
    if ty
        .as_class()
        .is_some_and(|class| same_class(db, class, target))
    {
        return Some(ty.clone());
    }
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    let mut seen_params = FxHashSet::default();
    let mut queue: VecDeque<(Ty, bool)> = VecDeque::new();
    queue.push_back((ty.clone(), false));
    while let Some((current, erased)) = queue.pop_front() {
        match &current {
            Ty::Class(class, args) => {
                if same_class(db, *class, target) {
                    return Some(current);
                }
                if !seen.insert(*class) {
                    continue;
                }
                let key = ClassKey::new(db, *class);
                let n = own_type_params(db, key);
                let raw = erased || args.len() < n;
                let supers = crate::lower::seen_supertypes(db, platform, key);
                if raw {
                    for sup in supers.iter() {
                        queue.push_back((sup.erasure(db, platform), true));
                    }
                } else if args.is_empty() {
                    queue.extend(supers.iter().cloned().map(|sup| (sup, false)));
                } else if let Some(sup) =
                    (n == 0).then(|| diamond_super(db, *class, args)).flatten()
                {
                    queue.push_back((sup, false));
                } else {
                    let subst = Subst::for_class_with(db, platform, *class, n, args);
                    for sup in supers.iter() {
                        queue.push_back((sup.subst(&subst), false));
                    }
                }
            }
            Ty::TypeParam(param) => {
                if !seen_params.insert(*param) {
                    continue;
                }
                for bound in type_param_bounds_from(db, platform, *param).iter() {
                    queue.push_back((bound.clone(), false));
                }
            }
            Ty::Intersection(parts) => {
                queue.extend(parts.iter().cloned().map(|part| (part, false)))
            }
            Ty::Wildcard(_) => {
                queue.push_back((Subst::capture_receiver(db, platform, &current), false))
            }
            _ => {}
        }
    }
    // 接口、数组、类型变量都以 `Object` 为父类型
    let object = Ty::object(db, platform);
    (object.as_class() == Some(target) && ty.is_reference() && !matches!(ty, Ty::Null))
        .then_some(object)
}

fn primitive_rank(p: PrimitiveType) -> u8 {
    match p {
        PrimitiveType::Boolean => 0,
        PrimitiveType::Byte => 1,
        PrimitiveType::Short | PrimitiveType::Char => 2,
        PrimitiveType::Int => 3,
        PrimitiveType::Long => 4,
        PrimitiveType::Float => 5,
        PrimitiveType::Double => 6,
    }
}

/// 基本类型的拓宽转换（含恒等）。
pub fn primitive_widens(from: PrimitiveType, to: PrimitiveType) -> bool {
    if from == to {
        return true;
    }
    if from == PrimitiveType::Boolean || to == PrimitiveType::Boolean {
        return false;
    }
    // byte / short 不能拓宽到 char，char 也不能到 short
    if to == PrimitiveType::Char || (from == PrimitiveType::Char && to == PrimitiveType::Short) {
        return false;
    }
    primitive_rank(from) < primitive_rank(to)
}

/// 二元数值提升的结果类型。
pub fn binary_numeric_promotion(a: PrimitiveType, b: PrimitiveType) -> PrimitiveType {
    if a == PrimitiveType::Double || b == PrimitiveType::Double {
        PrimitiveType::Double
    } else if a == PrimitiveType::Float || b == PrimitiveType::Float {
        PrimitiveType::Float
    } else if a == PrimitiveType::Long || b == PrimitiveType::Long {
        PrimitiveType::Long
    } else {
        PrimitiveType::Int
    }
}

fn is_object(db: &dyn Db, class: ClassId) -> bool {
    class.binary_name(db) == "java/lang/Object"
}

/// How many type nodes one subtype test may compare below `? super`. It swaps the two sides,
/// so a class like `C<X> extends N<N<? super C<C<X>>>>` leads to ever longer types and never to an answer.
/// Types that multiply below `? extends` between two swaps are not counted, so such a class can still take long.
const SUBTYPE_BUDGET: u32 = 4096;

pub fn is_subtype(db: &dyn Db, platform: hir_def::Platform, sub: &Ty, sup: &Ty) -> bool {
    is_subtype_within(db, platform, sub, sup, &mut { SUBTYPE_BUDGET })
}

/// Takes the size of `ty` off the budget. Counting steps is not enough: the types can double with every step.
fn spend(ty: &Ty, budget: &mut u32) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    match ty {
        Ty::Class(_, parts) | Ty::Intersection(parts) => parts.iter().all(|ty| spend(ty, budget)),
        Ty::Array(ty) | Ty::Wildcard(Wildcard::Extends(ty) | Wildcard::Super(ty)) => {
            spend(ty, budget)
        }
        Ty::Wildcard(Wildcard::Capture { upper, lower, .. }) => {
            spend(upper, budget) && lower.as_ref().is_none_or(|lower| spend(lower, budget))
        }
        _ => true,
    }
}

/// A test that runs out of budget answers `true`, as for a type that is not known.
fn is_subtype_within(
    db: &dyn Db,
    platform: hir_def::Platform,
    sub: &Ty,
    sup: &Ty,
    budget: &mut u32,
) -> bool {
    if sub == sup {
        return true;
    }
    match (sub, sup) {
        (Ty::Unknown, _) | (_, Ty::Unknown) => true,
        (Ty::Void, _) | (_, Ty::Void) => false,
        (Ty::Primitive(a), Ty::Primitive(b)) => primitive_widens(*a, *b),
        (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => false,
        (Ty::Null, _) => true,
        // 捕获变量是它上界的子类型（`CAP extends Number` 可以当作 Number 用）
        (Ty::Wildcard(Wildcard::Capture { .. }), _) => is_subtype_within(
            db,
            platform,
            &Subst::capture_receiver(db, platform, sub),
            sup,
            budget,
        ),
        // 还没推断出来的类型参数：从宽
        (_, Ty::TypeParam(_)) => true,
        (_, Ty::Intersection(parts)) => parts
            .iter()
            .all(|p| is_subtype_within(db, platform, sub, p, budget)),
        (_, Ty::Wildcard(Wildcard::Unbounded)) => true,
        (_, Ty::Wildcard(Wildcard::Extends(bound))) => {
            is_subtype_within(db, platform, sub, bound, budget)
        }
        (_, Ty::Wildcard(Wildcard::Super(bound))) => {
            is_subtype_within(db, platform, bound, sub, budget)
        }
        // 赋给捕获变量：只有当值在下界之内（`? super L` 捕获出来的变量收 L 及其子类型）
        (_, Ty::Wildcard(Wildcard::Capture { lower, .. })) => lower
            .as_ref()
            .is_some_and(|lower| is_subtype_within(db, platform, sub, lower, budget)),
        (_, Ty::Class(class, _)) if is_object(db, *class) => true,
        (Ty::Array(a), Ty::Array(b)) => {
            if a.is_primitive() || b.is_primitive() {
                a == b
            } else {
                is_subtype_within(db, platform, a, b, budget)
            }
        }
        (Ty::Array(_), Ty::Class(class, _)) => {
            matches!(
                &*class.binary_name(db),
                "java/lang/Cloneable" | "java/io/Serializable"
            )
        }
        (_, Ty::Class(target, sup_args)) => {
            match find_super_keeping_raw(db, platform, sub, *target) {
                Some(found) => {
                    type_args_contained(db, platform, found.type_args(), sup_args, budget)
                }
                None => false,
            }
        }
        _ => false,
    }
}

/// 两个类型相同：结构相同，其中的类可以是同一个类在不同 jar 里的副本（javac 只按名字认类）。
pub(crate) fn same_type(db: &dyn Db, platform: hir_def::Platform, a: &Ty, b: &Ty) -> bool {
    if a == b {
        return true;
    }
    let same = |x: &Ty, y: &Ty| same_type(db, platform, x, y);
    match (a, b) {
        // `? extends Object` is `?` (JLS 4.5.1)
        (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Extends(bound)))
        | (Ty::Wildcard(Wildcard::Extends(bound)), Ty::Wildcard(Wildcard::Unbounded)) => {
            bound.as_class().is_some_and(|c| is_object(db, c))
        }
        (Ty::Class(x, xs), Ty::Class(y, ys)) if xs.len() != ys.len() => {
            // 内部类的一边带着外层实参、另一边省略了（在外层类自己里面写的 `Inner`）：只比本类
            // 自己的和两边都有的。本类的实参没写全（原始类型）时仍然算不同
            let n = hir_def::class_header(db, *x).map_or(0, |d| d.type_params.len());
            let common = xs.len().min(ys.len());
            same_class(db, *x, *y)
                && common >= n
                && same_args(db, platform, *x, &xs[..common], &ys[..common], &same)
        }
        (Ty::Class(x, xs), Ty::Class(y, ys)) => {
            same_class(db, *x, *y) && same_args(db, platform, *x, xs, ys, &same)
        }
        (Ty::Array(x), Ty::Array(y)) => same_type(db, platform, x, y),
        (Ty::Wildcard(Wildcard::Extends(x)), Ty::Wildcard(Wildcard::Extends(y)))
        | (Ty::Wildcard(Wildcard::Super(x)), Ty::Wildcard(Wildcard::Super(y))) => {
            same_type(db, platform, x, y)
        }
        (Ty::Intersection(xs), Ty::Intersection(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| same(x, y))
        }
        _ => false,
    }
}

/// `class` 的两组类型实参是否相同，单个实参用 `same` 比。
///
/// `?` 的上界是类型参数声明的上界（JLS 4.5.1，javac `Types.containsTypeEquivalent`）：
/// `class C<T extends Number>` 的 `C<?>` 和 `C<? extends Number>` 是同一个类型。
pub fn same_args(
    db: &dyn Db,
    platform: hir_def::Platform,
    class: ClassId,
    xs: &[Ty],
    ys: &[Ty],
    same: &dyn Fn(&Ty, &Ty) -> bool,
) -> bool {
    let is_declared_bound = |idx: usize, bound: &Ty| {
        let platform = platform.or_of_class(db, class);
        let mut subst = Subst::for_class(db, platform, class, xs);
        let Some(&(param, _)) = subst.entries.get(idx) else {
            return false;
        };
        subst.entries.retain(|(_, arg)| !arg.is_wildcard());
        type_param_bounds_from(db, platform, param)
            .iter()
            .any(|declared| is_strict_subtype(db, platform, &declared.subst(&subst), bound))
    };
    xs.len() == ys.len() && xs.iter().zip(ys).enumerate().all(|(idx, (x, y))| {
        same(x, y)
            || match (x, y) {
                (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Extends(bound)))
                | (Ty::Wildcard(Wildcard::Extends(bound)), Ty::Wildcard(Wildcard::Unbounded)) => {
                    is_declared_bound(idx, bound)
                }
                _ => false,
            }
    })
}

/// `sub` 确定是 `sup` 的子类型。和 [`is_subtype`] 不同，遇到类型参数、原始类型和 `Unknown` 不从宽：
/// 用来判断两个类型相同，从宽会把重载当成覆写。每次递归 `sup` 都变小，互相引用的上界也会停。
fn is_strict_subtype(db: &dyn Db, platform: hir_def::Platform, sub: &Ty, sup: &Ty) -> bool {
    if sub == sup {
        return true;
    }
    let Ty::Class(target, args) = sup else {
        return false;
    };
    let Some(found) = find_super_keeping_raw(db, platform, sub, *target) else {
        return false;
    };
    let found = found.type_args();
    args.is_empty()
        || found.len() == args.len()
            && found.iter().zip(args.iter()).all(|(found, arg)| match arg {
                Ty::Wildcard(Wildcard::Unbounded) => true,
                Ty::Wildcard(Wildcard::Extends(bound)) => {
                    let found = found.upper_bound(db, platform);
                    is_strict_subtype(db, platform, &found, bound)
                }
                _ => found == arg,
            })
}

fn type_args_contained(
    db: &dyn Db,
    platform: hir_def::Platform,
    sub_args: &[Ty],
    sup_args: &[Ty],
    budget: &mut u32,
) -> bool {
    // 任一侧是原始类型：未经检查的转换，允许
    if sub_args.is_empty() || sup_args.is_empty() || sub_args.len() != sup_args.len() {
        return true;
    }
    sub_args
        .iter()
        .zip(sup_args)
        .all(|(sub, sup)| type_arg_contains(db, platform, sup, sub, budget))
}

/// 类型实参的包含关系（JLS §4.5.1）：`sup` 是否包含 `sub`。
fn type_arg_contains(
    db: &dyn Db,
    platform: hir_def::Platform,
    sup: &Ty,
    sub: &Ty,
    budget: &mut u32,
) -> bool {
    // A written `? super` makes the right side longer; below `? extends` it is a part of the one before
    let mut swapped = |sub: &Ty, sup: &Ty| {
        !spend(sub, budget)
            || !spend(sup, budget)
            || is_subtype_within(db, platform, sub, sup, budget)
    };
    match sup {
        Ty::Unknown | Ty::Wildcard(Wildcard::Unbounded) => true,
        Ty::Wildcard(Wildcard::Extends(bound)) => {
            is_subtype_within(db, platform, &sub.upper_bound(db, platform), bound, budget)
        }
        Ty::Wildcard(Wildcard::Super(bound)) => match sub {
            Ty::Wildcard(
                Wildcard::Super(sub_bound)
                | Wildcard::Capture {
                    lower: Some(sub_bound),
                    ..
                },
            ) => swapped(bound, sub_bound),
            Ty::Wildcard(_) => false,
            _ => swapped(bound, sub),
        },
        _ => {
            same_type(db, platform, sub, sup)
                || sub.contains_unknown()
                || sup.contains_unknown()
                || matches!(sub, Ty::TypeParam(_))
                || matches!(sup, Ty::TypeParam(_))
        }
    }
}

/// 赋值上下文的相容性：子类型，或经装箱 / 拆箱后相容。
pub fn is_assignable(db: &dyn Db, platform: hir_def::Platform, from: &Ty, to: &Ty) -> bool {
    if is_subtype(db, platform, from, to) {
        return true;
    }
    match (from, to) {
        (Ty::Primitive(_), _) if to.is_reference() => {
            is_subtype(db, platform, &from.boxed(db, platform), to)
        }
        (_, Ty::Primitive(target)) => from
            .unboxed(db)
            .is_some_and(|unboxed| primitive_widens(unboxed, *target)),
        _ => false,
    }
}

/// 两个类型之间"确定不兼容"的判断，用于对参数化类型报类型不匹配。
///
/// 和 [`is_subtype`] 不同，这里的 `true` 必须是确定的。两边的类型要先通过
/// [`is_plain`](Incompatibility::is_plain)：涉及的类的层次结构都可靠
/// （`reliable`）。原始类型只在两个类没有继承关系时下结论，未经检查的转换只是警告。类型变量只认当前作用域里的（`in_scope`），它们是
/// 确定的类型；推断不出来的部分（`Unknown`、别处的类型参数）只允许出现在类型实参里，
/// 那个位置上不下结论，别的位置照常判断（`Function<Thread, Integer>` 确定不能交给
/// `Function<? super String, ? extends R>`，不管 `R` 是什么）。
pub struct Incompatibility<'a> {
    db: &'a dyn Db,
    platform: hir_def::Platform,
    reliable: &'a dyn Fn(ClassId) -> bool,
    in_scope: &'a dyn Fn(hir_def::TypeParamId) -> bool,
    steps: Cell<u32>,
}

impl<'a> Incompatibility<'a> {
    pub fn new(
        db: &'a dyn Db,
        platform: hir_def::Platform,
        reliable: &'a dyn Fn(ClassId) -> bool,
        in_scope: &'a dyn Fn(hir_def::TypeParamId) -> bool,
    ) -> Self {
        Incompatibility {
            db,
            platform,
            reliable,
            in_scope,
            steps: Cell::new(0),
        }
    }

    /// 类型可以拿来下结论（见类型本身的说明）。
    pub fn is_plain(&self, ty: &Ty) -> bool {
        self.plain(ty, false)
    }

    fn plain(&self, ty: &Ty, in_args: bool) -> bool {
        match ty {
            Ty::Class(class, args) => {
                (self.reliable)(*class)
                    && hir_def::class_header(self.db, *class).is_some()
                    && args.iter().all(|a| self.plain(a, true))
            }
            Ty::Array(element) => match &**element {
                Ty::Primitive(_) => true,
                other => self.plain(other, in_args),
            },
            Ty::Wildcard(Wildcard::Unbounded) => in_args,
            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
                in_args && self.plain(bound, true)
            }
            // 捕获变量是真正的类型：上下界都确定就可以拿来下结论
            Ty::Wildcard(Wildcard::Capture { upper, lower, .. }) => {
                self.plain(upper, true)
                    && lower.as_ref().is_none_or(|lower| self.plain(lower, true))
            }
            Ty::TypeParam(param) => in_args || (self.in_scope)(*param),
            Ty::Intersection(parts) => parts.iter().all(|part| self.plain(part, in_args)),
            // 基本类型是完全确定的：能不能转换成别的类型只看它自己
            Ty::Primitive(_) => true,
            Ty::Unknown => in_args,
            _ => false,
        }
    }

    /// 推断不出来的部分：`Unknown`，或者不在作用域里的类型参数（多半是没推断出来的方法类型参数）。
    fn is_unknown(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Unknown => true,
            Ty::TypeParam(param) => !(self.in_scope)(*param),
            _ => false,
        }
    }

    /// `from` 类型的值确定不能在赋值上下文里交给 `to`。两边都必须是引用类型并且 [`plain`]。
    ///
    /// [`plain`]: Incompatibility::is_plain
    pub fn not_assignable(&self, from: &Ty, to: &Ty) -> bool {
        self.is_plain(from) && self.is_plain(to) && self.not_subtype(from, to, 0)
    }

    /// 类型变量的上界（没写时是 `Object`）。
    fn bounds_of(&self, param: hir_def::TypeParamId) -> Vec<Ty> {
        let bounds = type_param_bounds_from(self.db, self.platform, param);
        if bounds.is_empty() {
            vec![Ty::object(self.db, self.platform)]
        } else {
            bounds.to_vec()
        }
    }

    /// `sub` 确定不是 `sup` 的子类型（两边都已检查过 [`plain`](Incompatibility::is_plain)）。
    fn not_subtype(&self, sub: &Ty, sup: &Ty, depth: u32) -> bool {
        // 递归的类型（`Enum<E extends Enum<E>>` 一类）不深究
        if depth > 8 || self.is_unknown(sub) || self.is_unknown(sup) {
            return false;
        }
        if sub == sup {
            return false;
        }
        // The depth alone does not help with wide types: every level multiplies the work
        self.steps.set(self.steps.get() + 1);
        if self.steps.get() > 256 {
            return false;
        }
        let db = self.db;
        match (sub, sup) {
            (Ty::TypeParam(a), Ty::TypeParam(b)) if a == b => false,
            // 捕获变量是它上界的子类型
            (Ty::Wildcard(Wildcard::Capture { upper, .. }), _) => {
                self.not_subtype(upper, sup, depth + 1)
            }
            // 值不是捕获变量的子类型，除非它在捕获变量的下界之内
            (_, Ty::Wildcard(Wildcard::Capture { lower, .. })) => match lower {
                Some(lower) => self.not_subtype(sub, lower, depth + 1),
                None => true,
            },
            (_, Ty::Intersection(parts)) => parts
                .iter()
                .any(|part| self.not_subtype(sub, part, depth + 1)),
            (Ty::Intersection(parts), _) => parts
                .iter()
                .all(|part| self.not_subtype(part, sup, depth + 1)),
            // 类型变量是它的某个上界的子类型时才可能是 `sup` 的子类型
            (Ty::TypeParam(a), _) => self
                .bounds_of(*a)
                .iter()
                .all(|bound| self.is_plain(bound) && self.not_subtype(bound, sup, depth + 1)),
            // 具体的类型不是任何类型变量的子类型（基本类型连装箱后也不行：目标变量可能是
            // 别的包装类型）
            (Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_), Ty::TypeParam(_)) => true,
            (Ty::Array(a), Ty::Array(b)) => match (&**a, &**b) {
                (a, b) if self.is_unknown(a) || self.is_unknown(b) => false,
                (Ty::Primitive(x), Ty::Primitive(y)) => x != y,
                (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => true,
                (a, b) => self.not_subtype(a, b, depth + 1),
            },
            (Ty::Array(_), Ty::Class(class, _)) => !matches!(
                &*class.binary_name(db),
                "java/lang/Object" | "java/lang/Cloneable" | "java/io/Serializable"
            ),
            (Ty::Class(..), Ty::Array(_)) => true,
            (Ty::Class(sub_class, sub_args), Ty::Class(target, sup_args)) => {
                if is_object(db, *target) {
                    return false;
                }
                // 先在泛型形式上找到 `target`，再代换：这样能分辨出哪些实参是由通配符捕获来的
                let generic = crate::lower::this_ty(db, *sub_class);
                let Some(lifted) = find_super_keeping_raw(db, self.platform, &generic, *target)
                else {
                    return true;
                };
                // 原始类型和同一个类的参数化类型之间有未经检查的转换
                if sup_args.is_empty() || is_raw(db, *sub_class, sub_args) {
                    return false;
                }
                // 继承链上经过了原始类型
                if lifted.type_args().len() != sup_args.len() {
                    return false;
                }
                let subst = Subst::for_class(db, self.platform, *sub_class, sub_args);
                let owner = hir_def::GenericOwner::Class(*sub_class);
                lifted
                    .type_args()
                    .iter()
                    .zip(sup_args.iter())
                    .any(|(arg, sup_arg)| {
                        // 直接是被捕获的通配符：当作一个新的类型变量（捕获变量）。已经捕获过的
                        // （`Wildcard::Capture`，带着上下界）是确定的类型，按下面的一般情形判断
                        if let Ty::TypeParam(param) = arg {
                            if param.owner == owner {
                                match sub_args.get(param.idx as usize) {
                                    Some(captured @ Ty::Wildcard(Wildcard::Capture { .. })) => {
                                        return self.not_contained(sup_arg, captured, depth);
                                    }
                                    Some(w @ Ty::Wildcard(_)) => {
                                        return self
                                            .capture_not_contained(*param, w, sup_arg, depth);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // 捕获变量出现在更深的位置（`Map<K, List<V>>` 里的 `V`）：不深究。
                        // 提到别的类的类型参数（内部类的父类型用到外层类的类型参数，具体是哪个
                        // 实例化不知道）也不深究
                        let foreign = arg.mentions_params_where(&|param| {
                            param.owner != owner
                                || matches!(sub_args.get(param.idx as usize), Some(Ty::Wildcard(_)))
                        });
                        let actual = arg.subst(&subst);
                        if foreign || !self.plain(&actual, true) {
                            return false;
                        }
                        self.not_contained(sup_arg, &actual, depth)
                    })
            }
            _ => false,
        }
    }

    /// 类型实参 `sup_arg` 确定不包含（JLS §4.5.1）具体的类型实参 `actual`（不是捕获变量）。
    fn not_contained(&self, sup_arg: &Ty, actual: &Ty, depth: u32) -> bool {
        if self.is_unknown(sup_arg) || self.is_unknown(actual) {
            return false;
        }
        match sup_arg {
            Ty::Wildcard(Wildcard::Unbounded) => false,
            Ty::Wildcard(Wildcard::Extends(bound)) => self.not_subtype(actual, bound, depth + 1),
            Ty::Wildcard(Wildcard::Super(bound)) => self.not_subtype(bound, actual, depth + 1),
            _ => self.certainly_different(sup_arg, actual),
        }
    }

    /// 捕获变量（来自 `sub` 的第 `param` 个类型实参，通配符 `wildcard`）确定不被 `sup_arg` 包含。
    fn capture_not_contained(
        &self,
        param: hir_def::TypeParamId,
        wildcard: &Ty,
        sup_arg: &Ty,
        depth: u32,
    ) -> bool {
        if self.is_unknown(sup_arg) {
            return false;
        }
        match sup_arg {
            Ty::Wildcard(Wildcard::Unbounded) => false,
            // 交叉类型是 `S` 的子类型只要有一个成员是，所以每个上界都确定不是 `S` 的子类型才算
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                self.capture_uppers(param, wildcard).is_some_and(|uppers| {
                    uppers
                        .iter()
                        .all(|upper| self.not_subtype(upper, bound, depth + 1))
                })
            }
            // 只有 `? super L` 捕获出来的变量有下界
            Ty::Wildcard(Wildcard::Super(bound)) => match (wildcard, &**bound) {
                (Ty::Wildcard(Wildcard::Super(lower)), _) => {
                    self.not_subtype(bound, lower, depth + 1)
                }
                // a type parameter still being inferred: whether it has a solution is not decided here
                (_, Ty::TypeParam(param)) if !(self.in_scope)(*param) => false,
                _ => true,
            },
            // 捕获变量是一个新的类型，不等于任何具体类型。但 javac 把 `? super T` 捕获出来、
            // 上下界相同的变量当成 `T` 本身（`ListCellRenderer<? super Object>` 能赋给
            // `ListCellRenderer<Object>`），这种情形不下结论
            _ => match wildcard {
                Ty::Wildcard(Wildcard::Super(lower)) if **lower == *sup_arg => {
                    match type_param_bounds_from(self.db, self.platform, param).as_slice() {
                        [] => lower.as_class().is_some_and(|c| !is_object(self.db, c)),
                        [bound] if self.is_plain(bound) => *bound != **lower,
                        _ => false,
                    }
                }
                _ => true,
            },
        }
    }

    /// 捕获变量的上界：通配符的界和类型参数声明的上界（的交）。上界提到了类型参数
    /// （`T extends Comparable<T>`）时代换出来的是捕获变量，不深究，给 `None`。
    fn capture_uppers(&self, param: hir_def::TypeParamId, wildcard: &Ty) -> Option<Vec<Ty>> {
        fn flatten(ty: &Ty, out: &mut Vec<Ty>) {
            match ty {
                Ty::Intersection(parts) => parts.iter().for_each(|part| flatten(part, out)),
                other => out.push(other.clone()),
            }
        }
        let mut uppers: Vec<Ty> = Vec::new();
        match wildcard {
            Ty::Wildcard(Wildcard::Extends(w)) => uppers.push((**w).clone()),
            // 捕获变量的上界已经把声明上界并进去了
            Ty::Wildcard(Wildcard::Capture { upper, .. }) => {
                flatten(upper, &mut uppers);
                if uppers.iter().any(|upper| !self.is_plain(upper)) {
                    return None;
                }
                if uppers.is_empty() {
                    uppers.push(Ty::object(self.db, self.platform));
                }
                return Some(uppers);
            }
            _ => {}
        }
        for declared in type_param_bounds_from(self.db, self.platform, param).iter() {
            if crate::method_resolution::mentions_type_param(declared) || !self.is_plain(declared) {
                return None;
            }
            uppers.push(declared.clone());
        }
        if uppers.is_empty() {
            uppers.push(Ty::object(self.db, self.platform));
        }
        Some(uppers)
    }

    /// 两个具体的类型实参确定不是同一个类型。通配符之间的比较拿不准（`?` 和 `? extends Object`
    /// 等价），只在别的位置能分出不同时下结论。
    fn certainly_different(&self, a: &Ty, b: &Ty) -> bool {
        if self.is_unknown(a) || self.is_unknown(b) {
            return false;
        }
        match (a, b) {
            (Ty::TypeParam(x), Ty::TypeParam(y)) => x != y,
            // 捕获变量不是任何别的类型；上下界相同时 javac 把它当成那个类型
            (Ty::Wildcard(Wildcard::Capture { upper, lower, .. }), other)
            | (other, Ty::Wildcard(Wildcard::Capture { upper, lower, .. }))
                if matches!(other, Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_)) =>
            {
                lower.as_ref() != Some(upper)
            }
            (Ty::Intersection(_), Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_))
            | (Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_), Ty::Intersection(_)) => true,
            (Ty::TypeParam(_), Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_))
            | (Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_), Ty::TypeParam(_)) => true,
            (Ty::Class(x, xs), Ty::Class(y, ys)) => {
                !same_class(self.db, *x, *y)
                    || xs.len() == ys.len()
                        && xs.iter().zip(ys.iter()).any(|(p, q)| {
                            match (p, q) {
                                // one names a type and the other a wildcard: List<String> and List<?>
                                (named @ (Ty::Class(..) | Ty::Array(_)), Ty::Wildcard(w))
                                | (Ty::Wildcard(w), named @ (Ty::Class(..) | Ty::Array(_))) => {
                                    match w {
                                        Wildcard::Capture { .. } => false,
                                        // ? super Object is Object, and the same for a declared bound
                                        Wildcard::Super(l) => self.certainly_different(l, named),
                                        _ => true,
                                    }
                                }
                                _ => {
                                    !p.is_wildcard()
                                        && !q.is_wildcard()
                                        && self.certainly_different(p, q)
                                }
                            }
                        })
            }
            (Ty::Array(x), Ty::Array(y)) => self.certainly_different(x, y),
            (Ty::Primitive(x), Ty::Primitive(y)) => x != y,
            (Ty::Array(_), Ty::Class(..)) | (Ty::Class(..), Ty::Array(_)) => true,
            (Ty::Primitive(_), Ty::Class(..) | Ty::Array(_))
            | (Ty::Class(..) | Ty::Array(_), Ty::Primitive(_)) => true,
            _ => false,
        }
    }
}

/// 几个类型的最小上界（JLS §4.10.4），只在结果确定是单个类型时给出：其中一个是其余所有的
/// 父类型，或者擦除后的公共父类型里只有一个最具体的、并且它不是泛型类（不用推类型实参）。
/// 结果是交集类型、继承链不全、有未知类型时返回 `Unknown`。
pub fn lub(db: &dyn Db, platform: hir_def::Platform, tys: &[Ty]) -> Ty {
    if tys.is_empty() || tys.iter().any(Ty::contains_unknown) {
        return Ty::Unknown;
    }
    if let Some(top) = tys
        .iter()
        .find(|top| tys.iter().all(|ty| is_subtype(db, platform, ty, top)))
    {
        return top.clone();
    }
    if let Some(elements) = reference_elements(tys) {
        return match lub(db, platform, &elements) {
            Ty::Unknown => Ty::Unknown,
            element => Ty::array(element),
        };
    }
    let Some(minimal) = minimal_common_supertypes(db, platform, tys) else {
        return Ty::Unknown;
    };
    match minimal.as_slice() {
        [only]
            if hir_def::class_header(db, *only).is_some_and(|data| data.type_params.is_empty()) =>
        {
            Ty::class(*only)
        }
        _ => Ty::Unknown,
    }
}

/// 最小上界是交集类型（擦除后）时，用它作为近似的推断结果：每个类型实参都是交集里每个
/// 成员的子类型，适合继续做目标类型检查（`<T> T first(T a, T b)` 收 `String` 和 `Integer`）。
pub fn lub_intersection(db: &dyn Db, platform: hir_def::Platform, tys: &[Ty]) -> Ty {
    if tys.is_empty() || tys.iter().any(Ty::contains_unknown) {
        return Ty::Unknown;
    }
    if let Some(elements) = reference_elements(tys) {
        return match lub_intersection(db, platform, &elements) {
            Ty::Unknown => Ty::Unknown,
            element => Ty::array(element),
        };
    }
    match minimal_common_supertypes(db, platform, tys) {
        Some(minimal) if !minimal.is_empty() => {
            Ty::Intersection(minimal.into_iter().map(Ty::class).collect())
        }
        _ => Ty::Unknown,
    }
}

/// The element types when all of `tys` are arrays of references: the upper bound of such arrays is
/// the array of the upper bound of their elements (JLS 4.10.4).
pub(crate) fn reference_elements(tys: &[Ty]) -> Option<Vec<Ty>> {
    tys.iter()
        .map(|ty| match ty {
            Ty::Array(element) if !element.is_primitive() => Some((**element).clone()),
            _ => None,
        })
        .collect()
}

/// 擦除后几个类的公共父类型里最具体的那些（可能不止一个：`String` 和 `Integer` 的
/// `Serializable`、`Comparable` 等）。数组的父类型是 `Object`、`Serializable` 和 `Cloneable`。
/// 继承链解析不全时返回 `None`。
pub(crate) fn minimal_common_supertypes(
    db: &dyn Db,
    platform: hir_def::Platform,
    tys: &[Ty],
) -> Option<Vec<ClassId>> {
    // 继承链上有解析不了的父类型时，公共父类型可能少算
    let resolved = |class: ClassId| {
        hir_def::class_header(db, class).is_some_and(|data| {
            data.superclass.iter().count() + data.interfaces.len()
                == class_supertypes(db, class).len()
        })
    };
    let mut supers = Vec::with_capacity(tys.len());
    for ty in tys {
        let parts = match ty {
            Ty::Intersection(parts) => &**parts,
            ty => std::slice::from_ref(ty),
        };
        let mut with_supers: Vec<ClassId> = Vec::new();
        for part in parts {
            match part {
                Ty::Class(class, _) => {
                    with_supers.extend(hir_def::all_supers_from(db, platform, *class).iter());
                    with_supers.push(*class);
                }
                Ty::Array(_) => {
                    for name in [
                        "java/lang/Object",
                        "java/io/Serializable",
                        "java/lang/Cloneable",
                    ] {
                        with_supers.push(Ty::well_known(db, platform, name).as_class()?);
                    }
                }
                _ => return None,
            }
        }
        if !with_supers.iter().copied().all(resolved) {
            return None;
        }
        let mut seen = FxHashSet::default();
        with_supers.retain(|&class| seen.insert(class));
        supers.push(with_supers);
    }
    let (first, rest) = supers.split_first()?;
    let common: Vec<ClassId> = first
        .iter()
        .copied()
        .filter(|sup| rest.iter().all(|supers| supers.contains(sup)))
        .collect();
    let mut minimal: Vec<ClassId> = common
        .iter()
        .copied()
        .filter(|&sup| {
            !common
                .iter()
                .any(|&other| other != sup && hir_def::is_subclass_from(db, platform, other, sup))
        })
        .collect();
    // The erasure of an intersection is its first type (`getClass()`), so the order is that of
    // javac: the class, then the interfaces with the longest chain of supertypes, then by name
    if minimal.len() > 1 {
        let mut ranks = FxHashMap::default();
        minimal.sort_by_cached_key(|&class| {
            let interface = hir_def::class_header(db, class).is_some_and(|d| d.is_interface());
            let rank = rank(db, platform, class, &mut ranks);
            (interface, Reverse(rank), javac_name(db, class))
        });
    }
    Some(minimal)
}

/// The qualified name that javac orders types by: that of a local class starts with its simple name.
fn javac_name(db: &dyn Db, class: ClassId) -> String {
    let binary = class.binary_name(db);
    let segments: Vec<&str> = binary.split('$').collect();
    let digit = |c: char| c.is_ascii_digit();
    match segments.iter().skip(1).rposition(|s| s.starts_with(digit)) {
        Some(local) => segments[local + 1..]
            .join(".")
            .trim_start_matches(digit)
            .to_owned(),
        None => class.qualified_name(db),
    }
}

/// The length of the longest chain of supertypes.
fn rank(
    db: &dyn Db,
    platform: hir_def::Platform,
    class: ClassId,
    ranks: &mut FxHashMap<ClassId, u32>,
) -> u32 {
    if let Some(&rank) = ranks.get(&class) {
        return rank;
    }
    // ends a cyclic hierarchy
    ranks.insert(class, 0);
    let supers = hir_def::direct_supers_from(db, platform, class);
    let longest = supers
        .iter()
        .map(|&sup| rank(db, platform, sup, ranks))
        .max();
    let res = longest.map_or(0, |longest| longest + 1);
    ranks.insert(class, res);
    res
}
