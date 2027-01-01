//! 方法覆写关系（JLS §8.4.8.1）：一个方法覆写了祖先里的哪些方法。
//!
//! 非法覆写的检查和重命名时找覆写族都按它判断：父类型的方法按子类看到的类型实参（以及
//! 方法自己的类型参数按位置）代换之后签名相同，或者非泛型的方法等于它的擦除；只算继承得到的
//! 方法（不是私有的，包私有的要在同一个包里，接口的静态方法不算）。

use std::cell::OnceCell;

use base_db::Db;
use hir::{
    class_data, class_header, member_super_tys, method_sig, ClassId, Definition, GenericOwner,
    MethodId, Modifiers, Name, Subst, Ty, TypeParamId, Visibility, Wildcard,
};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

/// `method` 覆写（或者以静态方法隐藏）的一个祖先方法。
pub struct OverriddenMethod {
    pub method: MethodId,
    /// 把祖先方法的签名换成 `method` 所在类看到的样子
    pub subst: Subst,
    /// 经由原始类型继承：祖先方法的签名要擦除
    pub erase: bool,
    /// 签名相同（不是靠擦除才覆写等价的）
    pub exact: bool,
}

pub struct Overridden {
    pub methods: Vec<OverriddenMethod>,
    /// 有同名、同参数个数的继承方法因为形参类型解析不出来而判断不了
    pub undecided: bool,
    /// 可能漏掉了被覆写的方法：有父类型读不到成员，或者有同名、同参数个数的继承方法签名
    /// 不同、但说不准是不是真的不同（见 [`Comparison`]）。[`overridden_methods`] 不去分辨，有这样的
    /// 方法就算
    pub uncertain: bool,
}

/// 要检查的一个方法声明。
pub struct OverrideSource<'a> {
    /// 解析祖先方法时的起点类型：所在类的 [`hir::this_ty`]。
    pub root: &'a Ty,
    /// 声明所在的类：包名和是否匿名的上下文。
    pub class: ClassId,
    /// `root` 就是 `class` 自己的类型：遍历祖先时跳过它。
    pub root_is_self: bool,
    pub name: &'a Name,
    pub params: &'a [Ty],
    pub n_type_params: usize,
    /// 泛型方法自己的 id：把父类型方法的类型参数按位置换成自己的。
    /// 没有 id 时不做这个对应（比较会因含类型参数而判为不确定）。
    pub method: Option<MethodId>,
    /// 方法声明在匿名类里。
    pub is_anonymous: bool,
}

/// `method` 覆写（或者以静态方法隐藏）的祖先方法，按父类型的广度优先顺序。
pub fn overridden_methods(db: &dyn Db, method: MethodId) -> Overridden {
    overridden_methods_from(db, hir::Platform::of_class(db, method.class), method)
}

/// [`overridden_methods`], with the supertypes that code on `platform` compiles against.
pub fn overridden_methods_from(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
) -> Overridden {
    overridden(db, platform, method, false)
}

/// 和 [`overridden_methods_from`] 一样，并且分辨签名不同的同名方法是不是确定没有覆写。
pub fn overridden_methods_with_certainty(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
) -> Overridden {
    overridden(db, platform, method, true)
}

fn overridden(db: &dyn Db, platform: hir::Platform, method: MethodId, compare: bool) -> Overridden {
    let platform = platform.or_of_class(db, method.class);
    let Some(decl) = hir::method_data(db, method) else {
        return Overridden {
            methods: Vec::new(),
            undecided: false,
            uncertain: false,
        };
    };
    if decl.is_constructor {
        return Overridden {
            methods: Vec::new(),
            undecided: false,
            uncertain: false,
        };
    }
    let sig = hir::method_sig_from(db, platform, method);
    let root = hir::this_ty(db, method.class);
    let is_anonymous = class_header(db, method.class)
        .is_some_and(|data| data.flags.contains(Modifiers::ANONYMOUS));
    overridden_of(
        db,
        platform,
        &OverrideSource {
            root: &root,
            class: method.class,
            root_is_self: true,
            name: &decl.name,
            params: &sig.params,
            n_type_params: decl.type_params.len(),
            method: Some(method),
            is_anonymous,
        },
        compare,
    )
}

/// 按 [`OverrideSource`] 描述的方法声明找它覆写的祖先方法。
pub fn overridden_methods_of(db: &dyn Db, src: &OverrideSource<'_>) -> Overridden {
    overridden_methods_of_from(db, hir::Platform::of_class(db, src.class), src)
}

/// [`overridden_methods_of`], with the supertypes that code on `platform` compiles against.
pub fn overridden_methods_of_from(
    db: &dyn Db,
    platform: hir::Platform,
    src: &OverrideSource<'_>,
) -> Overridden {
    overridden_of(db, platform, src, true)
}

fn overridden_of(
    db: &dyn Db,
    platform: hir::Platform,
    src: &OverrideSource<'_>,
    compare: bool,
) -> Overridden {
    let platform = platform.or_of_class(db, src.class);
    let comparison = compare.then(|| Comparison::new(db, platform, src));
    let mut res = Overridden {
        methods: Vec::new(),
        undecided: false,
        uncertain: false,
    };
    let Some(data) = class_header(db, src.class) else {
        return res;
    };
    // 自己的形参解析不出来时不比较签名，只记下有没有可能被覆写的同名同参数个数的方法
    let own_unknown = src.params.iter().any(Ty::contains_unknown);
    let own_generic = src.n_type_params > 0;
    let diamond = data.flags.contains(Modifiers::DIAMOND);
    let private = src
        .method
        .and_then(|method| hir::method_flags(db, method))
        .is_some_and(|flags| flags.visibility() == Visibility::Private);
    let raw = raw_inherited_from_ty_from(db, platform, src.root);

    for super_ty in member_super_tys(db, platform, src.root) {
        let Ty::Class(owner, args) = &super_ty else {
            continue;
        };
        let owner = *owner;
        if src.root_is_self && owner == src.class {
            continue;
        }
        let erase = raw.contains(&owner);
        let Some(owner_data) = class_data(db, owner) else {
            res.uncertain = true;
            continue;
        };
        let class_subst = Subst::for_class(db, platform, owner, args);
        for (idx, candidate) in owner_data.methods.iter().enumerate() {
            if candidate.is_constructor
                || candidate.name != *src.name
                || candidate.params.len() != src.params.len()
            {
                continue;
            }
            // 泛型方法只和类型参数个数相同的泛型方法比较（类型参数按位置对应）；非泛型方法
            // 可以靠擦除覆写泛型方法
            if own_generic && candidate.type_params.len() != src.n_type_params {
                continue;
            }
            // 接口的静态方法和私有方法不被继承
            if owner_data.is_interface()
                && (candidate.flags.is_static()
                    || candidate.flags.visibility() == Visibility::Private)
            {
                continue;
            }
            // 私有方法不被继承；包私有的只在同一个包里才被继承
            let super_rank = if owner_data.is_interface() {
                3
            } else {
                visibility_rank(candidate.flags.visibility())
            };
            let same_package = {
                let package = |name: &str| name.rsplit_once('/').map(|(p, _)| p.to_owned());
                package(&owner_data.binary_name) == package(&data.binary_name)
            };
            if super_rank == 0 || (super_rank == 1 && !same_package) {
                continue;
            }
            let candidate_id = MethodId {
                class: owner,
                idx: idx as u32,
            };
            let mut subst = class_subst.clone();
            if own_generic {
                if let Some(method) = src.method {
                    for i in 0..src.n_type_params as u32 {
                        subst.set(
                            hir::TypeParamId {
                                owner: GenericOwner::Method(candidate_id),
                                idx: i,
                            },
                            Ty::TypeParam(hir::TypeParamId {
                                owner: GenericOwner::Method(method),
                                idx: i,
                            }),
                        );
                    }
                }
            }
            let super_sig = hir::method_sig_from(db, platform, candidate_id);
            let super_params: Vec<Ty> = super_sig
                .params
                .iter()
                .map(|p| erase_if(db, platform, p.subst(&subst), erase))
                .collect();
            let undecided = own_unknown || super_params.iter().any(Ty::contains_unknown);
            // 菱形匿名类的非私有方法必须覆写父类型的方法（JLS §15.9.5）：类型没定下来时，已知的形参
            // 对得上就算
            if diamond && undecided && private {
                continue;
            }
            if diamond
                && undecided
                && src.params.iter().zip(&super_params).all(|(own, sup)| {
                    // a type argument is never a primitive type
                    let primitive = |ty: &Ty| matches!(ty, Ty::Primitive(_));
                    !primitive(own)
                        && !primitive(sup)
                        && (own.contains_unknown() || sup.contains_unknown())
                        || same_ty(db, platform, own, sup)
                })
            {
                res.undecided = true;
                res.methods.push(OverriddenMethod {
                    method: candidate_id,
                    subst,
                    erase,
                    exact: false,
                });
                continue;
            }
            if undecided {
                res.undecided = true;
                continue;
            }
            // 签名相同，或者（非泛型的）覆写方法的签名等于被覆写方法签名的擦除。
            // 泛型方法的类型参数上界也要相同（JLS 8.4.4）；上界解析不出来、或者方法是从别的类
            // 继承来的（上界里是那个类的类型参数）时当作相同
            let same_bounds = match src.method {
                _ if !own_generic => Some(true),
                Some(method) if method.class == src.class => {
                    same_type_param_bounds(db, platform, method, candidate_id, &subst)
                }
                _ => None,
            };
            let exact = src
                .params
                .iter()
                .zip(&super_params)
                .all(|(own, sup)| same_ty(db, platform, own, sup))
                && (erase || same_bounds != Some(false));
            let by_erasure = !exact
                && !own_generic
                && src.params.iter().zip(&super_params).all(|(own, sup)| {
                    let erased = sup.erasure(db, platform);
                    !erased.contains_unknown() && same_ty(db, platform, own, &erased)
                });
            // 原始类型只擦除泛型类自己的成员（javac `Types.memberType`）：非泛型类型的方法经由原始类型
            // 继承时签名照原样，`new Raw() { void decode(List<Object> out) }` 仍覆写它。泛型方法还要
            // 类型参数按位置的上界相同。
            // 只补上覆写关系；返回类型等后续检查仍按擦除后的签名，和以前一样宽松。
            let unerased = !exact
                && !by_erasure
                && erase
                && candidate.type_params.len() == src.n_type_params
                && owner_data.type_params.is_empty()
                && (owner_data.outer.is_none() || owner_data.is_interface())
                && src.params.iter().zip(&super_sig.params).all(|(own, sup)| {
                    !sup.contains_unknown() && same_ty(db, platform, own, &sup.subst(&subst))
                })
                && same_bounds == Some(true);
            if exact || by_erasure || unerased {
                res.methods.push(OverriddenMethod {
                    method: candidate_id,
                    subst,
                    erase,
                    exact,
                });
            } else if !candidate.flags.is_static()
                && !res.uncertain
                && !comparison.as_ref().is_some_and(|comparison| {
                    comparison.certainly_different(&Candidate {
                        id: candidate_id,
                        subst: &subst,
                        erase,
                        params: &super_params,
                    })
                })
            {
                res.uncertain = true;
            }
        }
    }
    // the overload with the same parameter types is the one that is overridden, not a possible one
    if diamond && res.undecided && res.methods.iter().any(|m| m.exact) {
        res.methods.retain(|m| m.exact);
    }
    res
}

/// 签名比不出相同时，找确定不同的地方：找到了才能断定没有覆写。代换和 [`same_ty`] 有它们算不准的
/// 情形（外层类的类型实参、还没写完的类型、`?` 隐含的上界），比不出相同不等于不同。
///
/// 没写完只影响所在的那个形参，和 javac 一样；父类型和上界靠不住时影响所有要靠代换的比较。
struct Comparison<'a> {
    db: &'a dyn Db,
    platform: hir::Platform,
    src: &'a OverrideSource<'a>,
    object: Ty,
    /// 继承链上的父类型：没写完是 `None`，否则是里面有没有外层类的类型实参
    supertypes: OnceCell<Option<bool>>,
    own_bounds: OnceCell<bool>,
}

/// 和 [`Comparison::src`] 比较的父类型方法。
struct Candidate<'a> {
    id: MethodId,
    subst: &'a Subst,
    erase: bool,
    /// 代换（经由原始类型时再擦除）之后的形参
    params: &'a [Ty],
}

impl<'a> Comparison<'a> {
    fn new(db: &'a dyn Db, platform: hir::Platform, src: &'a OverrideSource<'a>) -> Self {
        Comparison {
            db,
            platform,
            src,
            object: Ty::object(db, platform),
            supertypes: OnceCell::new(),
            own_bounds: OnceCell::new(),
        }
    }

    fn certainly_different(&self, candidate: &Candidate<'_>) -> bool {
        let sig = hir::method_sig_from(self.db, self.platform, candidate.id);
        // 类本身就不同时不用看类型实参和代换
        let any_param = |differs: &dyn Fn(usize, &Ty) -> bool| {
            self.src.params.iter().enumerate().any(|(i, own)| {
                differs(i, own) && self.is_written(candidate.id, i, own, &sig.params[i])
            })
        };
        let Some(outer_args) = *self.supertypes.get_or_init(|| self.supertypes()) else {
            return false;
        };
        if any_param(&|i, own| self.heads_differ(own, &sig.params[i])) {
            return true;
        }

        let own_generic = self.src.n_type_params > 0;
        // 菱形匿名类可能丢了推断出的父类型实参，看上去像原始类型
        let lost_args = self.src.is_anonymous
            && candidate.erase
            && [self.src.params, candidate.params, &sig.params]
                .iter()
                .any(|tys| tys.iter().any(|ty| ty.mentions_params_where(&|_| true)));
        if outer_args || lost_args || !self.bounds_are_valid(candidate.id) {
            return false;
        }
        let Some(owner) = class_header(self.db, candidate.id.class) else {
            return false;
        };
        let substituted = |i: usize| self.substitute(candidate, &sig.params[i]);
        let differs = if !candidate.erase {
            any_param(&|i, own| self.differs(own, &substituted(i)))
                || own_generic && self.bounds_differ(candidate)
        } else if !owner.type_params.is_empty() {
            any_param(&|i, own| self.differs(own, &candidate.params[i]))
        } else if owner.outer.is_none() || owner.is_interface() || owner.flags.is_static() {
            // 原始类型只擦除泛型类自己的成员
            any_param(&|i, own| self.differs(own, &candidate.params[i]))
                && (any_param(&|i, own| self.differs(own, &substituted(i)))
                    || own_generic && self.bounds_differ(candidate))
        } else {
            false
        };
        differs
            && (own_generic
                || any_param(&|i, own| {
                    self.differs(
                        own,
                        &self.erase_declared(candidate, &candidate.params[i], 0),
                    )
                }))
    }

    /// 擦除和代换都改变不了的差别：不同的类，类和数组、基本类型，类型参数和它们。
    fn heads_differ(&self, own: &Ty, declared: &Ty) -> bool {
        match (own, declared) {
            (Ty::Class(a, _), Ty::Class(b, _)) => !self.same_class(*a, *b),
            (Ty::Array(a), Ty::Array(b)) => self.heads_differ(a, b),
            (_, Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_)) => self.differs(own, declared),
            _ => false,
        }
    }

    /// 第 `i` 个形参的类型在两边都写完了，也不带外层类的类型实参。
    fn is_written(&self, candidate: MethodId, i: usize, own: &Ty, declared: &Ty) -> bool {
        self.args_match(own)
            && self.args_match(declared)
            && (!self.mentions_raw(own)
                || self
                    .src
                    .method
                    .is_some_and(|method| !param_has_empty_type_args(self.db, method, i)))
            && (!self.mentions_raw(declared) || !param_has_empty_type_args(self.db, candidate, i))
    }

    /// 每个类的类型实参要么没写，要么和它声明的一样多，并且都是引用类型。
    fn args_match(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class, args) => {
                args.is_empty()
                    || args.len() == self.type_param_count(*class)
                        && args.iter().all(|arg| match arg {
                            Ty::Primitive(_) => false,
                            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
                                !matches!(**bound, Ty::Primitive(_)) && self.args_match(bound)
                            }
                            _ => self.args_match(arg),
                        })
            }
            Ty::Array(element) => self.args_match(element),
            Ty::Unknown | Ty::Wildcard(Wildcard::Capture { .. }) => false,
            _ => true,
        }
    }

    fn mentions_raw(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class, args) if args.is_empty() => self.type_param_count(*class) > 0,
            Ty::Class(_, args) => args.iter().any(|ty| self.mentions_raw(ty)),
            Ty::Array(ty) | Ty::Wildcard(Wildcard::Extends(ty) | Wildcard::Super(ty)) => {
                self.mentions_raw(ty)
            }
            _ => false,
        }
    }

    fn type_param_count(&self, class: ClassId) -> usize {
        class_header(self.db, class).map_or(0, |data| data.type_params.len())
    }

    fn supertypes(&self) -> Option<bool> {
        let Ty::Class(root, root_args) = self.src.root else {
            return None;
        };
        let mut outer_args = false;
        for class in std::iter::once(*root).chain(
            hir::all_supers_from(self.db, self.platform, *root)
                .iter()
                .copied(),
        ) {
            // 菱形匿名类的父类型实参是推断出来的，放在 `root` 上
            let inferred = class == *root
                && !root_args.is_empty()
                && !root_args.iter().any(Ty::contains_unknown)
                && hir::is_diamond_anonymous(self.db, class);
            if inferred {
                continue;
            }
            let supers = hir::class_supertypes_from(self.db, self.platform, class);
            for sup in supers.iter() {
                let Ty::Class(id, args) = sup else {
                    continue;
                };
                let has_outer_args = args.len() > self.type_param_count(*id)
                    && std::iter::successors(hir::outer_class(self.db, *id), |c| {
                        hir::outer_class(self.db, *c)
                    })
                    .any(|outer| self.type_param_count(outer) > 0);
                outer_args |= has_outer_args;
                if args.iter().any(Ty::is_wildcard) || !has_outer_args && !self.args_match(sup) {
                    return None;
                }
            }
            if supers.iter().any(|sup| self.mentions_raw(sup))
                && header_has_empty_type_args(self.db, class)
            {
                return None;
            }
        }
        Some(outer_args)
    }

    /// 两个方法和它们所在的类的类型参数上界都解析得出来，也都合法。
    fn bounds_are_valid(&self, candidate: MethodId) -> bool {
        *self.own_bounds.get_or_init(|| {
            self.valid_bounds(
                GenericOwner::Class(self.src.class),
                self.type_param_count(self.src.class),
            ) && self.src.method.is_none_or(|method| {
                self.valid_bounds(GenericOwner::Method(method), self.src.n_type_params)
            })
        }) && self.valid_bounds(
            GenericOwner::Class(candidate.class),
            self.type_param_count(candidate.class),
        ) && self.valid_bounds(
            GenericOwner::Method(candidate),
            hir::method_sig_from(self.db, self.platform, candidate).n_type_params as usize,
        )
    }

    fn valid_bounds(&self, owner: GenericOwner, count: usize) -> bool {
        let mut raw = false;
        let valid = (0..count as u32).all(|idx| {
            let bounds =
                hir::type_param_bounds_from(self.db, self.platform, TypeParamId { owner, idx });
            raw |= bounds.iter().any(|bound| self.mentions_raw(bound));
            bounds.iter().enumerate().all(|(i, bound)| {
                let is_legal = match bound {
                    Ty::Class(class, _) => {
                        i == 0
                            || class_header(self.db, *class).is_some_and(|data| data.is_interface())
                    }
                    Ty::TypeParam(_) => bounds.len() == 1,
                    _ => false,
                };
                is_legal
                    && self.args_match(bound)
                    && !bound.contains_unknown()
                    // 循环的上界擦除不了
                    && !bound.erasure(self.db, self.platform).contains_unknown()
            })
        });
        valid
            && !(raw
                && match owner {
                    GenericOwner::Class(class) => header_has_empty_type_args(self.db, class),
                    GenericOwner::Method(method) => {
                        header_has_empty_type_args_of(self.db, Definition::Method(method))
                    }
                })
    }

    /// 代换声明里的一个类型；有类的类型参数没有实参可换时是 `Unknown`。
    fn substitute(&self, candidate: &Candidate<'_>, ty: &Ty) -> Ty {
        let unbound = |p: TypeParamId| {
            matches!(p.owner, GenericOwner::Class(_)) && !candidate.subst.contains(p)
        };
        if ty.mentions_params_where(&unbound) {
            return Ty::Unknown;
        }
        ty.subst(candidate.subst)
    }

    /// 擦除形参。`<S extends T> S save(S)` 在 `I<Foo>` 里擦除成 `save(Foo)`，[`Ty::erasure`] 却按
    /// 声明处的上界擦除成 `save(Object)`。
    fn erase_declared(&self, candidate: &Candidate<'_>, ty: &Ty, depth: u32) -> Ty {
        match ty {
            Ty::Array(element) => Ty::array(self.erase_declared(candidate, element, depth)),
            Ty::TypeParam(p) if p.owner == GenericOwner::Method(candidate.id) => {
                match hir::type_param_bounds_from(self.db, self.platform, *p).first() {
                    _ if depth > 16 => Ty::Unknown,
                    Some(bound) => self.erase_declared(
                        candidate,
                        &self.substitute(candidate, bound),
                        depth + 1,
                    ),
                    None => self.object.clone(),
                }
            }
            _ => ty.erasure(self.db, self.platform),
        }
    }

    /// 两个类型参数个数相同的泛型方法，有一对类型参数的上界确定不同。
    fn bounds_differ(&self, candidate: &Candidate<'_>) -> bool {
        let Some(method) = self.src.method else {
            return false;
        };
        let bounds = |method, idx| {
            let owner = GenericOwner::Method(method);
            hir::type_param_bounds_from(self.db, self.platform, TypeParamId { owner, idx })
        };
        (0..self.src.n_type_params as u32).any(|idx| {
            let mut own = bounds(method, idx).to_vec();
            let mut sup: Vec<Ty> = bounds(candidate.id, idx)
                .iter()
                .map(|bound| self.substitute(candidate, bound))
                .collect();
            // 没写上界的类型参数在 class 文件里记着 `Object`
            own.retain(|bound| *bound != self.object);
            sup.retain(|bound| *bound != self.object);
            !sup.iter().any(Ty::contains_unknown)
                && (own.len() != sup.len()
                    || own
                        .iter()
                        .any(|own| sup.iter().all(|sup| self.differs(own, sup))))
        })
    }

    fn same_class(&self, a: ClassId, b: ClassId) -> bool {
        a == b
            || matches!(
                (class_header(self.db, a), class_header(self.db, b)),
                (Some(a), Some(b)) if a.binary_name == b.binary_name
            )
    }

    fn differs(&self, a: &Ty, b: &Ty) -> bool {
        match (a, b) {
            (Ty::Class(x, xs), Ty::Class(y, ys)) => {
                !self.same_class(*x, *y) || self.args_differ(*x, xs, ys)
            }
            (Ty::Array(a), Ty::Array(b)) => self.differs(a, b),
            (Ty::TypeParam(a), Ty::TypeParam(b)) => {
                a != b && self.in_scope(*a) && self.in_scope(*b)
            }
            (Ty::TypeParam(p), Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_))
            | (Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_), Ty::TypeParam(p)) => {
                self.in_scope(*p)
            }
            (
                Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_),
                Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_),
            ) => a != b,
            _ => false,
        }
    }

    fn args_differ(&self, class: ClassId, xs: &[Ty], ys: &[Ty]) -> bool {
        let n = self.type_param_count(class);
        match (xs.len(), ys.len()) {
            (0, 0) => false,
            (0, len) | (len, 0) => len == n,
            (x, y) if x == n && y == n => xs
                .iter()
                .zip(ys)
                .enumerate()
                .any(|(idx, (x, y))| self.arg_differs(class, idx as u32, x, y)),
            // 还有外层类的类型实参，它们不一定记得对
            _ => false,
        }
    }

    fn arg_differs(&self, class: ClassId, idx: u32, x: &Ty, y: &Ty) -> bool {
        match (x, y) {
            (Ty::Unknown | Ty::Wildcard(Wildcard::Capture { .. }), _)
            | (_, Ty::Unknown | Ty::Wildcard(Wildcard::Capture { .. })) => false,
            (Ty::Wildcard(Wildcard::Extends(x)), Ty::Wildcard(Wildcard::Extends(y)))
            | (Ty::Wildcard(Wildcard::Super(x)), Ty::Wildcard(Wildcard::Super(y))) => {
                self.differs(x, y)
            }
            (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Unbounded)) => false,
            (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Extends(bound)))
            | (Ty::Wildcard(Wildcard::Extends(bound)), Ty::Wildcard(Wildcard::Unbounded)) => self
                .excludes_implied_bound(
                    TypeParamId {
                        owner: GenericOwner::Class(class),
                        idx,
                    },
                    bound,
                ),
            (Ty::Wildcard(_), _) | (_, Ty::Wildcard(_)) => true,
            _ => self.differs(x, y),
        }
    }

    /// `?` 的上界是类型参数声明的上界，它是 `bound` 的子类型时 `?` 和 `? extends bound` 相同。只比擦除：
    /// 擦除了都不是子类型，就一定不是。
    fn excludes_implied_bound(&self, param: TypeParamId, bound: &Ty) -> bool {
        let bound = bound.erasure(self.db, self.platform);
        if bound == self.object || bound.contains_unknown() {
            return false;
        }
        let GenericOwner::Class(owner) = param.owner else {
            return false;
        };
        self.valid_bounds(param.owner, self.type_param_count(owner))
            && hir::type_param_bounds_from(self.db, self.platform, param)
                .iter()
                .all(|declared| {
                    let Ty::Class(class, _) = declared else {
                        return false;
                    };
                    self.has_known_supertypes(*class)
                        && !hir::is_subtype(self.db, self.platform, &Ty::class(*class), &bound)
                })
    }

    fn has_known_supertypes(&self, class: ClassId) -> bool {
        std::iter::once(class)
            .chain(
                hir::all_supers_from(self.db, self.platform, class)
                    .iter()
                    .copied(),
            )
            .all(|class| {
                class_header(self.db, class).is_some()
                    && !hir::class_supertypes_from(self.db, self.platform, class)
                        .iter()
                        .any(Ty::contains_unknown)
            })
    }

    /// 签名里可以直接提到的类型参数。别的是没有代换掉的，代表什么说不准。
    fn in_scope(&self, p: TypeParamId) -> bool {
        match p.owner {
            GenericOwner::Class(owner) => {
                std::iter::successors(Some(self.src.class), |c| hir::outer_class(self.db, *c))
                    .any(|c| c == owner)
            }
            // 没有 `MethodId` 的泛型方法和父类型方法的类型参数对应不起来
            GenericOwner::Method(_) => self.src.n_type_params == 0 || self.src.method.is_some(),
        }
    }
}

fn decl_node(db: &dyn Db, def: Definition) -> Option<SyntaxNode> {
    let source = def.source(db)?;
    base_db::parse(db, source.file)
        .syntax_node()
        .covering_element(source.full_range)
        .ancestors()
        .find(|n| n.text_range() == source.full_range)
}

/// 空的类型实参列表：写到一半的 `List<>` 解析出来和原始类型一样，要看源代码才分得开。
fn has_empty_type_args(node: &SyntaxNode) -> bool {
    node.descendants()
        .filter_map(ast::TypeArgList::cast)
        .any(|args| args.args().next().is_none())
}

fn param_has_empty_type_args(db: &dyn Db, method: MethodId, i: usize) -> bool {
    decl_node(db, Definition::Method(method))
        .and_then(ast::MethodDecl::cast)
        .and_then(|method| method.param_list())
        .and_then(|list| list.params().filter(|p| p.name().is_some()).nth(i))
        .is_some_and(|param| has_empty_type_args(param.syntax()))
}

fn header_has_empty_type_args(db: &dyn Db, class: ClassId) -> bool {
    header_has_empty_type_args_of(db, Definition::Class(class))
}

/// 类或方法的声明里，类体、方法体和形参以外的部分。匿名类看 `new` 表达式里的类型。
fn header_has_empty_type_args_of(db: &dyn Db, def: Definition) -> bool {
    let node = decl_node(db, def).and_then(|node| match node.kind() {
        SyntaxKind::CLASS_BODY => node.parent(),
        _ => Some(node),
    });
    node.is_some_and(|node| {
        node.children()
            .filter(|n| {
                !matches!(
                    n.kind(),
                    SyntaxKind::CLASS_BODY
                        | SyntaxKind::BLOCK
                        | SyntaxKind::PARAM_LIST
                        | SyntaxKind::ARG_LIST
                )
            })
            .any(|n| has_empty_type_args(&n))
    })
}

/// 经由原始类型继承来的父类型：某个父类型（或类自己）把它、或它的某个子类型写成了原始类型。
/// 原始类型的成员签名和它的父类型都要擦除（JLS §4.8），不能把类型参数换成 `Object` 了事：
/// `implements Foo` 时 `Supplier<Optional<T>> get()` 的签名是 `Supplier get()`。
pub fn raw_inherited_classes(db: &dyn Db, class: ClassId) -> rustc_hash::FxHashSet<ClassId> {
    let platform = hir::Platform::of_class(db, class);
    let mut raw = rustc_hash::FxHashSet::default();
    raw_supertypes_of_chain(db, platform, class, &mut raw);
    raw
}

/// 从一个（可能带类型实参的）类型出发的原始继承：根类型自己是原始类型时它也算，
/// 之后和 [`raw_inherited_classes`] 一样看继承链上的声明。
pub fn raw_inherited_from_ty(db: &dyn Db, root: &Ty) -> rustc_hash::FxHashSet<ClassId> {
    raw_inherited_from_ty_from(db, hir::Platform::of_workspace(db), root)
}

/// [`raw_inherited_from_ty`] as the code of `platform` compiles against them.
pub fn raw_inherited_from_ty_from(
    db: &dyn Db,
    platform: hir::Platform,
    root: &Ty,
) -> rustc_hash::FxHashSet<ClassId> {
    let mut raw = rustc_hash::FxHashSet::default();
    let Ty::Class(class, args) = root else {
        return raw;
    };
    if args.is_empty()
        && class_header(db, *class).is_some_and(|data| !data.type_params.is_empty())
        && raw.insert(*class)
    {
        raw.extend(hir::all_supers_from(db, platform, *class).iter().copied());
    }
    raw_supertypes_of_chain(db, platform, *class, &mut raw);
    raw
}

fn raw_supertypes_of_chain(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    raw: &mut rustc_hash::FxHashSet<ClassId>,
) {
    for current in
        std::iter::once(class).chain(hir::all_supers_from(db, platform, class).iter().copied())
    {
        for sup in hir::class_supertypes_from(db, platform, current).iter() {
            if let Ty::Class(id, _) = sup {
                if is_raw(db, sup) && raw.insert(*id) {
                    raw.extend(hir::all_supers_from(db, platform, *id).iter().copied());
                }
            }
        }
    }
}

/// 泛型方法 `own` 和 `sup` 的类型参数个数相同，按位置对应后上界是否也相同；有解析不出来的上界时
/// 返回 `None`。`subst` 把 `sup` 的签名换成 `own` 所在类看到的样子。
pub fn same_type_param_bounds(
    db: &dyn Db,
    platform: hir::Platform,
    own: MethodId,
    sup: MethodId,
    subst: &Subst,
) -> Option<bool> {
    let object = Ty::object(db, platform);
    let bounds = |method, idx, subst: &Subst| -> Vec<Ty> {
        let owner = GenericOwner::Method(method);
        hir::type_param_bounds_from(db, platform, hir::TypeParamId { owner, idx })
            .iter()
            .map(|bound| bound.subst(subst))
            // 没写上界的类型参数在 class 文件里记着 `Object`
            .filter(|bound| !same_ty(db, platform, bound, &object))
            .collect()
    };
    let mut same = true;
    for idx in 0..method_sig(db, own).n_type_params {
        // `own` 的上界里和 `subst` 同名的类型参数是它自己看到的那个（内部类继承外层类），不代换
        let own = bounds(own, idx, &Subst::empty());
        let sup = bounds(sup, idx, subst);
        if own.iter().chain(&sup).any(Ty::contains_unknown) {
            return None;
        }
        // 交叉类型的上界不看先后，和 javac 一样
        same &= own.len() == sup.len()
            && own
                .iter()
                .all(|own| sup.iter().any(|sup| same_ty(db, platform, own, sup)));
    }
    Some(same)
}

pub fn erase_if(db: &dyn Db, platform: hir::Platform, ty: Ty, erase: bool) -> Ty {
    if erase {
        ty.erasure(db, platform)
    } else {
        ty
    }
}

pub fn visibility_rank(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Private => 0,
        Visibility::Package => 1,
        Visibility::Protected => 2,
        Visibility::Public => 3,
    }
}

/// 两个类型相同：结构相同，类按二进制名比（同名类的两份副本算同一个，方法里的局部类和
/// 同名的成员类不是同一个）。
/// 无界通配符 `?` 与 `? extends Object` 也等价。
pub fn same_ty(db: &dyn Db, platform: hir::Platform, a: &Ty, b: &Ty) -> bool {
    if a == b {
        return true;
    }
    // 类型参数 T 代换成 Object 后，`? extends T` 与 `?` 等价。
    match (a, b) {
        (Ty::Wildcard(Wildcard::Unbounded), Ty::Wildcard(Wildcard::Extends(bound)))
        | (Ty::Wildcard(Wildcard::Extends(bound)), Ty::Wildcard(Wildcard::Unbounded)) => {
            same_ty(db, platform, bound, &Ty::object(db, platform))
        }
        (Ty::Class(ac, aa), Ty::Class(bc, ba)) => {
            ac.binary_name(db) == bc.binary_name(db)
                && hir::same_args(db, platform, *ac, aa, ba, &|a, b| {
                    same_ty(db, platform, a, b)
                })
        }
        (Ty::Array(a), Ty::Array(b))
        | (Ty::Wildcard(Wildcard::Extends(a)), Ty::Wildcard(Wildcard::Extends(b)))
        | (Ty::Wildcard(Wildcard::Super(a)), Ty::Wildcard(Wildcard::Super(b))) => {
            same_ty(db, platform, a, b)
        }
        _ => {
            !a.mentions_params_where(&|_| true)
                && !b.mentions_params_where(&|_| true)
                && a.display_qualified(db) == b.display_qualified(db)
        }
    }
}

/// 类类型是原始类型（泛型类不带类型实参）。
pub fn is_raw(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Class(class, args) => {
            args.is_empty() && class_header(db, *class).is_some_and(|d| !d.type_params.is_empty())
        }
        Ty::Array(element) => is_raw(db, element),
        _ => false,
    }
}
