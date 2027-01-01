//! 类型层：类型表示、子类型、成员查找、重载决议、方法体推断。

mod body_tree;
mod constness;
mod infer;
mod lombok;
mod lower;
mod members;
mod method_resolution;
mod record_pattern;
mod subtype;
mod ty;

pub use crate::{
    body_tree::{body_member, body_tree, BodyTree},
    infer::{
        body_key, body_syntax, can_complete_normally, infer, infer_annotation_value,
        static_members_are_known, BodyId, BodyKey, CallInfo, InferDiagnostic, InferDiagnosticKind,
        InferenceResult, LocalData, LocalId, LocalKind, Resolution,
    },
    lombok::{lombok_adds_constructors, lombok_may_add_method, lombok_may_add_static},
    lower::{
        anonymous_ty, class_supertypes, class_supertypes_from, denotable, field_data, field_flags,
        field_sig, field_ty, field_ty_from, is_diamond_anonymous, lower_type_ref, method_data,
        method_flags, method_sig, method_sig_from, non_interface_components, this_ty,
        type_param_bounds, type_param_bounds_from, FieldSig, MethodSig,
    },
    members::{
        all_fields, all_fields_matching, all_methods, all_methods_matching, constructors,
        functional_method, inherited_field, is_accessible, is_accessible_from, is_accessible_via,
        is_accessible_via_from, is_constructor_accessible, is_object_method, lookup_field,
        lookup_methods, FieldCandidate, InheritedField, MethodCandidate,
    },
    method_resolution::{resolve_call, Arg, Call, Inference},
    record_pattern::{infer_record_type_args, record_component_types},
    subtype::{
        all_super_tys, binary_numeric_promotion, find_super, find_super_keeping_raw, is_assignable,
        is_subtype, lub, member_super_tys, primitive_widens, same_args,
    },
    ty::{type_param_name, Subst, Ty, Wildcard},
};

/// 暂停（`true`）或恢复本 crate 所有带 LRU 查询的上限，见 `ide::AnalysisHost::release_replaced_results`。
pub fn suspend_lru(db: &mut dyn base_db::Db, suspend: bool) {
    body_tree::suspend_lru(db, suspend);
    infer::suspend_lru(db, suspend);
}
