//! 链式候选：期望类型已知时，`order.|` 里给出 `customer().name()` 这样两跳到达期望类型的成员链；
//! 表达式位置（`String s = |`）上以作用域里的变量为起点，给出 `order.customer().name()`。

use std::cmp::Ordering;

use hir::{
    all_fields, all_methods, class_data, is_accessible_via, is_assignable, this_ty, ClassId,
    LocalData, LocalKind, Ty,
};
use ide_db::SymbolKind;
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::{
    context::{CompletionContext, Following},
    item::{score, CompletionItem, CompletionItemKind, CompletionResolve, Completions},
};

/// 前缀为空时最多给几条：不让链式候选淹没列表
const EMPTY_PREFIX_CAP: usize = 5;
/// 一次请求里最多往下走多少个不同的中间类型，成员很多的模型上也不会失控
const WALK_BUDGET: usize = 32;
/// `Object` 的方法：返回类型碰巧合适也没有意义
const NOISE: [&str; 8] = [
    "getClass",
    "hashCode",
    "toString",
    "clone",
    "wait",
    "notify",
    "notifyAll",
    "finalize",
];

/// 链上的一跳：可访问的、无参的实例方法或实例字段。
#[derive(Clone)]
struct Step {
    name: SmolStr,
    is_method: bool,
    class: ClassId,
    idx: u32,
    deprecated: bool,
}

impl Step {
    fn label_len(&self) -> usize {
        self.name.len() + if self.is_method { 2 } else { 0 }
    }

    fn push_label(&self, out: &mut String) {
        out.push_str(&self.name);
        if self.is_method {
            out.push_str("()");
        }
    }
}

/// 链的起点。`receiver.|` 里是接收者本身（`name` 为空，链里不写它）；表达式位置上是作用域里的
/// 局部变量或字段，`name` 是链的第一段，前缀作用在它上面。
pub(crate) struct Root {
    name: SmolStr,
    ty: Ty,
    deprecated: bool,
}

/// 第二跳：类型已经确认能赋给期望类型。
#[derive(Clone)]
struct Last {
    step: Step,
    ty: Ty,
    exact: bool,
}

/// 起点上的一跳到了哪里。
enum Reach {
    /// 类型还要再走一跳
    Middle,
    /// 类型已经能赋给期望类型：表达式位置上这一跳本身就是一条链（`order.customer()`），
    /// `receiver.|` 里它是直接成员，不重复给
    Fits { exact: bool },
}

struct First {
    step: Step,
    ty: Ty,
    root: usize,
    reach: Reach,
}

struct Chain {
    first: usize,
    /// 只有一跳时为空
    last: Option<Last>,
    score: i32,
}

/// 一次请求里每个类型能不能赋给期望类型：模型里返回类型大量重复（`int`、`String`），不重复判断
struct Fits<'a> {
    db: &'a dyn hir::Db,
    expected: &'a Ty,
    cache: FxHashMap<Ty, bool>,
}

impl Fits<'_> {
    fn check(&mut self, ty: &Ty) -> bool {
        if let Some(&fits) = self.cache.get(ty) {
            return fits;
        }
        let fits = !ty.is_unknown() && *ty != Ty::Void && is_assignable(self.db, ty, self.expected);
        self.cache.insert(ty.clone(), fits);
        fits
    }
}

/// 起点上的一跳：类类型、不是起点自己的类型（`parent().parent()` 那样的环）、不是 `Object` 时
/// 可以继续往下走；已经能赋给期望类型的，只有表达式位置上才算一条链。
fn reach_of(
    fits: &mut Fits<'_>,
    ty: &Ty,
    root: ClassId,
    object: &Ty,
    in_expr: bool,
) -> Option<Reach> {
    let walkable = matches!(ty, Ty::Class(class, _) if *class != root) && ty != object;
    if !in_expr && !walkable {
        return None;
    }
    if fits.check(ty) {
        in_expr.then(|| Reach::Fits {
            exact: ty == fits.expected,
        })
    } else {
        walkable.then_some(Reach::Middle)
    }
}

/// 起点上的一跳。`receiver.|` 里第一段要匹配前缀，类型是可以继续往下走的中间类型；
/// 表达式位置上前缀已经用在起点的名字上，这里不再过滤，类型直接到达期望类型的也算。
fn first_steps(
    ctx: &CompletionContext<'_>,
    root: &Root,
    root_idx: usize,
    root_class: ClassId,
    fits: &mut Fits<'_>,
    out: &mut Vec<First>,
) {
    let db = ctx.db;
    let in_expr = !root.name.is_empty();
    let object = Ty::object(db);
    for field in all_fields(db, &root.ty) {
        let Some(data) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = data.fields.get(field.id.idx as usize) else {
            continue;
        };
        if f.flags.is_static()
            || f.is_enum_constant()
            || (!in_expr && !Completions::matches(ctx, &f.name))
            || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, &root.ty)
        {
            continue;
        }
        let Some(reach) = reach_of(fits, &field.ty, root_class, &object, in_expr) else {
            continue;
        };
        out.push(First {
            step: Step {
                name: f.name.clone(),
                is_method: false,
                class: field.id.class,
                idx: field.id.idx,
                deprecated: f.flags.is_deprecated(),
            },
            ty: field.ty,
            root: root_idx,
            reach,
        });
    }
    for method in all_methods(db, &root.ty) {
        let Some(data) = class_data(db, method.id.class) else {
            continue;
        };
        let Some(m) = data.methods.get(method.id.idx as usize) else {
            continue;
        };
        if !m.params.is_empty()
            || m.flags.is_static()
            || (!in_expr && !Completions::matches(ctx, &m.name))
            || NOISE.contains(&m.name.as_str())
            || !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, &root.ty)
        {
            continue;
        }
        let ret = method.ret_ty(db);
        let Some(reach) = reach_of(fits, &ret, root_class, &object, in_expr) else {
            continue;
        };
        out.push(First {
            step: Step {
                name: m.name.clone(),
                is_method: true,
                class: method.id.class,
                idx: method.id.idx,
                deprecated: m.flags.is_deprecated(),
            },
            ty: ret,
            root: root_idx,
            reach,
        });
    }
}

/// `middle` 上类型能赋给期望类型的一跳。先比类型再看别的：大多数成员在这里就被排除，不会分配。
fn last_steps(ctx: &CompletionContext<'_>, middle: &Ty, fits: &mut Fits<'_>) -> Vec<Last> {
    let db = ctx.db;
    let mut res = Vec::new();
    for field in all_fields(db, middle) {
        let Some(data) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = data.fields.get(field.id.idx as usize) else {
            continue;
        };
        if f.flags.is_static()
            || f.is_enum_constant()
            || !fits.check(&field.ty)
            || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, middle)
        {
            continue;
        }
        res.push(Last {
            step: Step {
                name: f.name.clone(),
                is_method: false,
                class: field.id.class,
                idx: field.id.idx,
                deprecated: f.flags.is_deprecated(),
            },
            exact: field.ty == *fits.expected,
            ty: field.ty,
        });
    }
    for method in all_methods(db, middle) {
        let Some(data) = class_data(db, method.id.class) else {
            continue;
        };
        let Some(m) = data.methods.get(method.id.idx as usize) else {
            continue;
        };
        if !m.params.is_empty() || m.flags.is_static() {
            continue;
        }
        let ret = method.ret_ty(db);
        if !fits.check(&ret)
            || NOISE.contains(&m.name.as_str())
            || !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, middle)
        {
            continue;
        }
        res.push(Last {
            step: Step {
                name: m.name.clone(),
                is_method: true,
                class: method.id.class,
                idx: method.id.idx,
                deprecated: m.flags.is_deprecated(),
            },
            exact: ret == *fits.expected,
            ty: ret,
        });
    }
    res
}

fn by_rank<'a>(roots: &'a [Root], firsts: &'a [First]) -> impl Fn(&Chain, &Chain) -> Ordering + 'a {
    move |a, b| {
        let (fa, fb) = (&firsts[a.first], &firsts[b.first]);
        let len = |c: &Chain, f: &First| {
            let root = &roots[f.root].name;
            let root = if root.is_empty() { 0 } else { root.len() + 1 };
            root + f.step.label_len() + c.last.as_ref().map_or(0, |l| 1 + l.step.label_len())
        };
        let last_name = |c: &Chain| c.last.as_ref().map(|l| l.step.name.clone());
        b.score
            .cmp(&a.score)
            .then_with(|| len(a, fa).cmp(&len(b, fb)))
            .then_with(|| roots[fa.root].name.cmp(&roots[fb.root].name))
            .then_with(|| fa.step.name.cmp(&fb.step.name))
            .then_with(|| last_name(a).cmp(&last_name(b)))
    }
}

/// 期望类型已知且有意义、功能没关、后面也不是在改写现有的调用时，返回期望类型。
fn expected_of<'a>(ctx: &'a CompletionContext<'_>) -> Option<&'a Ty> {
    let expected = ctx.expected_ty.as_ref()?;
    // 后面已经有 `(`、`.` 时是在改写现有的调用，插入整条链会弄坏它
    if ctx.config.chain_limit == 0 || ctx.following != Following::Other {
        return None;
    }
    if matches!(
        expected,
        Ty::Void | Ty::Null | Ty::Unknown | Ty::TypeParam(_)
    ) || *expected == Ty::object(ctx.db)
    {
        return None;
    }
    Some(expected)
}

/// 表达式位置上要不要收集链的起点。
pub(crate) fn applies_in_expr(ctx: &CompletionContext<'_>) -> bool {
    expected_of(ctx).is_some()
}

/// 作用域里的局部变量、形参作为链的起点（`order.customer().name()`）。
pub(crate) fn add_local_root(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    local: &LocalData,
) {
    if local.kind == LocalKind::LocalClassMethod
        || !matches!(local.ty, Ty::Class(..))
        || !Completions::matches(ctx, &local.name)
    {
        return;
    }
    acc.chain_roots.push(Root {
        name: local.name.clone(),
        ty: local.ty.clone(),
        deprecated: false,
    });
}

/// `receiver.|` 的链式候选。只在期望类型已知且有意义时给，排在所有直接成员后面。
pub(crate) fn chain_members(acc: &mut Completions, ctx: &CompletionContext<'_>, receiver: &Ty) {
    let (Some(expected), Ty::Class(..)) = (expected_of(ctx), receiver) else {
        return;
    };
    // 链式候选必须排在每一个直接成员后面
    let floor = acc
        .items
        .iter()
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER);
    let root = Root {
        name: SmolStr::default(),
        ty: receiver.clone(),
        deprecated: false,
    };
    offer(acc, ctx, expected, &[root], floor);
}

/// `String s = |`、`foo(|)`：作用域里的局部变量和实例字段作为起点，给 `order.customer().name()`。
/// 要在直接候选（局部变量、成员、常量、工厂方法）都加完之后调用。
pub(crate) fn chain_expr(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let Some(expected) = expected_of(ctx) else {
        acc.chain_roots.clear();
        return;
    };
    let db = ctx.db;
    let mut roots = std::mem::take(&mut acc.chain_roots);
    // 内层的同名声明遮蔽外层的：已经有这个名字的起点，外层的字段不再给
    for &class in ctx.enclosing_classes() {
        // 静态上下文里只有静态字段能不加限定地用
        let has_instance = ctx.has_instance_of(class);
        let this = this_ty(db, class);
        for field in all_fields(db, &this) {
            let Some(data) = class_data(db, field.id.class) else {
                continue;
            };
            let Some(f) = data.fields.get(field.id.idx as usize) else {
                continue;
            };
            if f.is_enum_constant()
                || (!f.flags.is_static() && !has_instance)
                || !matches!(field.ty, Ty::Class(..))
                || !Completions::matches(ctx, &f.name)
                || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, &this)
                || roots.iter().any(|r| r.name == f.name)
            {
                continue;
            }
            roots.push(Root {
                name: f.name.clone(),
                ty: field.ty,
                deprecated: f.flags.is_deprecated(),
            });
        }
    }
    if roots.is_empty() {
        return;
    }
    // 起点只要是局部变量、形参、字段，就都属于直接候选；链必须排在它们后面
    let floor = acc
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                CompletionItemKind::Symbol(
                    SymbolKind::Local
                        | SymbolKind::Param
                        | SymbolKind::Field
                        | SymbolKind::EnumConstant
                        | SymbolKind::Method
                )
            )
        })
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER);
    offer(acc, ctx, expected, &roots, floor);
}

/// 在起点上找链、取最好的几条并加进候选。`floor` 是直接候选里最低的分数，链都排在它后面。
fn offer(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    expected: &Ty,
    roots: &[Root],
    floor: i32,
) {
    let db = ctx.db;
    let limit = ctx.config.chain_limit;
    let cap = if ctx.prefix.is_empty() {
        limit.min(EMPTY_PREFIX_CAP)
    } else {
        limit
    };
    let mut fits = Fits {
        db,
        expected,
        cache: FxHashMap::default(),
    };
    let mut firsts: Vec<First> = Vec::new();
    // 同一个中间类型被多个成员返回时只走一次，也不管是哪个起点
    let mut walked: FxHashMap<Ty, Vec<Last>> = FxHashMap::default();
    let mut chains: Vec<Chain> = Vec::new();
    // 前缀为空时所有链排在同一档，攒够最好的一档就不再往下走
    let best = floor - 3;
    let mut best_count = 0;
    // 候选被截断、或者因为预算没走到：前缀变长后可能冒出别的链，客户端要重新请求
    let mut capped = false;
    'roots: for (root_idx, root) in roots.iter().enumerate() {
        let Ty::Class(root_class, _) = &root.ty else {
            continue;
        };
        let in_expr = !root.name.is_empty();
        // 变量本身已经能赋给期望类型时它就是直接候选，再从它身上找链只是噪音（`name.trim()`）
        if in_expr && fits.check(&root.ty) {
            continue;
        }
        let start = firsts.len();
        first_steps(ctx, root, root_idx, *root_class, &mut fits, &mut firsts);
        for idx in start..firsts.len() {
            let first = &firsts[idx];
            let exact_prefix = !ctx.prefix.is_empty()
                && if in_expr {
                    root.name.starts_with(&ctx.prefix)
                } else {
                    first.step.name.starts_with(&ctx.prefix)
                };
            let prefix_rank = if exact_prefix { 0 } else { 2 };
            // 起点自己带的弃用标记也算
            let deprecated = |last: Option<&Step>| {
                if root.deprecated
                    || first.step.deprecated
                    || last.is_some_and(|step| step.deprecated)
                {
                    score::DEPRECATED
                } else {
                    0
                }
            };
            match first.reach {
                Reach::Fits { exact } => {
                    let score = floor - 1 - prefix_rank - i32::from(!exact) + deprecated(None);
                    best_count += usize::from(score == best && ctx.prefix.is_empty());
                    chains.push(Chain {
                        first: idx,
                        last: None,
                        score,
                    });
                }
                Reach::Middle => {
                    if !walked.contains_key(&first.ty) && walked.len() >= WALK_BUDGET {
                        capped = true;
                        continue;
                    }
                    let lasts = walked
                        .entry(first.ty.clone())
                        .or_insert_with(|| last_steps(ctx, &first.ty, &mut fits));
                    // 表达式位置上多一跳：`order.customer().name()` 排在 `order.count()` 后面
                    let hops = i32::from(in_expr);
                    for last in lasts.iter() {
                        let rank = prefix_rank + i32::from(!last.exact) + hops;
                        let score = floor - 1 - rank + deprecated(Some(&last.step));
                        best_count += usize::from(score == best && ctx.prefix.is_empty());
                        chains.push(Chain {
                            first: idx,
                            last: Some(last.clone()),
                            score,
                        });
                    }
                }
            }
            if best_count >= cap {
                capped |= idx + 1 < firsts.len() || root_idx + 1 < roots.len();
                break 'roots;
            }
        }
    }

    // 候选可能很多，只给前 `cap` 条：先划分再给这几条排序，不为用不上的候选分配字符串
    if chains.len() > cap {
        capped = true;
        chains.select_nth_unstable_by(cap, by_rank(roots, &firsts));
        chains.truncate(cap);
    }
    acc.chains_capped = capped;
    chains.sort_unstable_by(by_rank(roots, &firsts));
    for chain in chains {
        let first = &firsts[chain.first];
        let root = &roots[first.root];
        let (end, end_ty) = match &chain.last {
            Some(last) => (&last.step, &last.ty),
            None => (&first.step, &first.ty),
        };
        let mut label = String::with_capacity(
            root.name.len()
                + first.step.label_len()
                + 2
                + chain.last.as_ref().map_or(0, |l| l.step.label_len()),
        );
        if !root.name.is_empty() {
            label.push_str(&root.name);
            label.push('.');
        }
        first.step.push_label(&mut label);
        if let Some(last) = &chain.last {
            label.push('.');
            last.step.push_label(&mut label);
        }
        let resolve = if end.is_method {
            CompletionResolve::Method {
                class: end.class.key(db),
                idx: end.idx,
            }
        } else {
            CompletionResolve::Field {
                class: end.class.key(db),
                idx: end.idx,
            }
        };
        acc.add(CompletionItem {
            lookup: label.clone(),
            insert_text: label.clone(),
            label,
            kind: CompletionItemKind::Symbol(if end.is_method {
                SymbolKind::Method
            } else {
                SymbolKind::Field
            }),
            label_detail: None,
            detail: Some(end_ty.display(db)),
            is_snippet: false,
            source_range: ctx.source_range,
            additional_edits: Vec::new(),
            deprecated: root.deprecated
                || first.step.deprecated
                || chain.last.as_ref().is_some_and(|l| l.step.deprecated),
            score: chain.score,
            resolve: Some(resolve),
        });
    }
}
