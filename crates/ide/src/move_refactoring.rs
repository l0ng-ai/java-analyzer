//! Move (F6) for the dialog-driven refactoring protocol.
//!
//! `moveInfo` describes the element at the caret (a file, a type, a static member or an
//! instance method) and where it can go; `move` recomputes the edit from the current text, so
//! the server keeps no state between the two requests. See `docs/editors.md` for the wire shape.
//!
//! Supported moves: a file to another package, a type into another class or a new file, a
//! static method/field into another class, and an instance method to a field or parameter of
//! the declaring class. References are rewritten in the same edit; uses that cannot be
//! rewritten safely are left in place and reported as warnings with a location.

use base_db::{workspace, Db, SourceFile};
use hir::{
    class_data, field_ty, is_subclass_of, method_sig, outermost_class, resolve_simple_type,
    ClassId, ClassKind, Definition, Modifiers, Semantics, Ty, TypeNs, Visibility,
};
use ide_db::definition_flags;
use ide_db::TextEdit;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    hierarchy_refactor::{
        class_at, class_source, has_modifier, insertion, line_indent, member_removal,
        target_has_field_named, ClassAt, HierarchyWarning,
    },
    navigation::definition_at,
    rename::SourceChange,
    FilePosition,
};

/// The kind of element being moved, as reported by `moveInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    Type,
    StaticMember,
    InstanceMethod,
}

/// One destination the dialog can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveDestination {
    /// `package`, `class`, `newFile`, `field` or `parameter`.
    pub kind: String,
    /// Stable handle passed back to Edit.
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub detail: String,
    pub current: bool,
    /// For field/parameter destinations: the type of the field or parameter.
    pub target_type: String,
    pub is_field: bool,
}

/// The Info result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveInfo {
    pub kind: MoveKind,
    pub label: String,
    pub destinations: Vec<MoveDestination>,
}

/// The destination chosen in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveChoice {
    pub kind: String,
    pub id: String,
}

/// A move edit and the uses it leaves broken.
pub type MoveEdit = (SourceChange, Vec<HierarchyWarning>);

pub(crate) type MoveEditResult = Result<MoveEdit, Vec<String>>;

#[derive(Default)]
struct Builder {
    edits: Vec<(crate::FileId, TextEdit)>,
    creates: Vec<(crate::FileId, String, String)>,
    renames: Vec<(crate::FileId, String)>,
}

impl Builder {
    fn add(&mut self, db: &dyn Db, file: SourceFile, edit: TextEdit) {
        self.edits.push((file.file_id(db), edit));
    }

    fn finish(mut self) -> SourceChange {
        let mut seen = FxHashSet::default();
        self.edits
            .retain(|(file_id, edit)| seen.insert((*file_id, edit.range, edit.new_text.clone())));
        self.edits.sort_by_key(|(file_id, edit)| {
            (
                *file_id,
                edit.range.start(),
                std::cmp::Reverse(edit.range.end()),
            )
        });
        let mut kept: Vec<(crate::FileId, TextEdit)> = Vec::new();
        let mut last_end: FxHashMap<crate::FileId, TextSize> = FxHashMap::default();
        for (file_id, edit) in self.edits {
            let end = last_end.entry(file_id).or_insert_with(|| TextSize::from(0));
            if edit.range.start() < *end {
                continue;
            }
            *end = edit.range.end();
            kept.push((file_id, edit));
        }
        self.edits = kept;
        let mut change = crate::assists::group_edits(self.edits);
        change.file_creates = self.creates;
        change.file_renames = self.renames;
        change
    }
}

fn fail(message: impl Into<String>) -> Vec<String> {
    vec![message.into()]
}

fn warning(
    message: impl Into<String>,
    file_id: crate::FileId,
    range: TextRange,
) -> HierarchyWarning {
    HierarchyWarning {
        message: message.into(),
        location: crate::FileRange { file_id, range },
    }
}

fn qualified(class: ClassId, db: &dyn Db) -> String {
    class_data(db, class)
        .map(|data| data.binary_name.replace(['/', '$'], "."))
        .unwrap_or_default()
}

fn is_local_or_anonymous(db: &dyn Db, class: ClassId) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.flags.contains(Modifiers::LOCAL_CLASS) || data.flags.contains(Modifiers::ANONYMOUS)
    })
}

fn is_descendant_of(db: &dyn Db, class: ClassId, ancestor: ClassId) -> bool {
    let name = class.binary_name(db);
    let prefix = format!("{}$", ancestor.binary_name(db));
    name.starts_with(&prefix)
}

fn same_nest(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    outermost_class(db, a).binary_name(db) == outermost_class(db, b).binary_name(db)
}

fn package_of(db: &dyn Db, class: ClassId) -> String {
    class_data(db, class)
        .map(|data| data.package().replace('/', "."))
        .unwrap_or_default()
}

fn accessible(db: &dyn Db, def: &Definition, from: ClassId) -> bool {
    let flags = definition_flags(db, def);
    let container = match def {
        Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    };
    let Some(container) = container else {
        return true;
    };
    if container_data_is_interface(db, def) {
        // Interface members are implicitly public, except an explicit `private` one.
        return flags.visibility() != Visibility::Private || same_nest(db, container, from);
    }
    match flags.visibility() {
        Visibility::Public => true,
        Visibility::Private => same_nest(db, container, from),
        Visibility::Package => package_of(db, container) == package_of(db, from),
        Visibility::Protected => {
            package_of(db, container) == package_of(db, from)
                || is_subclass_of(db, from, container)
                || from == container
        }
    }
}

fn container_data_is_interface(db: &dyn Db, def: &Definition) -> bool {
    def.container_class()
        .and_then(|class| class_data(db, class))
        .is_some_and(|data| data.is_interface())
        && matches!(def, Definition::Method(_) | Definition::Field(_))
}

fn decl_with_doc(text: &str, decl: &SyntaxNode) -> (String, TextRange) {
    let mut start = decl.text_range().start();
    if let Some(parent) = decl.parent() {
        let mut doc_start: Option<TextSize> = None;
        for element in parent.children_with_tokens() {
            match element {
                syntax::SyntaxElement::Token(token) => {
                    if token.text_range() == decl.text_range() {
                        break;
                    }
                    if token.kind() == SyntaxKind::DOC_COMMENT {
                        doc_start = Some(token.text_range().start());
                    } else if !token.kind().is_trivia()
                        && token.text_range().end() <= decl.text_range().start()
                    {
                        doc_start = None;
                    }
                }
                syntax::SyntaxElement::Node(_) => {}
            }
        }
        if let Some(doc) = doc_start {
            let between = &text[usize::from(doc)..usize::from(decl.text_range().start())];
            if between.trim().is_empty() {
                start = doc;
            }
        }
    }
    let range = TextRange::new(start, decl.text_range().end());
    (
        text[usize::from(range.start())..usize::from(range.end())].to_owned(),
        range,
    )
}

fn covering_member(root: &SyntaxNode, range: TextRange) -> Option<ast::Member> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    node.ancestors().find_map(ast::Member::cast)
}

fn covering_type(root: &SyntaxNode, range: TextRange) -> Option<ast::TypeDecl> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    node.ancestors().find_map(ast::TypeDecl::cast)
}

struct TypeAt {
    class: ClassId,
    file: SourceFile,
    decl: ast::TypeDecl,
    text: String,
    container: Option<ClassId>,
    top_level: bool,
}

enum Movable {
    Type(TypeAt),
    StaticMethod {
        method: hir::MethodId,
        source: ClassAt,
        decl: ast::MethodDecl,
    },
    StaticField {
        field: hir::FieldId,
        source: ClassAt,
        decl: ast::FieldDecl,
    },
    InstanceMethod {
        method: hir::MethodId,
        source: ClassAt,
        decl: ast::MethodDecl,
    },
}

impl Movable {
    fn label(&self, db: &dyn Db) -> String {
        match self {
            Movable::Type(at) => qualified(at.class, db),
            Movable::StaticMethod { method, .. } | Movable::InstanceMethod { method, .. } => {
                let data = class_data(db, method.class);
                let name = data
                    .as_ref()
                    .and_then(|data| data.methods.get(method.idx as usize))
                    .map(|method| method.name.to_string())
                    .unwrap_or_default();
                let params = method_sig(db, *method)
                    .params
                    .iter()
                    .map(|ty| ty.display(db))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}.{}({})", qualified(method.class, db), name, params)
            }
            Movable::StaticField { field, .. } => {
                let data = class_data(db, field.class);
                let name = data
                    .as_ref()
                    .and_then(|data| data.fields.get(field.idx as usize))
                    .map(|field| field.name.to_string())
                    .unwrap_or_default();
                format!("{}.{}", qualified(field.class, db), name)
            }
        }
    }

    fn kind(&self) -> MoveKind {
        match self {
            Movable::Type(_) => MoveKind::Type,
            Movable::StaticMethod { .. } | Movable::StaticField { .. } => MoveKind::StaticMember,
            Movable::InstanceMethod { .. } => MoveKind::InstanceMethod,
        }
    }
}

fn type_at(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: ast::TypeDecl,
) -> Option<TypeAt> {
    let class = sema
        .class_of_decl(file, &decl)
        .or_else(|| sema.local_class_of_decl(file, &decl))?;
    if is_local_or_anonymous(db, class) {
        return None;
    }
    let parent = decl.syntax().parent();
    let (container, top_level) = match parent.as_ref().map(|parent| parent.kind()) {
        Some(SyntaxKind::CLASS_BODY) => {
            let container = decl
                .syntax()
                .ancestors()
                .skip(1)
                .find_map(ast::TypeDecl::cast)
                .and_then(|outer| {
                    sema.class_of_decl(file, &outer)
                        .or_else(|| sema.local_class_of_decl(file, &outer))
                });
            (container, false)
        }
        _ => (None, true),
    };
    Some(TypeAt {
        class,
        file,
        decl,
        text: file.text(db).to_string(),
        container,
        top_level,
    })
}

fn movable_from_definition(db: &dyn Db, sema: &Semantics<'_>, def: &Definition) -> Option<Movable> {
    let source = def.source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    match def {
        Definition::Method(method) => {
            let data = class_data(db, method.class)?;
            if data.is_interface() {
                // An interface's own methods are not moved by this refactoring.
            }
            let method_data = data.methods.get(method.idx as usize)?;
            if method_data.is_constructor || method_data.flags.contains(Modifiers::SYNTHETIC) {
                return None;
            }
            let decl = covering_member(&root, source.full_range)?;
            let ast::Member::MethodDecl(decl) = decl else {
                return None;
            };
            let class = class_source(db, method.class)?;
            if sema.method_of_decl(source.file, decl.syntax()) != Some(*method) {
                return None;
            }
            if method_data.flags.is_static() {
                Some(Movable::StaticMethod {
                    method: *method,
                    source: class,
                    decl,
                })
            } else {
                Some(Movable::InstanceMethod {
                    method: *method,
                    source: class,
                    decl,
                })
            }
        }
        Definition::Field(field) => {
            let data = class_data(db, field.class)?;
            let field_data = data.fields.get(field.idx as usize)?;
            if !field_data.flags.is_static() || field_data.is_enum_constant() {
                return None;
            }
            let decl = covering_member(&root, source.full_range)?;
            let ast::Member::FieldDecl(decl) = decl else {
                return None;
            };
            if decl.declarators().count() != 1 {
                return None;
            }
            let class = class_source(db, field.class)?;
            Some(Movable::StaticField {
                field: *field,
                source: class,
                decl,
            })
        }
        Definition::Class(_) => {
            let decl = covering_type(&root, source.full_range)?;
            type_at(db, sema, source.file, decl).map(Movable::Type)
        }
        _ => None,
    }
}

fn movable_at(db: &dyn Db, position: FilePosition) -> Option<Movable> {
    let file = base_db::source_file(db, position.file_id)?;
    let sema = Semantics::new(db);
    if let Some((_, def)) = definition_at(db, file, position.offset) {
        if let Some(movable) = movable_from_definition(db, &sema, &def) {
            return Some(movable);
        }
    }
    let class = class_at(db, position)?;
    let body = class.decl.body()?;
    for member in body.members() {
        if !member
            .syntax()
            .text_range()
            .contains_inclusive(position.offset)
        {
            continue;
        }
        return match member {
            ast::Member::MethodDecl(decl) => {
                let method = sema.method_of_decl(class.file, decl.syntax())?;
                let data = class_data(db, method.class)?;
                let method_data = data.methods.get(method.idx as usize)?;
                if method_data.is_constructor || method_data.flags.contains(Modifiers::SYNTHETIC) {
                    return None;
                }
                if method_data.flags.is_static() {
                    Some(Movable::StaticMethod {
                        method,
                        source: class,
                        decl,
                    })
                } else {
                    Some(Movable::InstanceMethod {
                        method,
                        source: class,
                        decl,
                    })
                }
            }
            ast::Member::FieldDecl(decl) => {
                if decl.declarators().count() != 1 {
                    return None;
                }
                let declarator = decl.declarators().next()?;
                let field = sema.field_of_decl(class.file, declarator.syntax())?;
                let data = class_data(db, field.class)?;
                let field_data = data.fields.get(field.idx as usize)?;
                if !field_data.flags.is_static() || field_data.is_enum_constant() {
                    return None;
                }
                Some(Movable::StaticField {
                    field,
                    source: class,
                    decl,
                })
            }
            _ => None,
        };
    }
    // The caret is in the class but not in a member: offer the type itself when it is not
    // inside a member (class_at already found the innermost class).
    type_at(db, &sema, class.file, class.decl.clone()).map(Movable::Type)
}

fn class_destination(db: &dyn Db, class: ClassId) -> Option<MoveDestination> {
    let data = class_data(db, class)?;
    if !data.is_source || !data.type_params.is_empty() || is_local_or_anonymous(db, class) {
        return None;
    }
    Some(MoveDestination {
        kind: "class".to_owned(),
        id: qualified(class, db),
        name: data.name.to_string(),
        qualified_name: qualified(class, db),
        detail: package_of(db, class),
        current: false,
        target_type: String::new(),
        is_field: false,
    })
}

fn all_source_classes(db: &dyn Db) -> Vec<ClassId> {
    let index = hir::source_class_index(db);
    let mut classes = Vec::new();
    let mut seen = FxHashSet::default();
    for (binary_name, file, _) in index.iter_all() {
        let class = hir::class_in_file(db, file, binary_name);
        if seen.insert(class) {
            classes.push(class);
        }
    }
    classes
}

fn package_destinations(db: &dyn Db, file: SourceFile) -> Vec<MoveDestination> {
    let cu = Semantics::new(db).parse(file);
    let current = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| name.text().to_string())
        .unwrap_or_default();
    let mut packages: FxHashSet<String> = FxHashSet::default();
    packages.insert(String::new());
    for package in hir::source_class_index(db).packages() {
        packages.insert(package.replace('/', "."));
    }
    packages.insert(current.clone());
    let mut names: Vec<String> = packages.into_iter().collect();
    names.sort();
    names
        .into_iter()
        .map(|name| MoveDestination {
            kind: "package".to_owned(),
            id: name.clone(),
            name: if name.is_empty() {
                "(default package)".to_owned()
            } else {
                name.clone()
            },
            qualified_name: name.clone(),
            detail: String::new(),
            current: name == current,
            target_type: String::new(),
            is_field: false,
        })
        .collect()
}

fn instance_destinations(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source: &ClassAt,
    decl: &ast::MethodDecl,
) -> Vec<MoveDestination> {
    let mut result = Vec::new();
    let source_data = class_data(db, source.class);
    let Ok(source_data) = source_data.ok_or(()) else {
        return result;
    };
    if !source_data.type_params.is_empty() {
        return result;
    }
    let Some(body) = source.decl.body() else {
        return result;
    };
    for member in body.members() {
        let ast::Member::FieldDecl(field_decl) = member else {
            continue;
        };
        if field_decl.declarators().count() != 1 {
            continue;
        }
        let Some(declarator) = field_decl.declarators().next() else {
            continue;
        };
        let Some(field) = sema.field_of_decl(source.file, declarator.syntax()) else {
            continue;
        };
        let Some(field_data) = source_data.fields.get(field.idx as usize) else {
            continue;
        };
        if field_data.flags.is_static() || field_data.flags.contains(Modifiers::SYNTHETIC) {
            continue;
        }
        let ty = field_ty(db, field);
        let Ty::Class(dest, args) = ty else {
            continue;
        };
        if !args.is_empty() || dest == source.class {
            continue;
        }
        let Some(dest_data) = class_data(db, dest) else {
            continue;
        };
        if !dest_data.is_source || !dest_data.type_params.is_empty() {
            continue;
        }
        let Some(name) = declarator.name() else {
            continue;
        };
        result.push(MoveDestination {
            kind: "field".to_owned(),
            id: format!("field:{}", name.text()),
            name: name.text().to_string(),
            qualified_name: qualified(dest, db),
            detail: qualified(dest, db),
            current: false,
            target_type: qualified(dest, db),
            is_field: true,
        });
    }
    if let Some(list) = decl.param_list() {
        let scope = sema.type_scope(source.file, list.syntax());
        for param in list.params() {
            let Some(name) = param.name() else {
                continue;
            };
            let type_ref = hir::lower_param_type(&param);
            let ty = hir::lower_type_ref(db, &scope, &type_ref);
            let Ty::Class(dest, args) = ty else {
                continue;
            };
            if !args.is_empty() || dest == source.class {
                continue;
            }
            let Some(dest_data) = class_data(db, dest) else {
                continue;
            };
            if !dest_data.is_source || !dest_data.type_params.is_empty() {
                continue;
            }
            result.push(MoveDestination {
                kind: "parameter".to_owned(),
                id: format!("parameter:{}", name.text()),
                name: name.text().to_string(),
                qualified_name: qualified(dest, db),
                detail: qualified(dest, db),
                current: false,
                target_type: qualified(dest, db),
                is_field: false,
            });
        }
    }
    result
}

pub(crate) fn move_info(db: &dyn Db, position: FilePosition) -> Option<MoveInfo> {
    let movable = movable_at(db, position)?;
    let sema = Semantics::new(db);
    let label = movable.label(db);
    let destinations = match &movable {
        Movable::Type(at) => {
            let mut result = Vec::new();
            let mut classes: Vec<ClassId> = all_source_classes(db)
                .into_iter()
                .filter(|class| {
                    *class != at.class
                        && !is_descendant_of(db, *class, at.class)
                        && at.container != Some(*class)
                        && !is_local_or_anonymous(db, *class)
                })
                .collect();
            classes.sort_by_key(|class| qualified(*class, db));
            classes.dedup();
            for class in classes {
                let Some(data) = class_data(db, class) else {
                    continue;
                };
                if matches!(data.kind, ClassKind::Enum | ClassKind::Annotation) {
                    continue;
                }
                if let Some(destination) = class_destination(db, class) {
                    result.push(destination);
                }
            }
            let sole_top_level = at.top_level && {
                let cu = sema.parse(at.file);
                let names: Vec<String> = cu
                    .type_decls()
                    .filter_map(|decl| decl.name().map(|name| name.text().to_string()))
                    .collect();
                names.len() == 1
                    && names
                        .first()
                        .is_some_and(|name| name == &file_stem(&at.file, db).to_string())
            };
            if !sole_top_level {
                result.push(MoveDestination {
                    kind: "newFile".to_owned(),
                    id: "newFile".to_owned(),
                    name: class_data(db, at.class)
                        .map(|data| data.name.to_string())
                        .unwrap_or_default(),
                    qualified_name: qualified(at.class, db),
                    detail: String::new(),
                    current: false,
                    target_type: String::new(),
                    is_field: false,
                });
            }
            if at.top_level {
                result.extend(package_destinations(db, at.file));
            }
            result
        }
        Movable::StaticMethod { source, .. } | Movable::StaticField { source, .. } => {
            let mut result = Vec::new();
            let mut classes: Vec<ClassId> = all_source_classes(db)
                .into_iter()
                .filter(|class| *class != source.class)
                .collect();
            classes.sort_by_key(|class| qualified(*class, db));
            classes.dedup();
            for class in classes {
                if let Some(destination) = class_destination(db, class) {
                    result.push(destination);
                }
            }
            result
        }
        Movable::InstanceMethod { source, decl, .. } => {
            instance_destinations(db, &sema, source, decl)
        }
    };
    if destinations.is_empty() {
        return None;
    }
    Some(MoveInfo {
        kind: movable.kind(),
        label,
        destinations,
    })
}

fn file_stem(file: &SourceFile, db: &dyn Db) -> smol_str::SmolStr {
    file.name(db).clone()
}

// ---------------------------------------------------------------------------
// Shared text helpers
// ---------------------------------------------------------------------------

fn expr_for_class(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    class: ClassId,
    builder: &mut Builder,
) -> String {
    let scope = sema.type_scope(file, node);
    expr_for_class_in_scope(db, file, &scope, class, builder)
}

fn expr_for_class_in_scope(
    db: &dyn Db,
    file: SourceFile,
    scope: &hir::TypeScope,
    class: ClassId,
    builder: &mut Builder,
) -> String {
    let Some(data) = class_data(db, class) else {
        return qualified(class, db);
    };
    let simple = data.name.to_string();
    match resolve_simple_type(db, scope, &simple) {
        Some(TypeNs::Class(found)) if found == class => simple,
        Some(_) => qualified(class, db),
        None => match ide_db::imports::import_action(db, file, scope, class) {
            ide_db::imports::ImportAction::Add(edit) => {
                builder.add(db, file, edit);
                simple
            }
            ide_db::imports::ImportAction::Qualify => qualified(class, db),
            ide_db::imports::ImportAction::None => simple,
        },
    }
}

fn add_imports_for_nodes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source_file: SourceFile,
    target_file: SourceFile,
    target_class: ClassId,
    nodes: &[&SyntaxNode],
    builder: &mut Builder,
) {
    if source_file == target_file {
        return;
    }
    let scope = hir::TypeScope::class(db, target_class);
    let mut imports: Vec<String> = Vec::new();
    for node in nodes {
        for name_ref in node.descendants().filter_map(ast::NameRef::cast) {
            let used = match sema.classify_name_ref(source_file, &name_ref) {
                Some(Definition::Class(used)) => used,
                Some(Definition::Method(ctor))
                    if class_data(db, ctor.class).is_some_and(|data| {
                        data.methods
                            .get(ctor.idx as usize)
                            .is_some_and(|method| method.is_constructor)
                    }) =>
                {
                    ctor.class
                }
                _ => continue,
            };
            let simple = name_ref
                .syntax()
                .parent()
                .is_some_and(|parent| match parent.kind() {
                    SyntaxKind::CLASS_TYPE => {
                        ast::ClassType::cast(parent).is_some_and(|ty| ty.qualifier().is_none())
                    }
                    SyntaxKind::NAME_EXPR => true,
                    SyntaxKind::QUALIFIED_NAME => {
                        // An annotation's simple name (`@Anno`): the qualifier is the
                        // annotation node itself, not an outer type.
                        ast::QualifiedName::cast(parent.clone())
                            .is_some_and(|q| q.qualifier().is_none())
                            && parent
                                .parent()
                                .is_some_and(|p| p.kind() == SyntaxKind::ANNOTATION)
                    }
                    _ => false,
                });
            if !simple {
                continue;
            }
            let visible = matches!(
                resolve_simple_type(db, &scope, &name_ref.text()),
                Some(TypeNs::Class(found)) if found == used
            );
            if visible {
                continue;
            }
            if let Some(name) = ide_db::imports::importable_name(db, used) {
                if !imports.contains(&name) {
                    imports.push(name);
                }
            }
        }
    }
    imports.sort();
    if let Some(first) = imports.first() {
        let mut edit = ide_db::imports::insert_import(db, target_file, first);
        let all: Vec<String> = imports
            .iter()
            .map(|name| format!("import {name};"))
            .collect();
        edit.new_text = edit
            .new_text
            .replace(&format!("import {first};"), &all.join("\n"));
        builder.add(db, target_file, edit);
    }
}

/// Qualifies unqualified static references in a moved declaration that relied on the
/// source file's scope (its declaring class, a static import, inheritance): after the
/// move they would not resolve in the target. References to the new home class itself,
/// to members it inherits, and to the moved member (a recursive call) stay bare.
#[allow(clippy::too_many_arguments)]
fn qualify_static_refs_in_slice(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source_file: SourceFile,
    target_file: SourceFile,
    target_class: ClassId,
    decl: &SyntaxNode,
    skip_owner: ClassId,
    skip_def: Option<&Definition>,
    text: &mut String,
    slice_start: TextSize,
    builder: &mut Builder,
) {
    let skip_supers: FxHashSet<ClassId> = hir::all_supers(db, skip_owner).iter().copied().collect();
    let mut replacements: Vec<(TextRange, String)> = Vec::new();
    for name_ref in decl.descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source_file, &name_ref) else {
            continue;
        };
        if Some(&found) == skip_def {
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        if !definition_flags(db, &found).is_static() {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        if container == skip_owner || skip_supers.contains(&container) {
            continue;
        }
        // Only a bare name: `x.member`, `Type.member` and `Type::member` already name
        // their owner.
        let parent = name_ref.syntax().parent();
        let has_owner = parent.as_ref().is_some_and(|parent| {
            if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                call.receiver().is_some()
                    && call
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                access.receiver().is_some()
                    && access
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else {
                false
            }
        });
        if has_owner {
            continue;
        }
        if name_ref
            .syntax()
            .ancestors()
            .any(|node| node.kind() == SyntaxKind::METHOD_REF)
        {
            continue;
        }
        if parent
            .as_ref()
            .is_some_and(|parent| parent.kind() == SyntaxKind::ANNOTATION_ARG)
        {
            continue;
        }
        let owner = expr_for_class_in_scope(
            db,
            target_file,
            &hir::TypeScope::class(db, target_class),
            container,
            builder,
        );
        replacements.push((
            name_ref.syntax().text_range(),
            format!("{owner}.{}", name_ref.text()),
        ));
    }
    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start()));
    for (range, replacement) in replacements {
        let start = rel_offset(slice_start, range.start());
        let end = rel_offset(slice_start, range.end());
        if start <= end && end <= text.len() {
            text.replace_range(start..end, &replacement);
        }
    }
}

fn dedent(text: &str, own_indent: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = if i == 0 {
            line
        } else {
            // Never trim: a line inside a text block may carry less indentation than the
            // declaration, and that indentation is string content.
            line.strip_prefix(own_indent).unwrap_or(line)
        };
        out.push_str(line);
    }
    out.push('\n');
    out
}

fn rel_offset(slice_start: TextSize, offset: TextSize) -> usize {
    usize::from(offset - slice_start)
}

fn decl_modifiers(decl: &SyntaxNode) -> Option<ast::ModifierList> {
    match decl.kind() {
        SyntaxKind::METHOD_DECL => ast::MethodDecl::cast(decl.clone())?.modifier_list(),
        SyntaxKind::FIELD_DECL => ast::FieldDecl::cast(decl.clone())?.modifier_list(),
        _ => ast::TypeDecl::cast(decl.clone())?.modifier_list(),
    }
}

fn find_keyword(
    decl: &SyntaxNode,
    slice_start: TextSize,
    kinds: &[SyntaxKind],
) -> Option<(usize, usize, SyntaxKind)> {
    // Only the declaration's own modifier list: a keyword in a nested member or an
    // initializer must not count as this declaration's modifier.
    for token in decl_modifiers(decl)?.keywords() {
        if kinds.contains(&token.kind()) {
            return Some((
                rel_offset(slice_start, token.text_range().start()),
                rel_offset(slice_start, token.text_range().end()),
                token.kind(),
            ));
        }
    }
    None
}

fn decl_insert_at(decl: &SyntaxNode, slice_start: TextSize) -> usize {
    if let Some(modifiers) = decl_modifiers(decl) {
        if let Some(first) = modifiers.keywords().next() {
            return rel_offset(slice_start, first.text_range().start());
        }
        if let Some(annotation) = modifiers.annotations().last() {
            return rel_offset(slice_start, annotation.syntax().text_range().end());
        }
        return rel_offset(slice_start, modifiers.syntax().text_range().start());
    }
    rel_offset(slice_start, decl.text_range().start())
}

fn ensure_public_in_slice(mut text: String, decl: &SyntaxNode, slice_start: TextSize) -> String {
    if let Some((start, end, _)) = find_keyword(
        decl,
        slice_start,
        &[
            SyntaxKind::PUBLIC_KW,
            SyntaxKind::PROTECTED_KW,
            SyntaxKind::PRIVATE_KW,
        ],
    ) {
        text.replace_range(start..end, "public");
    } else {
        let at = decl_insert_at(decl, slice_start);
        let needs_space = text[..at]
            .chars()
            .last()
            .is_some_and(|c| !c.is_whitespace());
        text.insert_str(at, if needs_space { " public" } else { "public " });
    }
    text
}

fn remove_modifier_in_slice(
    mut text: String,
    decl: &SyntaxNode,
    slice_start: TextSize,
    kind: SyntaxKind,
) -> String {
    if let Some((start, mut end, _)) = find_keyword(decl, slice_start, &[kind]) {
        if text.as_bytes().get(end).is_some_and(|b| *b == b' ') {
            end += 1;
        }
        text.replace_range(start..end, "");
    }
    text
}

fn insert_modifier_in_slice(
    mut text: String,
    decl: &SyntaxNode,
    slice_start: TextSize,
    modifier: &str,
) -> String {
    if find_keyword(decl, slice_start, &[SyntaxKind::STATIC_KW]).is_none() {
        let at = decl_insert_at(decl, slice_start);
        let needs_space = text[..at]
            .chars()
            .last()
            .is_some_and(|c| !c.is_whitespace());
        let inserted = if needs_space {
            format!(" {modifier}")
        } else {
            format!("{modifier} ")
        };
        text.insert_str(at, &inserted);
    }
    text
}

fn remove_decl(
    builder: &mut Builder,
    db: &dyn Db,
    file: SourceFile,
    text: &str,
    decl: &SyntaxNode,
) {
    let (_, range) = decl_with_doc(text, decl);
    builder.add(db, file, TextEdit::replace(member_removal(text, range), ""));
}

fn render_decl_at(text: &str, own_indent: &str, target_indent: &str) -> String {
    let inner = format!("{target_indent}    ");
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            out.push('\n');
            continue;
        }
        out.push_str(&inner);
        // Keep any indentation the line has beyond (or instead of) the declaration's:
        // inside a text block it is content, not formatting.
        out.push_str(if i == 0 {
            line
        } else {
            line.strip_prefix(own_indent).unwrap_or(line)
        });
        out.push('\n');
    }
    out
}

fn insert_decl_text(
    builder: &mut Builder,
    db: &dyn Db,
    target: &ClassAt,
    text: &str,
    own_indent: &str,
) -> Result<(), Vec<String>> {
    let target_indent = line_indent(&target.text, target.decl.syntax().text_range().start());
    let rendered = render_decl_at(text, own_indent, &target_indent);
    let (range, replacement) = insertion(target, &rendered).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有类体",
            "The destination class has no body"
        ))
    })?;
    builder.add(db, target.file, TextEdit::replace(range, replacement));
    Ok(())
}

fn has_side_effects(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_REF => return false,
        SyntaxKind::METHOD_CALL
        | SyntaxKind::NEW_EXPR
        | SyntaxKind::ASSIGN_EXPR
        | SyntaxKind::POSTFIX_EXPR => return true,
        SyntaxKind::UNARY_EXPR
            if node
                .children_with_tokens()
                .filter_map(|element| element.into_token())
                .any(|token| {
                    matches!(
                        token.kind(),
                        SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                    )
                }) =>
        {
            return true;
        }
        _ => {}
    }
    node.children().any(|child| has_side_effects(&child))
}

fn check_decl_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: &SyntaxNode,
    skip: &Definition,
    target: ClassId,
) -> Result<(), String> {
    for name_ref in decl.descendants().filter_map(ast::NameRef::cast) {
        let Some(def) = sema.classify_name_ref(file, &name_ref) else {
            continue;
        };
        if &def == skip {
            continue;
        }
        if !matches!(
            def,
            Definition::Class(_) | Definition::Field(_) | Definition::Method(_)
        ) {
            continue;
        }
        let container = match &def {
            Definition::Class(class) => Some(*class),
            _ => def.container_class(),
        };
        let Some(container) = container else {
            continue;
        };
        if def.container_class().is_some() && !accessible(db, &def, target) {
            // Private/protected members of the class being left stay behind.
            let flags = definition_flags(db, &def);
            if flags.visibility() == Visibility::Private
                || flags.visibility() == Visibility::Protected
                || (flags.visibility() == Visibility::Package
                    && package_of(db, container) != package_of(db, target))
            {
                return Err(base_db::tr!(
                    "移动后无法访问 `{}`",
                    "`{}` will not be accessible after the move",
                    name_ref.text()
                ));
            }
        }
        let _ = container;
    }
    Ok(())
}

/// Every rewritten reference will name the target class (`Target.member`), so each
/// referencing class must be able to access the target and its outer chain.
fn check_refs_can_access_target(
    db: &dyn Db,
    def: &Definition,
    target: ClassId,
    skip_decl: Option<(crate::FileId, TextRange)>,
) -> Result<(), Vec<String>> {
    let sema = Semantics::new(db);
    let refs = ide_db::search::find_references(db, def);
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let binary = target.binary_name(db).to_string();
    let mut chain = vec![target];
    let mut parts: Vec<&str> = binary.split('$').collect();
    while parts.len() > 1 {
        parts.pop();
        if let Some(class) = sema.class_by_binary_name(&parts.join("$")) {
            chain.push(class);
        }
    }
    for reference in &refs {
        if let Some((file_id, range)) = skip_decl {
            if reference.file_id == file_id && range.contains_range(reference.range) {
                continue;
            }
        }
        // The search can return stray hits (library stubs); trust only a name that
        // classifies back to this definition.
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let root = roots
            .entry(reference.file_id)
            .or_insert_with(|| base_db::parse(db, file).syntax_node())
            .clone();
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range
            || sema.classify_name_ref(file, &name_ref).as_ref() != Some(def)
        {
            continue;
        }
        let Some(enclosing) =
            enclosing_class_at(db, &sema, reference.file_id, reference.range, &mut roots)
        else {
            continue;
        };
        if chain
            .iter()
            .any(|link| !accessible(db, &Definition::Class(*link), enclosing))
        {
            return Err(fail(base_db::tr!(
                "移动后的目标 `{}` 无法从引用处访问",
                "The destination `{}` will not be accessible from a reference",
                qualified(target, db)
            )));
        }
    }
    Ok(())
}

fn is_class_receiver(
    sema: &Semantics<'_>,
    file: SourceFile,
    expr: &ast::Expr,
    class: ClassId,
) -> bool {
    match expr {
        ast::Expr::NameExpr(name) => name.name_ref().is_some_and(|name_ref| {
            matches!(sema.classify_name_ref(file, &name_ref), Some(Definition::Class(found)) if found == class)
        }),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Static member -> class
// ---------------------------------------------------------------------------

fn erased_params(db: &dyn Db, params: &[Ty]) -> Vec<String> {
    params.iter().map(|ty| ty.erasure(db).display(db)).collect()
}

fn declares_erased(db: &dyn Db, class: ClassId, name: &str, erased: &[String]) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.methods.iter().enumerate().any(|(idx, candidate)| {
            !candidate.is_constructor
                && candidate.name.as_str() == name
                && erased_params(
                    db,
                    &method_sig(
                        db,
                        hir::MethodId {
                            class,
                            idx: idx as u32,
                        },
                    )
                    .params,
                ) == erased
        })
    })
}

fn target_has_static_method(db: &dyn Db, target: ClassId, method: hir::MethodId) -> bool {
    let source_params = erased_params(db, &method_sig(db, method).params);
    let Some(data) = class_data(db, method.class) else {
        return false;
    };
    let Some(source_method) = data.methods.get(method.idx as usize) else {
        return false;
    };
    // Same erasure in the target (or an instance method it inherits, which a static
    // method may not hide) is a clash.
    declares_erased(db, target, &source_method.name, &source_params)
        || hir::all_supers(db, target).iter().any(|sup| {
            class_data(db, *sup).is_some_and(|data| {
                data.methods.iter().enumerate().any(|(idx, candidate)| {
                    !candidate.is_constructor
                        && !candidate.flags.is_static()
                        && candidate.name == source_method.name
                        && erased_params(
                            db,
                            &method_sig(
                                db,
                                hir::MethodId {
                                    class: *sup,
                                    idx: idx as u32,
                                },
                            )
                            .params,
                        ) == source_params
                })
            })
        })
}

#[allow(clippy::too_many_arguments)]
fn rewrite_static_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    def: &Definition,
    source: &ClassAt,
    target: ClassId,
    moved_decl: &SyntaxNode,
    member_name: &str,
    builder: &mut Builder,
    warnings: &mut Vec<HierarchyWarning>,
) {
    let refs = ide_db::search::find_references(db, def);
    // Files whose explicit static import of this member we will rewrite.
    let sibling_overload = matches!(def, Definition::Method(method)
    if class_data(db, method.class).is_some_and(|data| {
        data.methods.iter().filter(|m| !m.is_constructor && m.name == member_name).count() > 1
    }));
    let mut updated_import_files: FxHashSet<crate::FileId> = FxHashSet::default();
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let mut root_for = |db: &dyn Db, file_id: crate::FileId| -> Option<SyntaxNode> {
        if let Some(root) = roots.get(&file_id) {
            return Some(root.clone());
        }
        let file = base_db::source_file(db, file_id)?;
        let root = base_db::parse(db, file).syntax_node();
        roots.insert(file_id, root.clone());
        Some(root)
    };

    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let Some(root) = root_for(db, reference.file_id) else {
            continue;
        };
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node.clone()) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range {
            continue;
        }
        let inside_moved = reference.file_id == source.file.file_id(db)
            && moved_decl.text_range().contains_range(reference.range);
        // Static imports first.
        if let Some(import) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::ImportDecl::cast)
        {
            if import.is_on_demand() || sibling_overload {
                continue;
            }
            if let Some(name) = import.name() {
                builder.add(
                    db,
                    file,
                    TextEdit::replace(
                        name.syntax().text_range(),
                        format!("{}.{member_name}", qualified(target, db)),
                    ),
                );
                updated_import_files.insert(reference.file_id);
            }
            continue;
        }
        let target_expr = expr_for_class(db, sema, file, &root, target, builder);
        let rewrite_receiver = |builder: &mut Builder,
                                warnings: &mut Vec<HierarchyWarning>,
                                receiver: Option<&ast::Expr>,
                                name_range: TextRange| {
            match receiver {
                None => {
                    if !updated_import_files.contains(&reference.file_id) && !inside_moved {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(name_range, format!("{target_expr}.{member_name}")),
                        );
                    }
                }
                Some(expr) => {
                    if inside_moved
                        && !is_class_receiver(sema, file, expr, source.class)
                        && !matches!(expr, ast::Expr::ThisExpr(_))
                    {
                        return;
                    }
                    if is_class_receiver(sema, file, expr, source.class)
                        || matches!(expr, ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_))
                    {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(expr.syntax().text_range(), target_expr.clone()),
                        );
                    } else if has_side_effects(expr.syntax()) {
                        warnings.push(warning(
                            base_db::tr!(
                                "这里对 `{}` 的引用有副作用，移动后需要手动更新",
                                "The reference to `{}` here has side effects and needs a manual update after the move",
                                member_name
                            ),
                            reference.file_id,
                            reference.range,
                        ));
                    } else {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(expr.syntax().text_range(), target_expr.clone()),
                        );
                    }
                }
            }
        };

        if let Some(call) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
        {
            if call
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                rewrite_receiver(builder, warnings, call.receiver().as_ref(), reference.range);
                continue;
            }
        }
        if let Some(method_ref) = name_ref.syntax().ancestors().find_map(ast::MethodRef::cast) {
            if method_ref
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                if let Some(ty) = method_ref.receiver_type() {
                    builder.add(
                        db,
                        file,
                        TextEdit::replace(ty.syntax().text_range(), target_expr),
                    );
                } else if let Some(expr) = method_ref.receiver_expr() {
                    rewrite_receiver(builder, warnings, Some(&expr), reference.range);
                } else if !updated_import_files.contains(&reference.file_id) && !inside_moved {
                    // `::member` from a static import that stays behind (an overload sibling).
                    let start = method_ref
                        .syntax()
                        .children_with_tokens()
                        .filter_map(|element| element.into_token())
                        .find(|token| {
                            token.kind() == SyntaxKind::COLON_COLON || token.text() == "::"
                        })
                        .map(|token| token.text_range().start())
                        .unwrap_or(reference.range.start());
                    builder.add(
                        db,
                        file,
                        TextEdit::replace(
                            TextRange::new(start, reference.range.end()),
                            format!("{target_expr}::{member_name}"),
                        ),
                    );
                }
                continue;
            }
        }
        if let Some(access) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::FieldAccess::cast)
        {
            if access
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                rewrite_receiver(
                    builder,
                    warnings,
                    access.receiver().as_ref(),
                    reference.range,
                );
                continue;
            }
        }
        // An unqualified field (or an unqualified call that is not a MethodCall child's name).
        if !updated_import_files.contains(&reference.file_id) && !inside_moved {
            builder.add(
                db,
                file,
                TextEdit::replace(reference.range, format!("{target_expr}.{member_name}")),
            );
        }
    }
}

fn static_member_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let (def, source, decl_syntax, member_name, is_method) = match movable {
        Movable::StaticMethod {
            method,
            source,
            decl,
        } => (
            Definition::Method(*method),
            source,
            decl.syntax().clone(),
            decl.name()
                .map(|name| name.text().to_string())
                .unwrap_or_default(),
            true,
        ),
        Movable::StaticField {
            field,
            source,
            decl,
        } => (
            Definition::Field(*field),
            source,
            decl.syntax().clone(),
            decl.declarators()
                .next()
                .and_then(|d| d.name())
                .map(|name| name.text().to_string())
                .unwrap_or_default(),
            false,
        ),
        _ => return Err(fail("Not a static member")),
    };
    let target_class = all_source_classes(db)
        .into_iter()
        .find(|class| qualified(*class, db) == destination)
        .ok_or_else(|| {
            fail(base_db::trs!(
                "目标类没有源文件",
                "The destination class has no source file"
            ))
        })?;
    if target_class == source.class {
        return Err(fail(base_db::trs!(
            "目标类就是成员所在的类",
            "The destination is the member's own class"
        )));
    }
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型目标类暂不支持",
            "Generic destination classes are not supported yet"
        )));
    }
    if matches!(target_data.kind, ClassKind::Annotation) {
        return Err(fail(base_db::trs!(
            "成员不能移到注解类型里",
            "A member cannot move into an annotation type"
        )));
    }
    if class_destination(db, target_class).is_none() {
        return Err(fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        )));
    }
    // References rewritten to `Target.member` must be able to name the target.
    check_refs_can_access_target(
        db,
        &def,
        target_class,
        Some((source.file.file_id(db), decl_syntax.text_range())),
    )?;
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    if is_method {
        if target_has_static_method(
            db,
            target_class,
            match def {
                Definition::Method(method) => method,
                _ => unreachable!(),
            },
        ) {
            return Err(fail(base_db::tr!(
                "目标类已经声明了 `{}`",
                "The destination already declares `{}`",
                member_name
            )));
        }
        if has_modifier(
            &match movable {
                Movable::StaticMethod { decl, .. } => ast::Member::MethodDecl(decl.clone()),
                _ => unreachable!(),
            },
            SyntaxKind::SYNCHRONIZED_KW,
        ) {
            return Err(fail(base_db::trs!(
                "synchronized 方法不能移动（锁对象会改变）",
                "A synchronized method cannot be moved (the lock object would change)"
            )));
        }
    } else if target_has_field_named(db, target_class, &member_name) {
        return Err(fail(base_db::tr!(
            "目标类已经声明了字段 `{}`",
            "The destination already declares the field `{}`",
            member_name
        )));
    }
    let sema = Semantics::new(db);
    check_decl_access(db, &sema, source.file, &decl_syntax, &def, target_class).map_err(fail)?;

    let (mut text, range) = decl_with_doc(&source.text, &decl_syntax);
    let slice_start = range.start();
    let own_indent = line_indent(&source.text, decl_syntax.text_range().start());
    let mut builder = Builder::default();
    qualify_static_refs_in_slice(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &decl_syntax,
        target_class,
        Some(&def),
        &mut text,
        slice_start,
        &mut builder,
    );
    // Widen when the member would lose access at existing references, and whenever the
    // destination is an interface (its members are implicitly public) or the source is
    // one (in a class the modifier must be written out).
    let flags = definition_flags(db, &def);
    let widen = target_data.is_interface()
        || (source.class_data_is_interface(db) && !target_data.is_interface())
        || (flags.visibility() == Visibility::Private
            && !same_nest(db, source.class, target_class))
        || (flags.visibility() == Visibility::Package
            && package_of(db, source.class) != package_of(db, target_class))
        || (flags.visibility() == Visibility::Protected
            && package_of(db, source.class) != package_of(db, target_class)
            && !same_nest(db, source.class, target_class));
    if widen {
        text = ensure_public_in_slice(text, &decl_syntax, slice_start);
    }
    if target_data.is_interface() && !is_method {
        let initializer = match movable {
            Movable::StaticField { decl, .. } => {
                decl.declarators().next().and_then(|d| d.initializer())
            }
            _ => None,
        };
        match initializer {
            None => {
                return Err(fail(base_db::trs!(
                    "接口字段必须有常量初始化式",
                    "An interface field must have a constant initializer"
                )));
            }
            Some(init) => {
                let bad = init.syntax().descendants().any(|node| {
                    matches!(
                        node.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::LAMBDA_EXPR
                            | SyntaxKind::METHOD_REF
                    )
                });
                if bad {
                    return Err(fail(base_db::trs!(
                        "接口字段必须有常量初始化式",
                        "An interface field must have a constant initializer"
                    )));
                }
            }
        }
    }
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, source.file, &source.text, &decl_syntax);
    add_imports_for_nodes(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &[&decl_syntax],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;
    rewrite_static_refs(
        db,
        &sema,
        &def,
        source,
        target_class,
        &decl_syntax,
        &member_name,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

trait SourceInterface {
    fn class_data_is_interface(&self, db: &dyn Db) -> bool;
}

impl SourceInterface for ClassAt {
    fn class_data_is_interface(&self, db: &dyn Db) -> bool {
        class_data(db, self.class).is_some_and(|data| data.is_interface())
    }
}

// ---------------------------------------------------------------------------
// Package move
// ---------------------------------------------------------------------------

fn package_rename(
    db: &dyn Db,
    file: SourceFile,
    old_package: &str,
    new_package: &str,
) -> Result<String, String> {
    let filename = format!("{}.java", file.name(db));
    let old_dir = file.dir(db).to_string();
    let path_string = if old_dir.is_empty() {
        format!("/{filename}")
    } else {
        format!("{old_dir}/{filename}")
    };
    let new_dir = {
        let root = workspace(db)
            .project(db)
            .source_root_of(std::path::Path::new(&path_string))
            .map(|(_, root)| root.path.clone());
        match root {
            Some(root) => {
                let mut dir = root;
                if !new_package.is_empty() {
                    for segment in new_package.split('.') {
                        dir.push(segment);
                    }
                }
                dir
            }
            None => {
                let old_segments: Vec<&str> =
                    old_package.split('.').filter(|s| !s.is_empty()).collect();
                let dir_segments: Vec<&str> = old_dir.split('/').collect();
                if old_segments.len() > dir_segments.len()
                    || dir_segments[dir_segments.len() - old_segments.len()..] != old_segments[..]
                {
                    return Err(base_db::trs!(
                        "无法确定文件在源码根下的位置",
                        "Cannot determine the file's location under its source root"
                    )
                    .to_owned());
                }
                let root_str = dir_segments[..dir_segments.len() - old_segments.len()].join("/");
                let mut dir =
                    std::path::PathBuf::from(if root_str.is_empty() && old_dir.starts_with('/') {
                        "/".to_string()
                    } else {
                        root_str
                    });
                if !new_package.is_empty() {
                    for segment in new_package.split('.') {
                        dir.push(segment);
                    }
                }
                dir
            }
        }
    };
    let old_path = std::path::PathBuf::from(&old_dir);
    let mut rel = std::path::PathBuf::new();
    let old_parts: Vec<_> = old_path.components().collect();
    let new_parts: Vec<_> = new_dir.components().collect();
    let mut common = 0;
    while common < old_parts.len()
        && common < new_parts.len()
        && old_parts[common] == new_parts[common]
    {
        common += 1;
    }
    for _ in common..old_parts.len() {
        rel.push("..");
    }
    for part in &new_parts[common..] {
        rel.push(part.as_os_str());
    }
    rel.push(&filename);
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

fn package_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail("Not a type"));
    };
    if !at.top_level {
        return Err(fail(base_db::trs!(
            "只能移动文件（顶层类型）到包",
            "Only a file (top-level type) can move to a package"
        )));
    }
    let sema = Semantics::new(db);
    let cu = sema.parse(at.file);
    let current = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| name.text().to_string())
        .unwrap_or_default();
    if destination == current {
        return Err(fail(base_db::trs!(
            "文件已经在这个包里",
            "The file is already in this package"
        )));
    }
    // The destination may name a package that does not exist yet, but it must be a
    // package name: dot-separated identifiers (empty is the default package).
    let valid_package = destination.is_empty()
        || destination.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
                && segment
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        });
    if !valid_package {
        return Err(fail(base_db::tr!(
            "未知的包目标 `{}`",
            "Unknown package destination `{}`",
            destination
        )));
    }
    // `move_files` rewrites imports and adds missing ones, but three shapes would
    // silently break: fully-qualified references, a package-private type used from
    // another file, and any external use when moving into the default package.
    let top_classes: Vec<ClassId> = cu
        .type_decls()
        .filter_map(|decl| sema.class_of_decl(at.file, &decl))
        .collect();
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let mut on_demand_users: Vec<(crate::FileId, String)> = Vec::new();
    for class in &top_classes {
        let refs = ide_db::search::find_references_with_docs(db, &Definition::Class(*class));
        let external = refs.iter().any(|r| r.file_id != at.file.file_id(db));
        if external
            && definition_flags(db, &Definition::Class(*class)).visibility() == Visibility::Package
        {
            return Err(fail(base_db::trs!(
                "包私有类型有外部引用，不能移到别的包",
                "A package-private type has external references and cannot move to another package"
            )));
        }
        if external && destination.is_empty() {
            return Err(fail(base_db::trs!(
                "有外部引用的类型不能移到默认包",
                "A type with external references cannot move to the default package"
            )));
        }
        let simple_name = class_data(db, *class)
            .map(|data| data.name.to_string())
            .unwrap_or_default();
        for reference in &refs {
            let Some(file) = base_db::source_file(db, reference.file_id) else {
                continue;
            };
            let root = roots
                .entry(reference.file_id)
                .or_insert_with(|| base_db::parse(db, file).syntax_node())
                .clone();
            if root
                .covering_element(reference.range)
                .ancestors()
                .any(|node| node.kind() == SyntaxKind::IMPORT_DECL)
            {
                continue;
            }
            if !current.is_empty() {
                let node = match root.covering_element(reference.range) {
                    syntax::NodeOrToken::Node(node) => node,
                    syntax::NodeOrToken::Token(token) => match token.parent() {
                        Some(parent) => parent,
                        None => continue,
                    },
                };
                let outer_text = [
                    node.ancestors()
                        .filter_map(ast::QualifiedName::cast)
                        .find(|segment| {
                            segment
                                .name_ref()
                                .is_some_and(|n| n.syntax().text_range() == reference.range)
                        })
                        .map(|segment| {
                            let mut outer = segment.clone();
                            while let Some(parent) = outer.syntax().parent() {
                                match ast::QualifiedName::cast(parent) {
                                    Some(next) => outer = next,
                                    None => break,
                                }
                            }
                            file.text(db)[usize::from(outer.syntax().text_range().start())
                                ..usize::from(outer.syntax().text_range().end())]
                                .to_owned()
                        }),
                    node.ancestors()
                        .filter_map(ast::ClassType::cast)
                        .find(|segment| {
                            segment
                                .name_ref()
                                .is_some_and(|n| n.syntax().text_range() == reference.range)
                        })
                        .map(|segment| {
                            let mut outer = segment.clone();
                            while let Some(parent) = outer.syntax().parent() {
                                match ast::ClassType::cast(parent) {
                                    Some(next) => outer = next,
                                    None => break,
                                }
                            }
                            file.text(db)[usize::from(outer.syntax().text_range().start())
                                ..usize::from(outer.syntax().text_range().end())]
                                .to_owned()
                        }),
                ]
                .into_iter()
                .flatten()
                .next();
                if let Some(outer_text) = outer_text {
                    if outer_text.starts_with(&format!("{current}.")) {
                        return Err(fail(base_db::trs!(
                            "全限定名引用无法自动更新，请先改成简单名",
                            "Fully-qualified references cannot be updated automatically; use the simple name first"
                        )));
                    }
                }
            }
            if reference.file_id != at.file.file_id(db) && !destination.is_empty() {
                let user_cu = sema.parse(file);
                let wildcard = user_cu.imports().any(|import| {
                    import.is_on_demand()
                        && !import.is_static()
                        && import
                            .name()
                            .is_some_and(|name| name.text() == current.as_str())
                });
                if wildcard {
                    let entry = (
                        reference.file_id,
                        format!("{}.{}", destination, simple_name),
                    );
                    if !on_demand_users.contains(&entry) {
                        on_demand_users.push(entry);
                    }
                }
            }
        }
    }
    let mut change =
        crate::move_class::move_files(db, &[(at.file.file_id(db), destination.to_owned())]);
    for (user_id, import_name) in on_demand_users {
        let Some(user) = base_db::source_file(db, user_id) else {
            continue;
        };
        let edit = ide_db::imports::insert_import(db, user, &import_name);
        let position = change
            .edits
            .iter()
            .position(|(file_id, _)| *file_id == user_id);
        let edits = match position {
            Some(index) => &mut change.edits[index].1,
            None => {
                change.edits.push((user_id, Vec::new()));
                &mut change.edits.last_mut().expect("just pushed").1
            }
        };
        if !edits
            .iter()
            .any(|done| done.range == edit.range && done.new_text == edit.new_text)
        {
            edits.push(edit);
            edits.sort_by_key(|done| (done.range.start(), done.range.end()));
            edits.dedup();
        }
    }
    let rename = package_rename(db, at.file, &current, destination).map_err(fail)?;
    change.file_renames.push((at.file.file_id(db), rename));
    Ok((change, Vec::new()))
}

// ---------------------------------------------------------------------------
// Type -> class / new file
// ---------------------------------------------------------------------------

struct TypeDest {
    container: Option<ClassId>,
    top: Option<ClassId>,
    simple: String,
    qualified: String,
}

fn expr_for_moved_type(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    dest: &TypeDest,
    builder: &mut Builder,
) -> String {
    if let Some(top) = dest.top {
        return expr_for_class(db, sema, file, node, top, builder);
    }
    let Some(container) = dest.container else {
        return dest.qualified.clone();
    };
    if hir::class_decl_file(db, container) == Some(file) {
        return dest.qualified.clone();
    }
    if let Some(enclosing) = sema.enclosing_class(file, node) {
        if enclosing == container || is_subclass_of(db, enclosing, container) {
            return dest.simple.clone();
        }
    }
    let scope = sema.type_scope(file, node);
    match resolve_simple_type(db, &scope, &dest.simple) {
        Some(TypeNs::Class(found))
            if class_data(db, found)
                .is_some_and(|data| data.name.as_str() == dest.simple && found == container) =>
        {
            dest.simple.clone()
        }
        Some(_) => dest.qualified.clone(),
        None => {
            builder.add(
                db,
                file,
                ide_db::imports::insert_import(db, file, &dest.qualified),
            );
            dest.simple.clone()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_type_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    moved: ClassId,
    moved_decl_range: TextRange,
    moved_file: SourceFile,
    dest: &TypeDest,
    builder: &mut Builder,
    warnings: &mut Vec<HierarchyWarning>,
) {
    let def = Definition::Class(moved);
    let refs = ide_db::search::find_references_with_docs(db, &def);
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        if reference.file_id == moved_file.file_id(db)
            && moved_decl_range.contains_range(reference.range)
        {
            continue;
        }
        let root = roots
            .entry(reference.file_id)
            .or_insert_with(|| base_db::parse(db, file).syntax_node());
        let text = file.text(db);
        // In a doc comment? Warn instead of guessing the segment structure.
        let token_at = root
            .token_at_offset(reference.range.start())
            .right_biased()
            .or_else(|| root.token_at_offset(reference.range.start()).left_biased());
        if token_at.is_some_and(|token| token.kind() == SyntaxKind::DOC_COMMENT) {
            warnings.push(warning(
                base_db::trs!(
                    "文档注释里的引用需要手动更新",
                    "A Javadoc reference needs a manual update"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        if let Some(import) = root
            .covering_element(reference.range)
            .ancestors()
            .find_map(ast::ImportDecl::cast)
        {
            if let Some(name) = import.name() {
                // Keep whatever follows the moved segment (`import p.Outer.Inner;`
                // moving Outer, or the member of a static import).
                let name_range = name.syntax().text_range();
                let mut suffix = String::new();
                for segment in name
                    .syntax()
                    .descendants()
                    .filter_map(ast::QualifiedName::cast)
                {
                    if segment
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == reference.range)
                    {
                        let end = usize::from(segment.syntax().text_range().end());
                        let name_end = usize::from(name_range.end());
                        if end <= name_end {
                            suffix = text[end..name_end].to_owned();
                        }
                        break;
                    }
                }
                builder.add(
                    db,
                    file,
                    TextEdit::replace(name_range, format!("{}{suffix}", dest.qualified)),
                );
            }
            continue;
        }
        // ClassType segment: replace up to the end of the moved segment, keep the rest.
        let mut replaced = false;
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let dest_expr = expr_for_moved_type(db, sema, file, &node, dest, builder);
        if let Some(segment) = node
            .ancestors()
            .filter_map(ast::ClassType::cast)
            .find(|segment| {
                segment
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == reference.range)
            })
        {
            let mut outer = segment.clone();
            while let Some(parent) = outer.syntax().parent() {
                match ast::ClassType::cast(parent) {
                    Some(next) => outer = next,
                    None => break,
                }
            }
            let type_args = segment
                .type_arg_list()
                .map(|list| list.syntax().text().to_string())
                .unwrap_or_default();
            let suffix = &text[usize::from(segment.syntax().text_range().end())
                ..usize::from(outer.syntax().text_range().end())];
            builder.add(
                db,
                file,
                TextEdit::replace(
                    outer.syntax().text_range(),
                    format!("{dest_expr}{type_args}{suffix}"),
                ),
            );
            replaced = true;
        }
        if replaced {
            continue;
        }
        if let Some(segment) =
            node.ancestors()
                .filter_map(ast::QualifiedName::cast)
                .find(|segment| {
                    segment
                        .name_ref()
                        .is_some_and(|name| name.syntax().text_range() == reference.range)
                })
        {
            let mut outer = segment.clone();
            while let Some(parent) = outer.syntax().parent() {
                match ast::QualifiedName::cast(parent) {
                    Some(next) => outer = next,
                    None => break,
                }
            }
            let suffix = &text[usize::from(segment.syntax().text_range().end())
                ..usize::from(outer.syntax().text_range().end())];
            builder.add(
                db,
                file,
                TextEdit::replace(outer.syntax().text_range(), format!("{dest_expr}{suffix}")),
            );
            continue;
        }
        builder.add(db, file, TextEdit::replace(reference.range, dest_expr));
    }
}

fn type_to_class_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail("Not a type"));
    };
    let target_class = all_source_classes(db)
        .into_iter()
        .find(|class| qualified(*class, db) == destination)
        .ok_or_else(|| {
            fail(base_db::trs!(
                "目标类没有源文件",
                "The destination class has no source file"
            ))
        })?;
    if target_class == at.class
        || is_descendant_of(db, target_class, at.class)
        || at.container == Some(target_class)
    {
        return Err(fail(base_db::trs!(
            "不能移到自己的类里",
            "The type cannot move into itself"
        )));
    }
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if matches!(target_data.kind, ClassKind::Enum | ClassKind::Annotation) {
        return Err(fail(base_db::trs!(
            "类型不能移到枚举或注解里",
            "A type cannot move into an enum or annotation"
        )));
    }
    if !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型目标类暂不支持",
            "Generic destination classes are not supported yet"
        )));
    }
    if class_destination(db, target_class).is_none() {
        return Err(fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        )));
    }
    let simple = target_data.name.to_string();
    let _ = simple;
    let moved_name = class_data(db, at.class)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    if class_data(db, target_class)
        .is_some_and(|data| data.fields.iter().any(|field| field.name == moved_name))
    {
        return Err(fail(base_db::trs!(
            "目标类已经声明了同名成员",
            "The destination already declares a member with this name"
        )));
    }
    if hir::nested_class(db, target_class, &moved_name).is_some() {
        return Err(fail(base_db::tr!(
            "目标类已经声明了 `{}`",
            "The destination already declares `{}`",
            moved_name
        )));
    }
    let sema = Semantics::new(db);
    check_decl_access(
        db,
        &sema,
        at.file,
        at.decl.syntax(),
        &Definition::Class(at.class),
        target_class,
    )
    .map_err(fail)?;
    check_outer_instance_refs(db, &sema, at)?;
    check_refs_can_access_target(
        db,
        &Definition::Class(at.class),
        target_class,
        Some((at.file.file_id(db), at.decl.syntax().text_range())),
    )?;
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    if at.top_level {
        let cu = sema.parse(at.file);
        if cu.type_decls().count() == 1 {
            return Err(fail(base_db::trs!(
                "这是文件里唯一的顶层类型；请改用“移到包”",
                "This is the file's only top-level type; move the file to a package instead"
            )));
        }
    }
    let (mut text, range) = decl_with_doc(&at.text, at.decl.syntax());
    let slice_start = range.start();
    let own_indent = line_indent(&at.text, at.decl.syntax().text_range().start());
    let mut builder = Builder::default();
    qualify_static_refs_in_slice(
        db,
        &sema,
        at.file,
        target.file,
        target_class,
        at.decl.syntax(),
        at.class,
        Some(&Definition::Class(at.class)),
        &mut text,
        slice_start,
        &mut builder,
    );
    if matches!(at.decl, ast::TypeDecl::ClassDecl(_)) {
        text = insert_modifier_in_slice(text, at.decl.syntax(), slice_start, "static");
    }
    let from_container = at.container.unwrap_or(at.class);
    if target_data.is_interface() || !same_nest(db, from_container, target_class) {
        text = ensure_public_in_slice(text, at.decl.syntax(), slice_start);
    }
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, at.file, &at.text, at.decl.syntax());
    add_imports_for_nodes(
        db,
        &sema,
        at.file,
        target.file,
        target_class,
        &[at.decl.syntax()],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;
    let dest = TypeDest {
        container: Some(target_class),
        top: None,
        simple: moved_name.clone(),
        qualified: format!("{}.{moved_name}", qualified(target_class, db)),
    };
    rewrite_type_refs(
        db,
        &sema,
        at.class,
        at.decl.syntax().text_range(),
        at.file,
        &dest,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

fn check_outer_instance_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    at: &TypeAt,
) -> Result<(), Vec<String>> {
    let Some(outer) = at.container else {
        return Ok(());
    };
    let is_static_nested = at
        .decl
        .modifier_list()
        .is_some_and(|mods| mods.has(SyntaxKind::STATIC_KW));
    if is_static_nested {
        return Ok(());
    }
    if !matches!(at.decl, ast::TypeDecl::ClassDecl(_)) {
        return Ok(());
    }
    for node in at.decl.syntax().descendants() {
        if node.kind() == SyntaxKind::THIS_KW || node.kind() == SyntaxKind::SUPER_KW {
            if let Some(this_expr) = ast::ThisExpr::cast(node.clone()) {
                if this_expr.qualifier().is_some() {
                    return Err(fail(base_db::trs!(
                        "这个内部类用到了外层实例",
                        "This inner class uses its enclosing instance"
                    )));
                }
            }
        }
    }
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let Some(def) = sema.classify_name_ref(at.file, &name_ref) else {
            continue;
        };
        if def.container_class() != Some(outer) {
            continue;
        }
        let flags = definition_flags(db, &def);
        if !flags.is_static() {
            return Err(fail(base_db::trs!(
                "这个内部类用到了外层实例的成员",
                "This inner class uses a member of its enclosing instance"
            )));
        }
    }
    Ok(())
}

fn generated_imports(db: &dyn Db, sema: &Semantics<'_>, at: &TypeAt) -> Vec<String> {
    let package = package_of(db, at.class);
    let mut imports = Vec::new();
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let used = match sema.classify_name_ref(at.file, &name_ref) {
            Some(Definition::Class(used)) => used,
            Some(Definition::Method(ctor))
                if class_data(db, ctor.class).is_some_and(|data| {
                    data.methods
                        .get(ctor.idx as usize)
                        .is_some_and(|method| method.is_constructor)
                }) =>
            {
                ctor.class
            }
            _ => continue,
        };
        if used == at.class || is_descendant_of(db, used, at.class) {
            continue;
        }
        if package_of(db, used) == package || package_of(db, used) == "java.lang" {
            continue;
        }
        if let Some(name) = ide_db::imports::importable_name(db, used) {
            if !imports.contains(&name) {
                imports.push(name);
            }
        }
    }
    imports.sort();
    imports
}

fn generated_static_imports(db: &dyn Db, sema: &Semantics<'_>, at: &TypeAt) -> Vec<String> {
    let supers: FxHashSet<ClassId> = hir::all_supers(db, at.class).iter().copied().collect();
    let mut imports = Vec::new();
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let found = match sema.classify_name_ref(at.file, &name_ref) {
            Some(found @ (Definition::Field(_) | Definition::Method(_))) => found,
            _ => continue,
        };
        if !definition_flags(db, &found).is_static() {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        if container == at.class || supers.contains(&container) {
            continue;
        }
        let parent = name_ref.syntax().parent();
        let has_owner = parent.as_ref().is_some_and(|parent| {
            if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                call.receiver().is_some()
                    && call
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                access.receiver().is_some()
                    && access
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else {
                false
            }
        });
        if has_owner
            || name_ref
                .syntax()
                .ancestors()
                .any(|node| node.kind() == SyntaxKind::METHOD_REF)
        {
            continue;
        }
        let member = match &found {
            Definition::Field(field) => class_data(db, field.class).and_then(|data| {
                data.fields
                    .get(field.idx as usize)
                    .map(|field| field.name.to_string())
            }),
            Definition::Method(method) => class_data(db, method.class).and_then(|data| {
                data.methods
                    .get(method.idx as usize)
                    .map(|method| method.name.to_string())
            }),
            _ => None,
        };
        if let Some(member) = member {
            let qualified = format!("{}.{member}", qualified(container, db));
            if !imports.contains(&qualified) {
                imports.push(qualified);
            }
        }
    }
    imports.sort();
    imports
}

fn check_new_file_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    at: &TypeAt,
) -> Result<(), Vec<String>> {
    let Some(outer) = at.container else {
        return Ok(());
    };
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let Some(def) = sema.classify_name_ref(at.file, &name_ref) else {
            continue;
        };
        if def == Definition::Class(at.class) {
            continue;
        }
        let container = if def == Definition::Class(outer) {
            Some(outer)
        } else {
            def.container_class()
        };
        if container == Some(outer)
            && definition_flags(db, &def).visibility() == Visibility::Private
        {
            return Err(fail(base_db::tr!(
                "移动后无法访问 `{}`",
                "`{}` will not be accessible after the move",
                name_ref.text()
            )));
        }
    }
    Ok(())
}

fn type_to_new_file_edit(db: &dyn Db, movable: &Movable) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail("Not a type"));
    };
    if at.top_level {
        let sema = Semantics::new(db);
        let cu = sema.parse(at.file);
        let names: Vec<String> = cu
            .type_decls()
            .filter_map(|decl| decl.name().map(|name| name.text().to_string()))
            .collect();
        if names.len() == 1 && names[0] == at.file.name(db).as_str() {
            return Err(fail(base_db::trs!(
                "这个类型已经在自己的文件里",
                "This type already has its own file"
            )));
        }
    }
    check_outer_instance_refs(db, &sema_for(db), at)?;
    let sema = Semantics::new(db);
    check_decl_access(
        db,
        &sema,
        at.file,
        at.decl.syntax(),
        &Definition::Class(at.class),
        at.class,
    )
    .map_err(fail)?;
    check_new_file_access(db, &sema, at)?;
    {
        let simple_name = class_data(db, at.class)
            .map(|data| data.name.to_string())
            .unwrap_or_default();
        let package = package_of(db, at.class);
        let dest_qualified = if package.is_empty() {
            simple_name.clone()
        } else {
            format!("{package}.{simple_name}")
        };
        let type_exists = all_source_classes(db)
            .iter()
            .any(|class| *class != at.class && qualified(*class, db) == dest_qualified);
        let file_exists = hir::source_class_index(db).iter_all().any(|(_, file, _)| {
            file.name(db).as_str() == simple_name && file.dir(db) == at.file.dir(db)
        });
        if type_exists || file_exists {
            return Err(fail(base_db::tr!(
                "同包里已经有 `{}`",
                "The package already contains `{}`",
                dest_qualified
            )));
        }
    }
    let (mut text, range) = decl_with_doc(&at.text, at.decl.syntax());
    let slice_start = range.start();
    text = remove_modifier_in_slice(text, at.decl.syntax(), slice_start, SyntaxKind::STATIC_KW);
    text = ensure_public_in_slice(text, at.decl.syntax(), slice_start);
    let own_indent = line_indent(&at.text, at.decl.syntax().text_range().start());
    let decl_text = dedent(&text, &own_indent);
    let cu = sema.parse(at.file);
    let package_line = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| format!("package {};\n\n", name.text()))
        .unwrap_or_default();
    let imports = generated_imports(db, &sema, at);
    let mut import_lines = imports
        .iter()
        .map(|name| format!("import {name};\n"))
        .collect::<String>();
    for name in generated_static_imports(db, &sema, at) {
        import_lines.push_str(&format!("import static {name};\n"));
    }
    let imports_block = if import_lines.is_empty() {
        String::new()
    } else {
        format!("{import_lines}\n")
    };
    let content = format!("{package_line}{imports_block}{decl_text}");
    let simple = class_data(db, at.class)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    let mut builder = Builder::default();
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, at.file, &at.text, at.decl.syntax());
    builder
        .creates
        .push((at.file.file_id(db), format!("{simple}.java"), content));
    let package = package_of(db, at.class);
    let dest = TypeDest {
        container: None,
        top: Some(at.class),
        simple: simple.clone(),
        qualified: if package.is_empty() {
            simple.clone()
        } else {
            format!("{package}.{simple}")
        },
    };
    rewrite_type_refs(
        db,
        &sema,
        at.class,
        at.decl.syntax().text_range(),
        at.file,
        &dest,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

fn sema_for(db: &dyn Db) -> Semantics<'_> {
    Semantics::new(db)
}

// ---------------------------------------------------------------------------
// Instance method -> field / parameter
// ---------------------------------------------------------------------------

fn inside_nested_type(
    node: &SyntaxNode,
    method_decl: &SyntaxNode,
    source_decl: &SyntaxNode,
) -> bool {
    for ancestor in node.ancestors().skip(1) {
        if &ancestor == method_decl {
            return false;
        }
        if ancestor == *source_decl {
            return false;
        }
        if ast::TypeDecl::cast(ancestor.clone()).is_some() {
            return true;
        }
    }
    false
}

fn receiver_text(expr: &ast::Expr) -> String {
    let text = expr.syntax().text().to_string();
    match expr {
        ast::Expr::NameExpr(_)
        | ast::Expr::ThisExpr(_)
        | ast::Expr::FieldAccess(_)
        | ast::Expr::MethodCall(_)
        | ast::Expr::ParenExpr(_)
        | ast::Expr::NewExpr(_)
        | ast::Expr::ClassLiteral(_) => text,
        _ => format!("({text})"),
    }
}

fn enclosing_class_at(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file_id: crate::FileId,
    range: TextRange,
    roots: &mut FxHashMap<crate::FileId, SyntaxNode>,
) -> Option<ClassId> {
    let file = base_db::source_file(db, file_id)?;
    let root = roots
        .entry(file_id)
        .or_insert_with(|| base_db::parse(db, file).syntax_node());
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    sema.enclosing_class(file, &node)
}

fn needs_public_for_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    visibility: Visibility,
    container: ClassId,
    refs: &[ide_db::search::Reference],
    roots: &mut FxHashMap<crate::FileId, SyntaxNode>,
) -> bool {
    if visibility == Visibility::Public {
        return false;
    }
    for reference in refs {
        let Some(enclosing) =
            enclosing_class_at(db, sema, reference.file_id, reference.range, roots)
        else {
            continue;
        };
        let ok = match visibility {
            Visibility::Public => true,
            Visibility::Private => enclosing == container,
            Visibility::Package => package_of(db, enclosing) == package_of(db, container),
            Visibility::Protected => {
                package_of(db, enclosing) == package_of(db, container)
                    || is_subclass_of(db, enclosing, container)
            }
        };
        if !ok {
            return true;
        }
    }
    false
}

fn instance_method_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &MoveDestination,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::InstanceMethod {
        method,
        source,
        decl,
    } = movable
    else {
        return Err(fail("Not an instance method"));
    };
    let method = *method;
    let source_data = class_data(db, source.class)
        .ok_or_else(|| fail(base_db::trs!("找不到这个类", "The class was not found")))?;
    let method_data = source_data
        .methods
        .get(method.idx as usize)
        .ok_or_else(|| fail(base_db::trs!("找不到这个方法", "The method was not found")))?;
    if method_data.flags.contains(Modifiers::ABSTRACT) || decl.body().is_none() {
        return Err(fail(base_db::trs!(
            "抽象方法不能移动",
            "An abstract method cannot be moved"
        )));
    }
    if method_data.flags.contains(Modifiers::NATIVE) {
        return Err(fail(base_db::trs!(
            "native 方法不能移动",
            "A native method cannot be moved"
        )));
    }
    if method_data.flags.contains(Modifiers::SYNCHRONIZED) {
        return Err(fail(base_db::trs!(
            "synchronized 方法不能移动（锁对象会改变）",
            "A synchronized method cannot be moved (the lock object would change)"
        )));
    }
    if !source_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型类中的实例方法暂不支持移动",
            "Instance methods of generic classes are not supported yet"
        )));
    }
    // `super` of the declaring class (or a qualified `Outer.super`) would change
    // meaning; a `super` inside a nested type declared in the body moves with it.
    let bad_super = decl.syntax().descendants().any(|node| {
        if node.kind() != SyntaxKind::SUPER_EXPR {
            return false;
        }
        let qualified = ast::SuperExpr::cast(node.clone())
            .is_some_and(|super_expr| super_expr.qualifier().is_some());
        qualified || !inside_nested_type(&node, decl.syntax(), source.decl.syntax())
    });
    if bad_super {
        return Err(fail(base_db::trs!(
            "用到 super 的方法不能移动",
            "A method that uses super cannot be moved"
        )));
    }
    let Some(body) = decl.body() else {
        return Err(fail(base_db::trs!(
            "方法没有方法体",
            "The method has no body"
        )));
    };
    let sema = Semantics::new(db);
    let body_id = sema.body_of(source.file, body.syntax()).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到方法体",
            "The method body was not found"
        ))
    })?;
    let inferred = hir::infer(db, body_id);

    // The destination variable: a field of the declaring class or one of its parameters.
    let param_list = decl.param_list();
    let mut dest_index: Option<usize> = None;
    let mut dest_param_range: Option<TextRange> = None;
    let mut target_class: Option<ClassId> = None;
    let mut dest_field: Option<hir::FieldId> = None;
    if destination.kind == "field" {
        let Some(field_name) = destination.id.strip_prefix("field:") else {
            return Err(fail("Not a field destination"));
        };
        let Some(body_decl) = source.decl.body() else {
            return Err(fail(base_db::trs!("类没有类体", "The class has no body")));
        };
        for member in body_decl.members() {
            let ast::Member::FieldDecl(field_decl) = member else {
                continue;
            };
            if field_decl.declarators().count() != 1 {
                continue;
            }
            let Some(declarator) = field_decl.declarators().next() else {
                continue;
            };
            if declarator
                .name()
                .is_none_or(|name| name.text() != field_name)
            {
                continue;
            }
            let Some(field) = sema.field_of_decl(source.file, declarator.syntax()) else {
                continue;
            };
            dest_field = Some(field);
            if let Ty::Class(dest, _) = field_ty(db, field) {
                target_class = Some(dest);
            }
            break;
        }
        if dest_field.is_none() {
            return Err(fail(base_db::trs!(
                "找不到目标字段",
                "The destination field was not found"
            )));
        }
    } else if destination.kind == "parameter" {
        let Some(param_name) = destination.id.strip_prefix("parameter:") else {
            return Err(fail("Not a parameter destination"));
        };
        let Some(list) = param_list.as_ref() else {
            return Err(fail(base_db::trs!(
                "方法没有形参表",
                "The method has no parameter list"
            )));
        };
        for (index, param) in list.params().enumerate() {
            let Some(name) = param.name() else {
                continue;
            };
            if name.text() != param_name {
                continue;
            }
            dest_index = Some(index);
            dest_param_range = Some(name.syntax().text_range());
            let scope = sema.type_scope(source.file, list.syntax());
            {
                let type_ref = hir::lower_param_type(&param);
                if let Ty::Class(dest, _) = hir::lower_type_ref(db, &scope, &type_ref) {
                    target_class = Some(dest);
                }
            }
            break;
        }
        if dest_index.is_none() {
            return Err(fail(base_db::trs!(
                "找不到目标形参",
                "The destination parameter was not found"
            )));
        }
    } else {
        return Err(fail("Not an instance-method destination"));
    }
    let Some(target_class) = target_class else {
        return Err(fail(base_db::trs!(
            "目标的类型不是类",
            "The destination's type is not a class"
        )));
    };
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if !target_data.is_source || !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "目标类没有源文件或是泛型类",
            "The destination class has no source file or is generic"
        )));
    }
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    let target_interface = target_data.is_interface();

    // Overriding/overridden methods dispatch through the source hierarchy; moving them
    // would change which implementation runs.
    {
        let params = erased_params(db, &method_sig(db, method).params);
        let shares =
            |class: ClassId| -> bool { declares_erased(db, class, &method_data.name, &params) };
        let overridden = hir::all_supers(db, source.class)
            .iter()
            .any(|sup| shares(*sup));
        let overrides = crate::navigation::all_subclasses(db, source.class)
            .iter()
            .any(|sub| shares(*sub));
        if overridden || overrides {
            return Err(fail(base_db::trs!(
                "覆写方法不能移动（会改变分发）",
                "An overriding method cannot be moved (dispatch would change)"
            )));
        }
    }
    // Recursive calls keep this from being a plain move.
    let def = Definition::Method(method);
    let refs = ide_db::search::find_references(db, &def);
    if refs.iter().any(|reference| {
        reference.range.start() >= body.syntax().text_range().start()
            && reference.range.end() <= body.syntax().text_range().end()
            && reference.file_id == source.file.file_id(db)
    }) {
        return Err(fail(base_db::trs!(
            "递归调用的方法不能移动",
            "A method that calls itself cannot be moved"
        )));
    }
    check_refs_can_access_target(
        db,
        &def,
        target_class,
        Some((source.file.file_id(db), decl.syntax().text_range())),
    )?;

    let dest_local = dest_param_range.and_then(|range| {
        inferred
            .locals()
            .iter()
            .enumerate()
            .find(|(_, local)| local.decl_range == range)
            .map(|(idx, _)| hir::LocalDef {
                body: body_id,
                id: idx as u32,
            })
    });
    let is_dest_ref = |found: &Definition| -> bool {
        dest_local.is_some_and(|local| matches!(found, Definition::Local(found) if *found == local))
    };

    // Does the body use the origin instance?
    let mut origin_used = false;
    for node in body.syntax().descendants() {
        if node.kind() == SyntaxKind::THIS_EXPR {
            if let Some(this_expr) = ast::ThisExpr::cast(node.clone()) {
                if this_expr.qualifier().is_some() {
                    return Err(fail(base_db::trs!(
                        "用到了限定 this 的方法不能移动",
                        "A method that uses a qualified this cannot be moved"
                    )));
                }
                if inside_nested_type(&node, decl.syntax(), source.decl.syntax()) {
                    continue;
                }
                origin_used = true;
            }
        }
    }
    let source_supers: FxHashSet<ClassId> =
        hir::all_supers(db, source.class).iter().copied().collect();
    for name_ref in body.syntax().descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source.file, &name_ref) else {
            continue;
        };
        if is_dest_ref(&found) {
            if inside_nested_type(name_ref.syntax(), decl.syntax(), source.decl.syntax()) {
                return Err(fail(base_db::trs!(
                    "目标形参在嵌套类里被使用，不能移动",
                    "The destination parameter is used in a nested class and cannot move"
                )));
            }
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        let flags = definition_flags(db, &found);
        if flags.is_static() {
            continue;
        }
        if container != source.class
            && source
                .class
                .binary_name(db)
                .to_string()
                .starts_with(&format!("{}$", container.binary_name(db)))
        {
            return Err(fail(base_db::trs!(
                "嵌套类捕获了外层实例，不能移动",
                "A nested class captures the enclosing instance and cannot move"
            )));
        }
        if container != source.class && !source_supers.contains(&container) {
            continue;
        }
        if inside_nested_type(name_ref.syntax(), decl.syntax(), source.decl.syntax()) {
            return Err(fail(base_db::trs!(
                "嵌套类捕获了外层实例，不能移动",
                "A nested class captures the enclosing instance and cannot move"
            )));
        }
        if !accessible(db, &found, target_class) {
            return Err(fail(base_db::tr!(
                "移动后无法访问 `{}`",
                "`{}` will not be accessible after the move",
                name_ref.text()
            )));
        }
        origin_used = true;
    }

    // Visibility widening for rewritten call sites.
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let method_needs_public = needs_public_for_refs(
        db,
        &sema,
        method_data.flags.visibility(),
        target_class,
        &refs,
        &mut roots,
    );
    let field_needs_public = dest_field.is_some_and(|field| {
        let flags = hir::field_flags(db, field).unwrap_or_default();
        needs_public_for_refs(
            db,
            &sema,
            flags.visibility(),
            source.class,
            &refs,
            &mut roots,
        )
    });

    // The origin parameter name.
    let origin_name = if origin_used {
        let mut taken: FxHashSet<String> = FxHashSet::default();
        if let Some(list) = param_list.as_ref() {
            taken.extend(
                list.params()
                    .filter_map(|param| param.name().map(|name| name.text().to_string())),
            );
        }
        taken.extend(inferred.locals().iter().map(|local| local.name.to_string()));
        taken.extend(
            target_data
                .fields
                .iter()
                .map(|field| field.name.to_string()),
        );
        let base = {
            let simple = source_data.name.to_string();
            let mut chars = simple.chars();
            match chars.next() {
                Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
                None => "origin".to_owned(),
            }
        };
        let mut name = base.clone();
        let mut suffix = 2;
        while taken.contains(&name) {
            name = format!("{base}{suffix}");
            suffix += 1;
        }
        name
    } else {
        String::new()
    };

    // Resulting signature must not collide in the target.
    {
        let mut params = erased_params(db, &method_sig(db, method).params);
        if let Some(index) = dest_index {
            params.remove(index);
            if origin_used {
                params.insert(index, qualified(source.class, db));
            }
        } else if origin_used {
            params.insert(0, qualified(source.class, db));
        }
        // Declared in the target, inherited as a static (which an instance method may
        // not override), or declared by a target subclass (which would override the
        // moved method and change dispatch at rewritten call sites).
        let clash = declares_erased(db, target_class, &method_data.name, &params)
            || hir::all_supers(db, target_class).iter().any(|sup| {
                class_data(db, *sup).is_some_and(|data| {
                    data.methods.iter().enumerate().any(|(idx, candidate)| {
                        !candidate.is_constructor
                            && candidate.flags.is_static()
                            && candidate.name == method_data.name
                            && erased_params(
                                db,
                                &method_sig(
                                    db,
                                    hir::MethodId {
                                        class: *sup,
                                        idx: idx as u32,
                                    },
                                )
                                .params,
                            ) == params
                    })
                })
            })
            || crate::navigation::all_subclasses(db, target_class)
                .iter()
                .any(|sub| declares_erased(db, *sub, &method_data.name, &params));
        if clash {
            return Err(fail(base_db::trs!(
                "目标类已经声明了同名方法",
                "The destination already declares a method with this name and parameters"
            )));
        }
    }

    let mut builder = Builder::default();
    let mut warnings = Vec::new();

    // Field visibility widening in the source file.
    if field_needs_public {
        if let Some(field) = dest_field {
            let _ = field;
            if let Some(body_decl) = source.decl.body() {
                for member in body_decl.members() {
                    let ast::Member::FieldDecl(field_decl) = member else {
                        continue;
                    };
                    let Some(declarator) = field_decl.declarators().next() else {
                        continue;
                    };
                    if sema.field_of_decl(source.file, declarator.syntax()) == dest_field {
                        let slice = field_decl.syntax().text().to_string();
                        let widened = ensure_public_in_slice(
                            slice,
                            field_decl.syntax(),
                            field_decl.syntax().text_range().start(),
                        );
                        builder.add(
                            db,
                            source.file,
                            TextEdit::replace(field_decl.syntax().text_range(), widened),
                        );
                    }
                }
            }
        }
    }

    // Build the moved declaration text.
    let (mut text, slice_range) = decl_with_doc(&source.text, decl.syntax());
    let slice_start = slice_range.start();
    let mut replacements: Vec<(TextRange, String)> = Vec::new();
    // Parameter list.
    if let Some(list) = param_list.as_ref() {
        let originals: Vec<String> = list
            .params()
            .map(|param| param.syntax().text().to_string().trim().to_owned())
            .collect();
        let origin_type = expr_for_class_in_scope(
            db,
            target.file,
            &hir::TypeScope::class(db, target_class),
            source.class,
            &mut builder,
        );
        let mut new_params: Vec<String> = Vec::new();
        if let Some(index) = dest_index {
            for (i, param) in originals.iter().enumerate() {
                if i == index {
                    if origin_used {
                        new_params.push(format!("{origin_type} {origin_name}"));
                    }
                } else {
                    new_params.push(param.clone());
                }
            }
        } else {
            if origin_used {
                new_params.push(format!("{origin_type} {origin_name}"));
            }
            new_params.extend(originals);
        }
        if let Some(inner) = paren_inner(list.syntax()) {
            replacements.push((inner, new_params.join(", ")));
        }
    }
    // Body references.
    let source_expr = expr_for_class_in_scope(
        db,
        target.file,
        &hir::TypeScope::class(db, target_class),
        source.class,
        &mut builder,
    );
    for name_ref in body.syntax().descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source.file, &name_ref) else {
            continue;
        };
        let range = name_ref.syntax().text_range();
        if is_dest_ref(&found) {
            // `b.foo` / `b.m()` -> `foo` / `m()`; a bare `b` -> `this`.
            let expr_node = name_ref.syntax().parent();
            let parent = expr_node.as_ref().and_then(|node| node.parent());
            let mut handled = false;
            if let Some(parent) = parent.as_ref() {
                if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                    if let Some(receiver) = access.receiver() {
                        if receiver.syntax().text_range()
                            == expr_node.as_ref().map(|n| n.text_range()).unwrap_or(range)
                        {
                            if let Some(dot) = access.dot_token() {
                                replacements.push((
                                    TextRange::new(
                                        receiver.syntax().text_range().start(),
                                        dot.text_range().end(),
                                    ),
                                    String::new(),
                                ));
                                handled = true;
                            }
                        }
                    }
                } else if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                    if let Some(receiver) = call.receiver() {
                        if receiver.syntax().text_range()
                            == expr_node.as_ref().map(|n| n.text_range()).unwrap_or(range)
                        {
                            if let Some(dot) = call
                                .syntax()
                                .children_with_tokens()
                                .filter_map(|e| e.into_token())
                                .find(|token| token.kind() == SyntaxKind::DOT)
                            {
                                replacements.push((
                                    TextRange::new(
                                        receiver.syntax().text_range().start(),
                                        dot.text_range().end(),
                                    ),
                                    String::new(),
                                ));
                                handled = true;
                            }
                        }
                    }
                }
            }
            if !handled {
                replacements.push((range, "this".to_owned()));
            }
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        let flags = definition_flags(db, &found);
        // The receiver, when this name is the member name of a call/access.
        let parent = name_ref.syntax().parent();
        let receiver: Option<ast::Expr> = parent.as_ref().and_then(|node| {
            if let Some(call) = ast::MethodCall::cast(node.clone()) {
                if call
                    .name_ref()
                    .is_some_and(|found| found.syntax().text_range() == range)
                {
                    return call.receiver();
                }
            }
            if let Some(access) = ast::FieldAccess::cast(node.clone()) {
                if access
                    .name_ref()
                    .is_some_and(|found| found.syntax().text_range() == range)
                {
                    return access.receiver();
                }
            }
            None
        });
        let has_receiver = receiver.is_some();
        if flags.is_static() {
            if !has_receiver {
                let owner_expr = if container == source.class {
                    source_expr.clone()
                } else {
                    expr_for_class_in_scope(
                        db,
                        target.file,
                        &hir::TypeScope::class(db, target_class),
                        container,
                        &mut builder,
                    )
                };
                replacements.push((range, format!("{owner_expr}.{}", name_ref.text())));
            }
        } else if !has_receiver && (container == source.class || source_supers.contains(&container))
        {
            replacements.push((range, format!("{origin_name}.{}", name_ref.text())));
        }
    }
    for node in body.syntax().descendants() {
        if node.kind() != SyntaxKind::THIS_EXPR {
            continue;
        }
        let Some(this_expr) = ast::ThisExpr::cast(node.clone()) else {
            continue;
        };
        if this_expr.qualifier().is_some()
            || inside_nested_type(&node, decl.syntax(), source.decl.syntax())
        {
            continue;
        }
        // `this.staticMember` keeps the static via the source class.
        let parent = node.parent();
        let static_owner = parent.as_ref().and_then(|parent| {
            let name_ref = if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                call.name_ref()
            } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                access.name_ref()
            } else {
                None
            };
            name_ref.and_then(|name_ref| {
                let found = sema.classify_name_ref(source.file, &name_ref)?;
                if definition_flags(db, &found).is_static() {
                    found.container_class()
                } else {
                    None
                }
            })
        });
        let this_text = match static_owner {
            Some(owner) if owner == source.class => source_expr.clone(),
            Some(owner) => expr_for_class_in_scope(
                db,
                target.file,
                &hir::TypeScope::class(db, target_class),
                owner,
                &mut builder,
            ),
            None => origin_name.clone(),
        };
        replacements.push((node.text_range(), this_text));
    }
    // Javadoc @param tags follow the new list.
    {
        let names_before: Vec<String> = param_list
            .as_ref()
            .map(|list| {
                list.params()
                    .filter_map(|param| param.name().map(|name| name.text().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let mut targets: Vec<(Option<usize>, String)> = Vec::new();
        if dest_index.is_none() && origin_used {
            targets.push((None, origin_name.clone()));
        }
        match dest_index {
            Some(index) => {
                for (i, name) in names_before.iter().enumerate() {
                    if i == index {
                        if origin_used {
                            targets.push((Some(i), origin_name.clone()));
                        }
                    } else {
                        targets.push((Some(i), name.clone()));
                    }
                }
            }
            None => {
                for (i, name) in names_before.iter().enumerate() {
                    targets.push((Some(i), name.clone()));
                }
            }
        }
        if let Some((range, doc_text)) =
            crate::change_signature::doc_rewrite(decl.syntax(), &names_before, &targets)
        {
            if range.start() >= slice_range.start() && range.end() <= slice_range.end() {
                replacements.push((range, doc_text));
            }
        }
    }
    // Modifier normalization as replacements in original coordinates, applied together
    // with the body rewrites below so no offset goes stale.
    {
        let abs = |rel: usize| slice_start + TextSize::from(rel as u32);
        let insert_at = decl_insert_at(decl.syntax(), slice_start);
        let spaced = |s: &str| {
            let needs_space = text[..insert_at]
                .chars()
                .last()
                .is_some_and(|c| !c.is_whitespace());
            if needs_space {
                format!(" {s}")
            } else {
                format!("{s} ")
            }
        };
        if method_needs_public {
            match find_keyword(
                decl.syntax(),
                slice_start,
                &[
                    SyntaxKind::PUBLIC_KW,
                    SyntaxKind::PROTECTED_KW,
                    SyntaxKind::PRIVATE_KW,
                ],
            ) {
                // `public` itself needs no edit place beyond the token swap.
                Some((start, end, kind)) if kind != SyntaxKind::PUBLIC_KW => {
                    replacements.push((TextRange::new(abs(start), abs(end)), "public".to_owned()));
                }
                Some(_) => {}
                None => {
                    let inserted = spaced("public");
                    replacements.push((TextRange::empty(abs(insert_at)), inserted));
                }
            }
        }
        let effective_private = definition_flags(db, &Definition::Method(method))
            .contains(Modifiers::PRIVATE)
            && !method_needs_public;
        let has_default =
            find_keyword(decl.syntax(), slice_start, &[SyntaxKind::DEFAULT_KW]).is_some();
        if target_interface && !effective_private && !has_default {
            let inserted = spaced("default");
            replacements.push((TextRange::empty(abs(insert_at)), inserted));
        }
        if !target_interface && has_default {
            if let Some((start, mut end, _)) =
                find_keyword(decl.syntax(), slice_start, &[SyntaxKind::DEFAULT_KW])
            {
                if text.as_bytes().get(end).is_some_and(|b| *b == b' ') {
                    end += 1;
                }
                replacements.push((TextRange::new(abs(start), abs(end)), String::new()));
            }
        }
    }
    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start()));
    for (range, replacement) in replacements {
        let start = rel_offset(slice_start, range.start());
        let end = rel_offset(slice_start, range.end());
        if start <= end && end <= text.len() {
            text.replace_range(start..end, &replacement);
        }
    }
    let own_indent = line_indent(&source.text, decl.syntax().text_range().start());
    remove_decl(&mut builder, db, source.file, &source.text, decl.syntax());
    add_imports_for_nodes(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &[decl.syntax()],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;

    // Rewrite call sites.
    let method_name = method_data.name.to_string();
    // Calls nested inside another call to the same method are left alone (with a warning):
    // rewriting both would overlap.
    let mut call_ranges: Vec<(crate::FileId, TextRange, TextRange)> = Vec::new();
    {
        let mut by_file: FxHashMap<crate::FileId, Vec<(TextRange, TextRange)>> =
            FxHashMap::default();
        for reference in &refs {
            let Some(file) = base_db::source_file(db, reference.file_id) else {
                continue;
            };
            let root = roots
                .entry(reference.file_id)
                .or_insert_with(|| base_db::parse(db, file).syntax_node())
                .clone();
            let node = match root.covering_element(reference.range) {
                syntax::NodeOrToken::Node(node) => node,
                syntax::NodeOrToken::Token(token) => match token.parent() {
                    Some(parent) => parent.clone(),
                    None => continue,
                },
            };
            let Some(name_ref) = ast::NameRef::cast(node) else {
                continue;
            };
            if sema.classify_name_ref(file, &name_ref) != Some(Definition::Method(method)) {
                continue;
            }
            if let Some(call) = name_ref
                .syntax()
                .ancestors()
                .find_map(ast::MethodCall::cast)
            {
                if call
                    .name_ref()
                    .is_some_and(|found| found.syntax().text_range() == reference.range)
                {
                    by_file
                        .entry(reference.file_id)
                        .or_default()
                        .push((reference.range, call.syntax().text_range()));
                }
            }
        }
        for (file_id, ranges) in by_file {
            for (name_range, call_range) in ranges {
                call_ranges.push((file_id, name_range, call_range));
            }
        }
    }
    let is_nested_call = |file_id: crate::FileId, name_range: TextRange| -> bool {
        call_ranges
            .iter()
            .any(|(other_file, other_name, other_call)| {
                *other_file == file_id
                    && *other_name != name_range
                    && other_call.contains_range(name_range)
            })
    };
    let contains_nested_call =
        |file_id: crate::FileId, name_range: TextRange, own_call: Option<TextRange>| -> bool {
            let Some(own_call) = own_call else {
                return false;
            };
            call_ranges.iter().any(|(other_file, other_name, _)| {
                *other_file == file_id
                    && *other_name != name_range
                    && own_call.contains_range(*other_name)
            })
        };
    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let Some(root) = roots.get(&reference.file_id).cloned().or_else(|| {
            let root = base_db::parse(db, file).syntax_node();
            roots.insert(reference.file_id, root.clone());
            Some(root)
        }) else {
            continue;
        };
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node.clone()) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range {
            continue;
        }
        if sema.classify_name_ref(file, &name_ref) != Some(Definition::Method(method)) {
            warnings.push(warning(
                base_db::trs!(
                    "这里对方法的调用无法自动更新",
                    "This call cannot be updated automatically"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        let own_call_range = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
            .filter(|call| {
                call.name_ref()
                    .is_some_and(|found| found.syntax().text_range() == reference.range)
            })
            .map(|call| call.syntax().text_range());
        if is_nested_call(reference.file_id, reference.range)
            || contains_nested_call(reference.file_id, reference.range, own_call_range)
        {
            warnings.push(warning(
                base_db::trs!(
                    "这里对方法的嵌套调用无法自动更新",
                    "This nested call cannot be updated automatically"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        if let Some(call) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
        {
            if !call
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                continue;
            }
            let args: Vec<ast::Expr> = call
                .arg_list()
                .map(|list| list.args().collect())
                .unwrap_or_default();
            let arg_texts: Vec<String> = args
                .iter()
                .map(|arg| arg.syntax().text().to_string().trim().to_owned())
                .collect();
            let receiver = call.receiver();
            let enclosing = sema.enclosing_class(file, &node);
            let nested_in_source = enclosing.is_some_and(|enclosing| {
                enclosing != source.class && is_descendant_of(db, enclosing, source.class)
            });
            let (origin_text, origin_is_this): (String, bool) = match &receiver {
                None => {
                    if nested_in_source {
                        let source_expr =
                            expr_for_class(db, &sema, file, &node, source.class, &mut builder);
                        (format!("{source_expr}.this"), true)
                    } else {
                        ("this".to_owned(), true)
                    }
                }
                Some(ast::Expr::ThisExpr(this_expr)) if this_expr.qualifier().is_none() => {
                    if nested_in_source {
                        let source_expr =
                            expr_for_class(db, &sema, file, &node, source.class, &mut builder);
                        (format!("{source_expr}.this"), true)
                    } else {
                        ("this".to_owned(), true)
                    }
                }
                Some(ast::Expr::SuperExpr(_)) => ("this".to_owned(), true),
                Some(expr) => (expr.syntax().text().to_string().trim().to_owned(), false),
            };
            let rewritten: Option<(String, Vec<String>)> = if let Some(index) = dest_index {
                match args.get(index) {
                    None => None,
                    Some(dest_arg) => {
                        let skip =
                            matches!(dest_arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
                                || (!origin_is_this
                                    && has_side_effects(receiver.as_ref().unwrap().syntax()));
                        if skip {
                            None
                        } else {
                            let mut new_args = arg_texts.clone();
                            new_args.remove(index);
                            if origin_used {
                                new_args.insert(index, origin_text.clone());
                            }
                            Some((receiver_text(dest_arg), new_args))
                        }
                    }
                }
            } else {
                let field_name = destination.name.clone();
                if origin_used && !origin_is_this {
                    if let Some(expr) = receiver.as_ref() {
                        if has_side_effects(expr.syntax()) {
                            None
                        } else {
                            let dest_receiver = format!("{}.{}", receiver_text(expr), field_name);
                            let mut new_args = vec![origin_text.clone()];
                            new_args.extend(arg_texts);
                            Some((dest_receiver, new_args))
                        }
                    } else {
                        None
                    }
                } else {
                    let dest_receiver = match &receiver {
                        None | Some(ast::Expr::ThisExpr(_)) | Some(ast::Expr::SuperExpr(_)) => {
                            if nested_in_source {
                                format!("{origin_text}.{field_name}")
                            } else if enclosing == Some(source.class) {
                                field_name.clone()
                            } else {
                                format!("this.{field_name}")
                            }
                        }
                        Some(expr) => format!("{}.{}", receiver_text(expr), field_name),
                    };
                    let mut new_args = Vec::new();
                    if origin_used {
                        new_args.push(origin_text.clone());
                    }
                    new_args.extend(arg_texts);
                    Some((dest_receiver, new_args))
                }
            };
            let Some((dest_receiver, new_args)) = rewritten else {
                warnings.push(warning(
                    base_db::tr!(
                        "这里对方法的调用无法自动更新",
                        "This call cannot be updated automatically"
                    ),
                    reference.file_id,
                    reference.range,
                ));
                continue;
            };
            let type_args = call
                .type_arg_list()
                .map(|list| list.syntax().text().to_string())
                .unwrap_or_default();
            builder.add(
                db,
                file,
                TextEdit::replace(
                    call.syntax().text_range(),
                    format!(
                        "{dest_receiver}.{type_args}{method_name}({})",
                        new_args.join(", ")
                    ),
                ),
            );
            continue;
        }
        if let Some(method_ref) = name_ref.syntax().ancestors().find_map(ast::MethodRef::cast) {
            let _ = method_ref;
            warnings.push(warning(
                base_db::trs!(
                    "这里的方法引用需要手动更新",
                    "This method reference needs a manual update"
                ),
                reference.file_id,
                reference.range,
            ));
        }
    }
    Ok((builder.finish(), warnings))
}

fn paren_inner(list: &SyntaxNode) -> Option<TextRange> {
    let open = list
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| token.kind() == SyntaxKind::L_PAREN)?;
    let close = list
        .last_token()
        .filter(|token| token.kind() == SyntaxKind::R_PAREN)?;
    (open.text_range().end() <= close.text_range().start())
        .then(|| TextRange::new(open.text_range().end(), close.text_range().start()))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub(crate) fn move_edit(
    db: &dyn Db,
    position: FilePosition,
    choice: &MoveChoice,
) -> Result<MoveEdit, Vec<String>> {
    let movable = movable_at(db, position).ok_or_else(|| {
        fail(base_db::trs!(
            "光标处没有可以移动的元素",
            "There is nothing movable at the caret"
        ))
    })?;
    match choice.kind.as_str() {
        "package" => package_edit(db, &movable, &choice.id),
        "newFile" => type_to_new_file_edit(db, &movable),
        "class" => match &movable {
            Movable::Type(_) => type_to_class_edit(db, &movable, &choice.id),
            Movable::StaticMethod { .. } | Movable::StaticField { .. } => {
                static_member_edit(db, &movable, &choice.id)
            }
            Movable::InstanceMethod { .. } => Err(fail(base_db::trs!(
                "实例方法只能移到字段或形参",
                "An instance method can only move to a field or parameter"
            ))),
        },
        "field" | "parameter" => {
            let destination = MoveDestination {
                kind: choice.kind.clone(),
                id: choice.id.clone(),
                name: choice.id.split(':').nth(1).unwrap_or_default().to_owned(),
                qualified_name: String::new(),
                detail: String::new(),
                current: false,
                target_type: String::new(),
                is_field: choice.kind == "field",
            };
            instance_method_edit(db, &movable, &destination)
        }
        other => Err(fail(base_db::tr!(
            "未知的移动目标类型 `{}`",
            "Unknown move destination kind `{}`",
            other
        ))),
    }
}
