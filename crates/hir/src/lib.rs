//! 语义层对外的门面。
//!
//! IDE 功能只通过这里和语法树打交道：给一个语法节点，问"它是什么"（[`Semantics`]），
//! 或者给一个定义，问"它在哪里声明"（[`Definition::source`]）。

mod consts;
mod definition;
mod semantics;

pub use base_db::{Db, FileId, SourceFile};
pub use hir_def::{
    all_supers, all_supers_from, binary_class, binary_field_annotation_names,
    binary_module_annotations, binary_null_annotations, binary_package_annotations,
    borrowed_member_type, borrowed_qualified_type, borrowed_simple_type, borrows_sources,
    class_at_decl, class_by_key, class_copies, class_data, class_decl_file, class_header,
    class_in_file, class_in_origin, class_in_replaced_jar, class_in_scope, class_origin,
    class_source_file, classes_on, constructor_indices, decl_header, declare_text, direct_supers,
    direct_supers_from, edit_text, explicit_import_in_replaced_jar, field_named, file_scope,
    has_copies, has_module_info_file, has_source_modules, has_versioned_copy,
    imports_static_member, in_other_source_set, is_compact_source, is_on_earlier_platform,
    is_preferred_from, is_subclass_from, is_subclass_of, is_visible_from, item_tree,
    jdk_class_by_key, library_accessors, library_class_source, library_file_owner,
    library_identity, library_method_source, local_class_declared_later, local_class_owner,
    local_null_annotation, lombok_onx_element, lookup_any_class, lookup_class, lookup_class_from,
    lower_modifiers, lower_param_type, lower_source, lower_type, member_type, method_param_names,
    methods_named, module_graph, module_import_candidates, module_imports, module_of_output,
    modules_using, nested_class, on_demand_import_candidates, only_in_library_file, outer_class,
    outermost_class, package_classes, package_exists, package_visible_from, param_null_annotation,
    permitted_subclasses, place_of, platform_module_graph, release_class_keys,
    resolve_import_class_visible, resolve_qualified_class, resolve_qualified_class_from,
    resolve_qualified_class_visible, resolve_simple_type, resolve_type_path, source_class_index,
    source_direct_subtypes, source_map, source_subclasses, subpackages, window_group,
    workspace_chunk_count, workspace_file_chunk, workspace_item_trees, AccessorKind,
    AnnotationTargets, BinaryAnnotation, ClassData, ClassHeader, ClassId, ClassKey, ClassKind,
    ClassOrigin, FieldConstant, FieldData, FieldId, FieldRef, FileScope, GenericOwner, Import,
    ItemTree, MethodData, MethodId, MethodRef, Modifiers, ModuleDeclData, ModuleGraph, ModuleInfo,
    Name, NullAnnotation, ParamData, Platform, PrimitiveType, TypeNs, TypeParamId, TypeRef,
    TypeScope, Visibility,
};
pub use hir_ty::{
    all_fields, all_fields_matching, all_methods, all_methods_matching, all_super_tys, body_key,
    body_member, body_syntax, body_tree, can_complete_normally, class_supertypes,
    class_supertypes_from, constructors, denotable, field_data, field_flags, field_ty,
    field_ty_from, find_super, find_super_keeping_raw, functional_method, infer,
    infer_annotation_value, infer_record_type_args, inherited_field, is_accessible,
    is_accessible_from, is_accessible_via, is_accessible_via_from, is_assignable,
    is_constructor_accessible, is_diamond_anonymous, is_object_method, is_subtype,
    lombok_adds_constructors, lombok_may_add_method, lombok_may_add_static, lookup_field,
    lookup_methods, lower_type_ref, lub, member_super_tys, method_data, method_flags, method_sig,
    method_sig_from, non_interface_components, record_component_types, resolve_call, same_args,
    static_members_are_known, suspend_lru, type_param_bounds, type_param_bounds_from,
    type_param_name, Arg, BodyId, BodyKey, BodyTree, CallInfo, FieldCandidate, InferDiagnostic,
    InferDiagnosticKind, InferenceResult, InheritedField, LocalData, LocalId, LocalKind,
    MethodCandidate, MethodSig, Resolution, Subst, Ty, Wildcard,
};

pub use crate::{
    consts::{
        condition_constant, expr_constant, field_certainly_not_constant, field_constant,
        local_constant, strict_expr_constant, Constant, NoConstant,
    },
    definition::{DeclSource, Definition, LocalDef},
    semantics::{this_ty, Semantics},
};
