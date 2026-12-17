//! 链式候选：期望类型已知时，`order.|` 里给出 `customer().name()` 这样两跳到达期望类型的成员链。

use hir::{all_fields, all_methods, class_data, is_accessible_via, is_assignable, ClassId, Ty};
use ide_db::SymbolKind;

use crate::{
    context::{CompletionContext, Following},
    item::{score, CompletionItem, CompletionItemKind, CompletionResolve, Completions},
};

/// 前缀为空时最多给几条：不让链式候选淹没列表
const EMPTY_PREFIX_CAP: usize = 5;
/// 一次请求里最多往下走多少个中间类型，成员很多的模型上也不会失控
const WALK_BUDGET: usize = 200;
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
struct Hop {
    name: String,
    is_method: bool,
    ty: Ty,
    deprecated: bool,
    resolve: CompletionResolve,
}

impl Hop {
    fn segment(&self) -> String {
        if self.is_method {
            format!("{}()", self.name)
        } else {
            self.name.clone()
        }
    }
}

fn hops(ctx: &CompletionContext<'_>, receiver: &Ty) -> Vec<Hop> {
    let db = ctx.db;
    let mut res = Vec::new();
    for field in all_fields(db, receiver) {
        let Some(data) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = data.fields.get(field.id.idx as usize) else {
            continue;
        };
        if f.flags.is_static()
            || f.is_enum_constant()
            || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, receiver)
        {
            continue;
        }
        res.push(Hop {
            name: f.name.to_string(),
            is_method: false,
            ty: field.ty.clone(),
            deprecated: f.flags.is_deprecated(),
            resolve: CompletionResolve::Field {
                class: field.id.class.key(db),
                idx: field.id.idx,
            },
        });
    }
    for method in all_methods(db, receiver) {
        let Some(data) = class_data(db, method.id.class) else {
            continue;
        };
        let Some(m) = data.methods.get(method.id.idx as usize) else {
            continue;
        };
        if !m.params.is_empty()
            || m.flags.is_static()
            || NOISE.contains(&m.name.as_str())
            || !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, receiver)
        {
            continue;
        }
        res.push(Hop {
            name: m.name.to_string(),
            is_method: true,
            ty: method.ret_ty(db),
            deprecated: m.flags.is_deprecated(),
            resolve: CompletionResolve::Method {
                class: method.id.class.key(db),
                idx: method.id.idx,
            },
        });
    }
    res
}

/// 中间的一跳要能继续往下取成员：普通的类类型，不是 `String` 和装箱类型（没有有用的成员）。
fn walkable(ctx: &CompletionContext<'_>, ty: &Ty, receiver: ClassId) -> Option<ClassId> {
    let Ty::Class(class, _) = ty else {
        return None;
    };
    let binary_name = class.binary_name(ctx.db);
    let skip = *class == receiver
        || &*binary_name == "java/lang/String"
        || &*binary_name == "java/lang/Object"
        || ty.unboxed(ctx.db).is_some();
    (!skip).then_some(*class)
}

/// `receiver.|` 的链式候选。只在期望类型已知且有意义时给，排在所有直接成员后面。
pub(crate) fn chain_members(acc: &mut Completions, ctx: &CompletionContext<'_>, receiver: &Ty) {
    let db = ctx.db;
    let limit = ctx.config.chain_limit;
    let (Some(expected), Ty::Class(receiver_class, _)) = (&ctx.expected_ty, receiver) else {
        return;
    };
    // 后面已经有 `(`、`.` 时是在改写现有的调用，插入整条链会弄坏它
    if limit == 0 || ctx.following != Following::Other || ctx.followed_by_paren {
        return;
    }
    if matches!(
        expected,
        Ty::Void | Ty::Null | Ty::Unknown | Ty::TypeParam(_)
    ) || *expected == Ty::object(db)
    {
        return;
    }
    let cap = if ctx.prefix.is_empty() {
        limit.min(EMPTY_PREFIX_CAP)
    } else {
        limit
    };
    // 链式候选必须排在每一个直接成员后面
    let floor = acc
        .items
        .iter()
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER);

    let mut chains: Vec<CompletionItem> = Vec::new();
    let mut walked = 0;
    for first in hops(ctx, receiver) {
        if !Completions::matches(ctx, &first.name) {
            continue;
        }
        // 这一跳自己就合适时它是直接成员，已经在列表里
        if is_assignable(db, &first.ty, expected) || walked >= WALK_BUDGET {
            continue;
        }
        if walkable(ctx, &first.ty, *receiver_class).is_none() {
            continue;
        }
        walked += 1;
        let exact_prefix = !ctx.prefix.is_empty() && first.name.starts_with(&ctx.prefix);
        for second in hops(ctx, &first.ty) {
            if second.ty == Ty::Void
                || second.ty.is_unknown()
                || !is_assignable(db, &second.ty, expected)
            {
                continue;
            }
            let label = format!("{}.{}", first.segment(), second.segment());
            let rank = if exact_prefix { 0 } else { 2 } + i32::from(second.ty != *expected);
            chains.push(CompletionItem {
                lookup: label.clone(),
                insert_text: label.clone(),
                label,
                kind: CompletionItemKind::Symbol(if second.is_method {
                    SymbolKind::Method
                } else {
                    SymbolKind::Field
                }),
                label_detail: None,
                detail: Some(second.ty.display(db)),
                is_snippet: false,
                source_range: ctx.source_range,
                additional_edits: Vec::new(),
                deprecated: first.deprecated || second.deprecated,
                score: floor - 1 - rank,
                resolve: Some(second.resolve),
            });
        }
    }
    chains.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.label.len().cmp(&b.label.len()))
            .then_with(|| a.label.cmp(&b.label))
    });
    chains.truncate(cap);
    for item in chains {
        acc.add(item);
    }
}
