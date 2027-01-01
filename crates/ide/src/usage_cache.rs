//! 查找引用的结果缓存。
//!
//! 编辑器在每个声明上方显示用法个数，每次停下输入都会把可见的声明重新查一遍，而查一次要看
//! 工作区里所有出现过这个名字的文件。方法体里的语句不影响别的文件里的名字指向什么：别的文件只
//! 看得到声明。所以这时只要重新查编辑过的文件，其余沿用上次的结果。
//!
//! Adding, removing or changing a method of a class changes what a name means only in files that
//! name this method: signatures have explicit types, so nothing else carries the change into another
//! file. Then the files that name it are searched too. Whatever Java uses without naming it (the
//! method of a functional interface, elements of annotations, constructors, members of records and
//! enums, [`UNNAMED`]) and every other declaration change searches everything again.
//!
//! Opening or closing a library source keeps the results when other files see the same classes before and
//! after ([`library_classes`]); else everything is searched again.
//!
//! 不做成 salsa 的查询：按（文件，名字）缓存时，每次编辑后要核对的缓存有文件数乘名字数那么多。

use std::{
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, OnceLock},
};

use base_db::{workspace, Db, FileKind, SourceFile, WindowScope};
use hir::{
    ClassData, ClassId, ClassKind, ClassOrigin, Definition, FieldData, ItemTree, MethodData,
    Modifiers, Name, PrimitiveType, Ty, TypeRef, TypeScope,
};
use ide_db::search::{self, Reference};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use syntax::{ast, AstNode, NodeOrToken, SyntaxKind, SyntaxNode, WalkEvent};

/// 缓存里引用总数的上限（每条 16 字节），每个条目另外按 [`ENTRY_COST`] 条计。超过时全部丢掉重来。
const MAX_COST: usize = 200_000;
/// For more library sources opened or closed at once, comparing their classes is not worth it.
pub(crate) const MAX_LIBRARY_FILES: usize = 8;
const ENTRY_COST: usize = 16;
/// 编辑记录超过这么多时全部丢掉重来。
const MAX_EDITS: usize = 256;
/// With more changed methods than this, looking for their names costs more than it saves.
const MAX_NAMES: usize = 8;
/// Once the summaries of edited files hold more methods than this, everything is dropped.
const MAX_METHODS: usize = 100_000;
/// Methods called by for-each and try-with-resources statements.
const UNNAMED: [&str; 2] = ["iterator", "close"];

/// 文本以外的输入变了时，宿主换一个新的（还在用旧快照的查询仍把结果存进旧的那个）。
#[derive(Debug, Default)]
pub(crate) struct UsageCache(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// 查过引用之后改过文本的文件，按先后排列
    edits: Vec<Arc<Edit>>,
    /// Apart for the searches that leave out modules: their results can be shorter
    entries: FxHashMap<(Key, bool, WindowScope), Entry>,
    /// 最近一次保存结果时 `edits` 的长度
    seen: usize,
    /// 编辑过的文件最近一次算出的 [`Outline`] 和当时的文本
    outlines: FxHashMap<SourceFile, (Arc<str>, Arc<Outline>)>,
    /// The last [`search::files_naming`] and the length of `edits` at that time.
    naming: Option<(Vec<Name>, usize, Arc<[SourceFile]>)>,
    cost: usize,
    /// How many methods the outlines made so far hold.
    methods: usize,
}

/// See [`UsageCache::changed_methods`].
type Changed = Option<Vec<Name>>;

#[derive(Debug)]
struct Edit {
    file: SourceFile,
    before: Arc<str>,
    outline: OnceLock<Arc<Outline>>,
    /// Not a changed text: this library source was opened or closed.
    library: Option<Library>,
    /// The last [`UsageCache::changed_methods`] and the text it was for.
    changed: Mutex<Option<(Arc<str>, Changed)>>,
}

/// Adding a method shifts the indices of those after it, so methods are known by their declaration
/// and, when the same one is there several times, by their position among these.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Key {
    Method(ClassId, u64, usize),
    Other(Definition),
}

impl Key {
    fn new(db: &dyn Db, def: &Definition) -> Key {
        if let Definition::Method(method) = def {
            if let Some(class) = hir::class_data(db, method.class) {
                let mut methods = class.methods[..=method.idx as usize].iter();
                if let Some(data) = methods.next_back() {
                    let known = hash(data);
                    let same = methods.filter(|m| {
                        m.name == data.name
                            && m.params.len() == data.params.len()
                            && hash(m) == known
                    });
                    return Key::Method(method.class, known, same.count());
                }
            }
        }
        Key::Other(def.clone())
    }
}

/// Of a declaration, without its place in the file.
fn hash(method: &MethodData) -> u64 {
    let mut hasher = FxHasher::default();
    let decl = None;
    MethodData {
        decl,
        ..method.clone()
    }
    .hash(&mut hasher);
    hasher.finish()
}

/// 别的文件看得到的全部内容。
#[derive(Debug, PartialEq, Eq)]
struct Outline {
    /// Everything but `methods`.
    rest: u64,
    /// In order. Each source method is here twice: as in the item tree and by its tokens.
    methods: Vec<Method>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Method {
    name: Name,
    hash: u64,
    /// It only matters to files that name it.
    needs_name: bool,
}

#[derive(Debug)]
struct Entry {
    references: Arc<[Reference]>,
    /// 结果反映了 `edits` 里前这么多条
    seen: usize,
}

/// A library source that was opened or closed.
#[derive(Debug)]
pub(crate) struct Library {
    file: SourceFile,
    container: Option<u32>,
    /// [`library_classes`] before that.
    before: LibraryClasses,
}

type LibraryClasses = Arc<Vec<(ClassData, Vec<Ty>)>>;

impl Library {
    /// `None` when the results cannot be kept.
    pub(crate) fn new(db: &dyn Db, file: SourceFile, container: Option<u32>) -> Option<Library> {
        let before = library_classes(db, file, container)?;
        Some(Library {
            file,
            container,
            before,
        })
    }
}

/// The classes of the class path that the library source `file` of `container` declares, and the types in
/// their signatures, as other files see them now. `None` when they can mean something else while it is
/// open although this stays the same, or when the class path lacks one of them, such as the private ones
/// in the signatures of a JDK for an older release.
#[salsa::tracked(returns(clone))]
fn library_classes(
    db: &dyn Db,
    file: SourceFile,
    container: Option<u32>,
) -> Option<LibraryClasses> {
    let container = container?;
    // Other files cannot name the classes in bodies: see [`UsageCache::outdated`] for their members
    let tree = hir::item_tree(db, file);
    let named = tree.classes.iter().filter(|c| !in_body(&c.binary_name));
    let classes = named.map(|class| {
        let origin = ClassOrigin::Binary { container };
        let id = hir::class_in_origin(db, &class.binary_name, origin)?;
        let mut data = ClassData::clone(&*hir::class_data(db, id)?);
        if data.fields.iter().any(may_get_constant) {
            return None;
        }
        // Where it is declared, and names of parameters
        data.decl = None;
        for method in &mut data.methods {
            method.decl = None;
            method.params.iter_mut().for_each(|param| param.name = None);
        }
        data.fields.iter_mut().for_each(|field| field.decl = None);
        // The same name can lead to another copy of a class
        let scope = TypeScope::class(db, id);
        let types = signature_types(&data).map(|ty| hir::lower_type_ref(db, &scope, ty));
        let types = types.collect();
        Some((data, types))
    });
    classes.collect::<Option<_>>().map(Arc::new)
}

/// Of a local or anonymous class, or a class in one: `Outer$1Local`, `Outer$1`.
fn in_body(binary_name: &str) -> bool {
    let mut parts = binary_name.split('$').skip(1);
    parts.any(|part| part.starts_with(|c: char| c.is_ascii_digit()))
}

fn signature_types(class: &ClassData) -> impl Iterator<Item = &TypeRef> {
    let methods = class.methods.iter().flat_map(|method| {
        let bounds = method.type_params.iter().flat_map(|param| &param.bounds);
        let params = method.params.iter().map(|param| &param.ty);
        bounds
            .chain(params)
            .chain([&method.ret])
            .chain(&method.throws)
    });
    let bounds = class.type_params.iter().flat_map(|param| &param.bounds);
    let supers = class.superclass.iter().chain(&class.interfaces);
    let fields = class.fields.iter().map(|field| &field.ty);
    let types = bounds.chain(supers).chain(&class.permits);
    types.chain(fields).chain(methods)
}

/// Whether the source may give the field a constant value that the class file does not. Only constants
/// of these types have a part in the type of an expression.
fn may_get_constant(field: &FieldData) -> bool {
    use PrimitiveType::{Byte, Char, Int, Short};

    field.constant.is_none()
        && field.flags.contains(Modifiers::STATIC)
        && field.flags.contains(Modifiers::FINAL)
        && matches!(field.ty, TypeRef::Primitive(Byte | Char | Int | Short))
}

impl UsageCache {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.lock().unwrap().entries.is_empty()
    }

    pub(crate) fn library_file_changed(&self, library: Library) {
        let mut state = self.0.lock().unwrap();
        if state.entries.is_empty() || state.edits.len() >= MAX_EDITS {
            *state = State::default();
            return;
        }
        state.edits.push(Arc::new(Edit {
            file: library.file,
            before: Arc::from(""),
            outline: OnceLock::new(),
            library: Some(library),
            changed: Mutex::default(),
        }));
        // Its classes were read with the texts of now: a later edit of any of them counts
        state.seen = state.edits.len();
    }

    /// Drops what was found in `window`, after its content was replaced (no query still uses the old one).
    pub(crate) fn forget(&self, window: WindowScope) {
        let mut state = self.0.lock().unwrap();
        let State { entries, cost, .. } = &mut *state;
        entries.retain(|(_, _, scope), entry| {
            let keep = *scope != window;
            if !keep {
                *cost -= entry.references.len() + ENTRY_COST;
            }
            keep
        });
    }

    /// 文件的文本换掉之后调用（这时已经没有查询还在用旧的文本）。
    pub(crate) fn edited(&self, file: SourceFile, before: Arc<str>) {
        let mut state = self.0.lock().unwrap();
        if state.entries.is_empty() || state.edits.len() >= MAX_EDITS || state.methods > MAX_METHODS
        {
            *state = State::default();
            return;
        }
        // 上次保存结果之后已经记过这个文件：没有结果是按中间的文本算的
        let unseen = &state.edits[state.seen..];
        if unseen.iter().any(|edit| edit.file == file) {
            return;
        }
        // 算过这份文本就只留摘要，不留整份旧文本
        let known = state
            .outlines
            .get(&file)
            .filter(|(text, _)| Arc::ptr_eq(text, &before))
            .map(|(_, outline)| outline.clone());
        state.edits.push(Arc::new(match known {
            Some(outline) => Edit {
                file,
                before: Arc::from(""),
                outline: outline.into(),
                library: None,
                changed: Mutex::default(),
            },
            None => Edit {
                file,
                before,
                outline: OnceLock::new(),
                library: None,
                changed: Mutex::default(),
            },
        }));
    }

    /// 同 [`search::find_usages`]。
    pub(crate) fn references_with_docs(
        &self,
        db: &dyn Db,
        window: WindowScope,
        def: &Definition,
        by_module: bool,
    ) -> Vec<Reference> {
        if !search::searches_workspace(db, def) {
            return search::find_references_with_docs(db, window, def);
        }
        // Modules are only left out for methods
        let by_module = by_module && matches!(def, Definition::Method(_));
        let key = (Key::new(db, def), by_module, window);
        let (cached, edits, now) = {
            let state = self.0.lock().unwrap();
            let entry = state.entries.get(&key);
            let edits = entry.map_or_else(Vec::new, |entry| state.edits[entry.seen..].to_vec());
            let cached = entry.map(|entry| entry.references.clone());
            (cached, edits, state.edits.len())
        };
        let reusable = cached.and_then(|cached| Some((cached, self.outdated(db, def, &edits)?)));
        let references = match reusable {
            // This result already reflects every edit. Storing it again would
            // copy it a second time and could evict other cached entries.
            Some((cached, _)) if edits.is_empty() => return cached.to_vec(),
            Some((cached, files)) => {
                let ids: FxHashSet<_> = files.iter().map(|file| file.file_id(db)).collect();
                let mut references: Vec<Reference> = cached
                    .iter()
                    .copied()
                    .filter(|reference| !ids.contains(&reference.file_id))
                    .collect();
                references.extend(search::find_usages(
                    db,
                    window,
                    def,
                    Some(&files),
                    by_module,
                ));
                references
            }
            None => search::find_usages(db, window, def, None, by_module),
        };
        self.store(key, &references, now);
        references
    }

    /// Files in which `edits` may have changed what a name means; `None` when it can be any.
    fn outdated(
        &self,
        db: &dyn Db,
        def: &Definition,
        edits: &[Arc<Edit>],
    ) -> Option<Vec<SourceFile>> {
        let mut names = Vec::new();
        for edit in edits {
            match &edit.library {
                Some(library) => {
                    let now = library_classes(db, library.file, library.container)?;
                    if now != library.before {
                        return None;
                    }
                }
                None => names.extend(self.changed_methods(db, edit)?),
            }
        }
        let mut files: Vec<SourceFile> = edits.iter().map(|edit| edit.file).collect();
        if edits.iter().any(|edit| edit.library.is_some()) {
            // The source shows whether a field can be a label, and a class in a body is not compared
            let class = match def {
                Definition::Class(class) => Some(*class),
                _ => def.container_class(),
            };
            let of_library = |class: &ClassId| {
                let origin = hir::class_origin(db, *class);
                matches!(origin, Some(ClassOrigin::Binary { .. }))
            };
            if class.filter(of_library).is_some_and(|class| {
                matches!(def, Definition::Field(_)) || in_body(&class.binary_name(db))
            }) {
                return None;
            }
            // Usages in copies of a library count once, so its open sources are searched together
            let sources = workspace(db).files(db).iter();
            let sources = sources.filter(|(_, e)| matches!(e.kind, FileKind::Library { .. }));
            files.extend(sources.map(|(_, entry)| entry.source));
        }
        names.sort_unstable();
        names.dedup();
        if names.len() > MAX_NAMES || (!names.is_empty() && search::searches_libraries(db, def)) {
            return None;
        }
        if !names.is_empty() {
            files.extend(self.files_naming(db, names).iter());
        }
        Some(files)
    }

    fn files_naming(&self, db: &dyn Db, names: Vec<Name>) -> Arc<[SourceFile]> {
        // A text changed since then belongs to one of the edits: its file is searched anyway.
        let now = {
            let state = self.0.lock().unwrap();
            match &state.naming {
                Some((known, at, files)) if *known == names && *at == state.edits.len() => {
                    return files.clone();
                }
                _ => state.edits.len(),
            }
        };
        let files: Arc<[SourceFile]> = search::files_naming(db, &names).into();
        self.0.lock().unwrap().naming = Some((names, now, files.clone()));
        files
    }

    /// Names of the methods `edit` added, removed or changed; `None` when it changed something that
    /// can matter to files not naming it.
    fn changed_methods(&self, db: &dyn Db, edit: &Edit) -> Changed {
        let text = edit.file.text(db);
        if let Some((known, names)) = &*edit.changed.lock().unwrap() {
            if Arc::ptr_eq(known, text) {
                return names.clone();
            }
        }
        if self.0.lock().unwrap().methods > MAX_METHODS {
            return None;
        }
        let names = self.compare(db, edit);
        *edit.changed.lock().unwrap() = Some((text.clone(), names.clone()));
        names
    }

    fn compare(&self, db: &dyn Db, edit: &Edit) -> Changed {
        let before = edit.outline.get_or_init(|| {
            let cu = ast::CompilationUnit::parse(&edit.before).tree();
            let (tree, _) = hir::lower_source(db, edit.file, &cu);
            let outline = Outline::new(&tree, cu.syntax());
            self.0.lock().unwrap().methods += outline.methods.len();
            Arc::new(outline)
        });
        let text = edit.file.text(db);
        let known = match self.0.lock().unwrap().outlines.get(&edit.file) {
            Some((known, outline)) if Arc::ptr_eq(known, text) => Some(outline.clone()),
            _ => None,
        };
        let after = known.unwrap_or_else(|| {
            let root = base_db::parse(db, edit.file).syntax_node();
            let outline = Outline::new(&hir::item_tree(db, edit.file), &root);
            let mut state = self.0.lock().unwrap();
            let outline = if outline == **before {
                before.clone()
            } else {
                state.methods += outline.methods.len();
                Arc::new(outline)
            };
            let entry = (text.clone(), outline.clone());
            state.outlines.insert(edit.file, entry);
            outline
        });
        if before == &after {
            return Some(Vec::new());
        }
        if before.rest != after.rest {
            return None;
        }
        let mut counts: FxHashMap<&Method, i32> = FxHashMap::default();
        for method in &before.methods {
            *counts.entry(method).or_default() -= 1;
        }
        for method in &after.methods {
            *counts.entry(method).or_default() += 1;
        }
        counts.retain(|_, count| *count != 0);
        if counts.keys().any(|method| !method.needs_name) {
            return None;
        }
        let names: FxHashSet<&Name> = counts.keys().map(|method| &method.name).collect();
        // Which overload a static import or a Javadoc link means can depend on their order
        let others = |outline: &Arc<Outline>| {
            let methods = outline.methods.iter();
            let others = methods.filter(|method| !names.contains(&method.name));
            others.map(|method| method.hash).collect::<Vec<_>>()
        };
        (others(before) == others(&after)).then(|| names.into_iter().cloned().collect())
    }

    fn store(&self, key: (Key, bool, WindowScope), references: &[Reference], seen: usize) {
        let mut state = self.0.lock().unwrap();
        let cost = references.len() + ENTRY_COST;
        // Replacement must be charged only for its new size, not both sizes.
        if let Some(old) = state.entries.remove(&key) {
            state.cost -= old.references.len() + ENTRY_COST;
        }
        // An individual result larger than the cache cannot be retained.
        // Dropping unrelated entries would not make it fit.
        if cost > MAX_COST {
            return;
        }
        if state.cost + cost > MAX_COST {
            state.entries.clear();
            state.cost = 0;
        }
        state.seen = state.seen.max(seen);
        state.cost += cost;
        let entry = Entry {
            references: references.into(),
            seen,
        };
        state.entries.insert(key, entry);
    }
}

impl Outline {
    /// 条目树（别的文件的查询依赖的就是它，包括方法体里的局部类和匿名类），以及不在条目树里的
    /// 字段初始化式（常量的值）。后者按方法、构造器和初始化块的体以外的记号算，体里的类也算。
    fn new(tree: &ItemTree, root: &SyntaxNode) -> Outline {
        let mut tree = tree.clone();
        let mut methods = Vec::new();
        // Declaration indices say where something is in its own file: a method shifts them.
        let mut owners = FxHashMap::default();
        for (place, class) in tree.classes.iter_mut().enumerate() {
            let class = Arc::make_mut(class);
            class.decl = None;
            for field in &mut class.fields {
                field.decl = None;
            }
            let binary_name = &class.binary_name;
            let is_class = class.kind == ClassKind::Class;
            let mut idx = 0;
            class.methods.retain_mut(|method| {
                method.decl = None;
                let mut hasher = FxHasher::default();
                (place, &*method).hash(&mut hasher);
                let hash = hasher.finish();
                owners.insert((binary_name.clone(), idx), hash as u32);
                idx += 1;
                if !method.is_constructor {
                    methods.push(Method {
                        name: method.name.clone(),
                        hash,
                        needs_name: is_class && !UNNAMED.contains(&method.name.as_str()),
                    });
                }
                method.is_constructor
            });
        }
        // Of classes in bodies the order still tells which of them the others can name.
        let places = tree.local_classes.iter();
        let mut places: Vec<_> = places.flat_map(|c| [c.decl, c.scope_end]).collect();
        places.sort_unstable();
        places.dedup();
        let place = |idx| places.partition_point(|other| *other < idx) as u32;
        for class in &mut tree.local_classes {
            let owner = |idx| owners.get(&(class.outer.clone(), idx)).copied();
            class.owner = class.owner.and_then(owner);
            class.decl = place(class.decl);
            class.scope_end = place(class.scope_end);
        }
        let mut rest = FxHasher::default();
        tree.hash(&mut rest);

        // 每层节点里的记号是不是略过
        let mut skipped = vec![false];
        let mut method: Option<(ast::MethodDecl, FxHasher, bool)> = None;
        for event in root.preorder_with_tokens() {
            match event {
                WalkEvent::Enter(NodeOrToken::Node(node)) => {
                    let outer = skipped[skipped.len() - 1];
                    skipped
                        .push(is_body(&node) || (outer && node.kind() != SyntaxKind::CLASS_BODY));
                    if let Some((_, _, needs_name)) = &mut method {
                        // Other annotations can stand for more than the method.
                        *needs_name &= skipped[skipped.len() - 1]
                            || node.kind() != SyntaxKind::ANNOTATION
                            || node.text() == "@Override";
                    } else if let Some(decl) = ast::MethodDecl::cast(node) {
                        method = Some((decl, FxHasher::default(), true));
                    }
                }
                WalkEvent::Leave(NodeOrToken::Node(node)) => {
                    skipped.pop();
                    if let Some((decl, hasher, needs_name)) =
                        method.take_if(|(decl, ..)| *decl.syntax() == node)
                    {
                        let name = decl.name().map(|name| name.text().to_string());
                        methods.push(Method {
                            name: name.unwrap_or_default().into(),
                            hash: hasher.finish(),
                            needs_name,
                        });
                    }
                }
                WalkEvent::Enter(NodeOrToken::Token(token)) => {
                    if !skipped[skipped.len() - 1] && !token.kind().is_trivia() {
                        let hasher = method.as_mut().map_or(&mut rest, |(_, hasher, _)| hasher);
                        token.text().hash(hasher);
                    }
                }
                WalkEvent::Leave(NodeOrToken::Token(_)) => {}
            }
        }
        Outline {
            rest: rest.finish(),
            methods,
        }
    }
}

fn is_body(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::BLOCK
        && node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
            )
        })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base_db::{FileId, FileKind, SourceRootKind, WindowScope};
    use test_fixture::{split_fixture, MINICORE};

    use crate::{references, AnalysisHost, Change, CodeLensKind, FileChange, FilePosition};

    const KIND: FileKind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };

    /// 路径在 `/lib/` 下的是依赖库的源码。
    fn kind(path: &str) -> FileKind {
        if path.starts_with("/lib/") {
            FileKind::Library { container: None }
        } else if let Some(platform) = path.strip_prefix("/jar") {
            let container = platform[..1].parse().ok();
            FileKind::Library { container }
        } else {
            KIND
        }
    }

    const PROJECT: &str = r#"
//- /p/Base.java
package p;
public class Base {
    public static final int LIMIT = 10;
    public int size;
    public int run(int a) {
        int x = a + size;
        return x;
    }
    public void run(String s) {}
}
//- /p/Child.java
package p;
public class Child extends Base {
    int other = LIMIT + 1;
    @Override public int run(int a) {
        return super.run(a) + size;
    }
}
//- /p/User.java
package p;
class User {
    /** {@link Base#run(int)} */
    int use(Base b, Child c) {
        b.size = c.size;
        return b.run(1) + c.run(2) + Base.LIMIT;
    }
}
//- /q/Base.java
package q;
public class Base {
    public int size;
    public int run(int a) { return a; }
}
//- /q/Far.java
package q;
import p.Base;
class Far {
    int far(Base b) { return b.run(b.size); }
}
"#;

    struct Project {
        host: AnalysisHost,
        files: Vec<(String, String)>,
    }

    impl Project {
        fn new() -> Project {
            Project::of(PROJECT)
        }

        fn of(files: &str) -> Project {
            let mut project = Project {
                host: AnalysisHost::new(),
                files: Vec::new(),
            };
            for (path, text) in split_fixture(files)
                .into_iter()
                .chain(split_fixture(MINICORE))
            {
                project.files.push((path, text));
            }
            let all = (0..project.files.len()).collect::<Vec<_>>();
            project.apply(&all);
            project
        }

        fn id(&self, path: &str) -> usize {
            self.files.iter().position(|(p, _)| p == path).unwrap()
        }

        fn apply(&mut self, files: &[usize]) {
            let files = files
                .iter()
                .map(|&i| {
                    let (path, text) = &self.files[i];
                    let change = FileChange::at_path(path, Arc::from(text.as_str()), kind(path));
                    (FileId(i as u32), Some(change))
                })
                .collect();
            self.host.apply_change(Change {
                files,
                ..Change::default()
            });
        }

        fn edit(&mut self, path: &str, from: &str, to: &str) {
            let id = self.id(path);
            let text = &mut self.files[id].1;
            assert!(text.contains(from), "{path}: {from:?}");
            *text = text.replacen(from, to, 1);
            self.apply(&[id]);
        }

        /// 每个标识符处查到的引用和不用缓存时相同。
        fn check(&self, what: &str) {
            let analysis = self.host.analysis(WindowScope::All);
            for (i, (path, text)) in self.files.iter().enumerate() {
                if path.starts_with("/java/") {
                    continue;
                }
                let ident = |c: char| c.is_alphanumeric() || c == '_';
                for (offset, _) in text.match_indices(ident) {
                    if text[..offset].ends_with(ident) {
                        continue;
                    }
                    let position = FilePosition {
                        file_id: FileId(i as u32),
                        offset: (offset as u32).into(),
                    };
                    let cached = analysis.find_all_refs(position, true).unwrap();
                    let fresh = analysis
                        .with_db(|db| {
                            references::find_all_refs(db, crate::WindowScope::All, position, true)
                        })
                        .unwrap();
                    assert_eq!(
                        format!("{cached:?}"),
                        format!("{fresh:?}"),
                        "{what}: {path} {:?}",
                        &text[offset..text.len().min(offset + 20)]
                    );
                }
            }
        }
    }

    #[test]
    fn warm_hits_and_replacements_preserve_other_entries_within_budget() {
        use super::{Key, Reference, UsageCache, ENTRY_COST, MAX_COST};
        use ide_db::search::ReferenceKind;

        let project = Project::new();
        let analysis = project.host.analysis(WindowScope::All);
        analysis
            .with_db(|db| {
                let platform = hir::Platform::of_workspace(db);
                let base =
                    hir::Definition::Class(hir::lookup_class(db, platform, "p/Base").unwrap());
                let child =
                    hir::Definition::Class(hir::lookup_class(db, platform, "p/Child").unwrap());
                let cache = UsageCache::default();
                let reference = Reference {
                    file_id: FileId(0),
                    range: syntax::TextRange::empty(0.into()),
                    kind: ReferenceKind::Read,
                };
                let refs = vec![reference; MAX_COST / 2 - ENTRY_COST - 1];
                cache.store(
                    (Key::Other(base.clone()), false, WindowScope::All),
                    &refs,
                    0,
                );
                cache.store(
                    (Key::Other(child.clone()), false, WindowScope::All),
                    &refs,
                    0,
                );
                let expected_cost = 2 * (refs.len() + ENTRY_COST);
                assert_eq!(
                    cache.references_with_docs(db, WindowScope::All, &base, false),
                    refs
                );
                {
                    let state = cache.0.lock().unwrap();
                    assert_eq!(state.entries.len(), 2, "warm hit must not evict child");
                    assert_eq!(state.cost, expected_cost);
                }
                cache.store(
                    (Key::Other(base.clone()), false, WindowScope::All),
                    &refs[..refs.len() - 1],
                    0,
                );
                let state = cache.0.lock().unwrap();
                assert_eq!(state.entries.len(), 2, "replacement still fits");
                assert_eq!(state.cost, expected_cost - 1);
                assert!(state.entries.contains_key(&(
                    Key::Other(child.clone()),
                    false,
                    WindowScope::All
                )));
            })
            .unwrap();
    }

    #[test]
    fn oversized_results_do_not_discard_other_cached_results() {
        use super::{Key, Reference, UsageCache, ENTRY_COST, MAX_COST};
        use ide_db::search::ReferenceKind;

        let project = Project::new();
        project
            .host
            .analysis(WindowScope::All)
            .with_db(|db| {
                let platform = hir::Platform::of_workspace(db);
                let base =
                    hir::Definition::Class(hir::lookup_class(db, platform, "p/Base").unwrap());
                let child =
                    hir::Definition::Class(hir::lookup_class(db, platform, "p/Child").unwrap());
                let cache = UsageCache::default();
                let reference = Reference {
                    file_id: FileId(0),
                    range: syntax::TextRange::empty(0.into()),
                    kind: ReferenceKind::Read,
                };
                cache.store(
                    (Key::Other(base.clone()), false, WindowScope::All),
                    &[reference],
                    0,
                );
                cache.store(
                    (Key::Other(child.clone()), false, WindowScope::All),
                    &[reference],
                    0,
                );
                let oversized = vec![reference; MAX_COST - ENTRY_COST + 1];
                cache.store(
                    (Key::Other(base.clone()), false, WindowScope::All),
                    &oversized,
                    0,
                );
                {
                    let state = cache.0.lock().unwrap();
                    assert_eq!(state.entries.len(), 1);
                    assert!(state.entries.contains_key(&(
                        Key::Other(child.clone()),
                        false,
                        WindowScope::All
                    )));
                    assert_eq!(state.cost, 1 + ENTRY_COST);
                }
                // A result that fits by itself but not alongside other entries
                // still triggers the original full-cache eviction policy.
                cache.store(
                    (Key::Other(base.clone()), false, WindowScope::All),
                    &oversized[..MAX_COST - ENTRY_COST],
                    0,
                );
                let state = cache.0.lock().unwrap();
                assert_eq!(state.entries.len(), 1);
                assert!(state.entries.contains_key(&(
                    Key::Other(base.clone()),
                    false,
                    WindowScope::All
                )));
                assert_eq!(state.cost, MAX_COST);
            })
            .unwrap();
    }

    #[test]
    fn restricted_reference_search_preserves_full_search_filter_order() {
        let project = Project::of(
            r#"
//- /p/Base.java
package p;
public class Base {
    public int field;
    private int hidden;
    public Base() {}
    public int run(int a) {
        class Local { int field; }
        hidden++;
        return a + field + hidden;
    }
}
//- /p/Z.java
package p;
class Z extends Base {
    /** {@link Base#run(int)} */
    int use() { return run(field) + new Base().field; }
}
//- /p/A.java
package p;
class A { int use(Base b) { return b.run(b.field); } }
//- /lib/p/Library.java
package p;
class Library { int use(Base b) { return b.run(b.field); } }
"#,
        );
        project
            .host
            .analysis(WindowScope::All)
            .with_db(|db| {
                let platform = hir::Platform::of_workspace(db);
                let base = hir::lookup_class(db, platform, "p/Base").unwrap();
                let data = hir::class_data(db, base).unwrap();
                let mut definitions = vec![hir::Definition::Class(base)];
                definitions.extend(data.fields.iter().enumerate().map(|(idx, _)| {
                    hir::Definition::Field(hir::FieldId {
                        class: base,
                        idx: idx as u32,
                    })
                }));
                definitions.extend(data.methods.iter().enumerate().map(|(idx, _)| {
                    hir::Definition::Method(hir::MethodId {
                        class: base,
                        idx: idx as u32,
                    })
                }));
                let source = |path| {
                    base_db::file_entry(db, FileId(project.id(path) as u32))
                        .unwrap()
                        .source
                };
                let base_source = source("/p/Base.java");
                let a = source("/p/A.java");
                let z = source("/p/Z.java");
                let library = source("/lib/p/Library.java");
                for def in definitions {
                    let full =
                        ide_db::search::find_references_with_docs(db, WindowScope::All, &def);
                    for only in [
                        vec![],
                        vec![base_source],
                        vec![z],
                        vec![library],
                        vec![a, z, a],
                        vec![library, a, base_source, z],
                        vec![z, a, base_source],
                    ] {
                        let restricted = ide_db::search::find_usages(
                            db,
                            WindowScope::All,
                            &def,
                            Some(&only),
                            false,
                        );
                        let expected: Vec<_> = full
                            .iter()
                            .copied()
                            .filter(|reference| {
                                only.iter()
                                    .any(|file| file.file_id(db) == reference.file_id)
                            })
                            .collect();
                        assert_eq!(restricted, expected, "{def:?}, {only:?}");
                    }
                }
            })
            .unwrap();
    }

    /// 编辑方法体之后只看编辑过的文件，不再核对别的文件的语法树。
    #[test]
    fn body_edit_searches_only_the_edited_file() {
        let mut project = Project::new();
        let id = project.id("/p/Base.java");
        let position = |project: &Project| FilePosition {
            file_id: FileId(id as u32),
            offset: (project.files[id].1.find("run(int").unwrap() as u32).into(),
        };
        let count = |project: &Project| {
            project
                .host
                .analysis(WindowScope::All)
                .record_query_events(|a| {
                    a.code_lens_count(position(project), CodeLensKind::References)
                        .unwrap()
                })
        };
        assert_eq!(count(&project).0, 5);
        project.edit("/p/Base.java", "int x = a + size;", "int x = run(a - 1);");
        let (found, executed, validated) = count(&project);
        assert_eq!(found, 6);
        // 编辑过的文件换文本时已经解析，别的文件不解析也不核对
        assert_eq!(executed.count("parse"), 0, "{executed:?}");
        assert_eq!(validated.count("parse"), 0, "{validated:?}");
    }

    /// Only one file can use it, so the modules do not matter.
    #[test]
    fn private_method_does_not_look_at_the_modules() {
        let mut project = Project::new();
        project.edit(
            "/p/Base.java",
            "public void run(String s) {}",
            "private void own() { own(); } public void run(String s) {}",
        );
        let position = FilePosition {
            file_id: FileId(project.id("/p/Base.java") as u32),
            offset: (project.files[project.id("/p/Base.java")]
                .1
                .find("own()")
                .unwrap() as u32)
                .into(),
        };
        let (found, executed, _) =
            project
                .host
                .analysis(WindowScope::All)
                .record_query_events(|a| {
                    a.code_lens_count(position, CodeLensKind::References)
                        .unwrap()
                });
        assert_eq!(found, 1);
        assert_eq!(executed.count("modules_using_tracked"), 0, "{executed:?}");
    }

    #[test]
    fn cached_references_equal_a_fresh_search() {
        let mut project = Project::new();
        project.check("initial");
        let edits = [
            ("/p/Base.java", "int x = a + size;", "int x = run(a - 1) + size;"),
            ("/p/User.java", "return b.run(1)", "Runnable r = () -> b.run(3); return b.run(1)"),
            (
                "/p/User.java",
                "return b.run(1)",
                "Base n = new Base() { public int run(int a) { return size; } }; return n.run(1)",
            ),
            (
                "/p/User.java",
                "Base n =",
                "class L extends Child { public int run(int z) { return super.run(z); } } new L().run(1); Base n =",
            ),
            ("/p/Child.java", "return super.run(a) + size;", "return size;"),
            // 从这里开始，方法体以外也变了
            ("/p/Base.java", "public void run(String s) {}", "public int more() { return size; } public void run(String s) {}"),
            ("/p/Base.java", "run(int a)", "run(long a)"),
            ("/p/Base.java", "run(long a)", "run(int a)"),
            ("/p/Child.java", "int other = LIMIT + 1;", "int other = LIMIT + size; int size;"),
            ("/p/Base.java", "LIMIT = 10", "LIMIT = 11"),
            ("/q/Far.java", "import p.Base;", ""),
            ("/q/Far.java", "package q;", "package q; import p.Base;"),
            ("/p/Child.java", " extends Base", ""),
            ("/p/Child.java", "class Child", "class Child extends Base"),
            // 语法不完整，之后又补好
            ("/p/User.java", "b.size = c.size;", "b.size = c.size; {"),
            ("/p/User.java", "b.size = c.size; {", "b.size = c.size;"),
        ];
        for (path, from, to) in edits {
            project.edit(path, from, to);
            project.check(to);
        }
        // 两次查询之间编辑几个文件
        project.edit("/p/Base.java", "return x;", "return x + size;");
        project.edit("/p/Child.java", "return size;", "return size + size;");
        project.edit("/p/Base.java", "return x + size;", "return run(x);");
        project.check("several files");
    }

    /// Method changes that reach files naming the method.
    #[test]
    fn method_edits_reach_the_files_that_name_the_method() {
        let mut project = Project::of(
            r#"
//- /p/Bar.java
package p;
public class Bar { public int n; public Bar bar() { return this; } }
//- /p/Baz.java
package p;
public class Baz { public int n; public Baz bar() { return this; } }
//- /p/Shape.java
package p;
public abstract class Shape { public abstract Bar area(); public Bar twice() { return area(); } }
//- /p/Base.java
package p;
public class Base extends Shape {
    public Bar area() { return null; }
    public Bar get(Object o) { return null; }
    public static Bar make(Object o) { return null; }
    public static <T> T same(T t) { return t; }
    Runnable task = new Runnable() { public void run() { area().bar(); } };
    void local() { class Inner extends Base { Bar deep() { return area(); } } new Inner().deep().bar(); }
}
//- /p/Child.java
package p;
public class Child extends Base { int own; }
//- /p/Box.java
package p;
@lombok.Data @lombok.Builder public class Box {
    private Bar item;
    private boolean active;
    void plain() {}
}
//- /p/Inner.java
package p;
public class Inner { public Bar deep() { return null; } }
//- /p/Outer.java
package p;
public class Outer { @lombok.experimental.Delegate Inner inner; }
//- /q/Use.java
package q;
import p.*;
import static p.Base.make;
import static p.Base.*;
class Use {
    java.util.function.Function<Object, Bar> f = new Child()::get;
    void use(Child c, Box b, Outer o, Shape s) {
        c.get("x").bar(); c.get(null).bar(); c.g\u0065t(3).bar(); make("x").bar(); same(c.get(1)).bar(); s.twice().bar();
        var v = c.get(2);
        v.bar().bar();
        b.getItem().bar(); b.isActive(); b.setActive(true); Box.builder().active(true).build().getItem().bar();
        java.util.function.Function<Box, Bar> h = Box::getItem;
        h.apply(b).bar();
        o.deep().bar();
        java.util.function.Supplier<Bar> g = c::area;
        g.get().bar();
        new Child() { void more() { get("y").bar(); } };
    }
}
"#,
        );
        project.check("initial");
        for (path, from, to) in [
            (
                "/p/Base.java",
                "Runnable task",
                "int unused() { return 1; } Runnable task",
            ),
            // overrides, overloads and hides what the superclass has
            (
                "/p/Child.java",
                "int own;",
                "public Bar area() { return null; } int own;",
            ),
            (
                "/p/Child.java",
                "int own;",
                "public Baz get(String o) { return null; } int own;",
            ),
            (
                "/p/Child.java",
                "int own;",
                "public Bar twice() { return null; } int own;",
            ),
            (
                "/p/Child.java",
                "int own;",
                "public static Baz make(String o) { return null; } int own;",
            ),
            (
                "/p/Base.java",
                "Runnable task",
                "public static Baz make(String o) { return null; } Runnable task",
            ),
            // another result reaches chained calls, var and inferred type arguments
            (
                "/p/Base.java",
                "public Bar get(Object o)",
                "public Baz get(Object o)",
            ),
            (
                "/p/Base.java",
                "public Baz get(Object o)",
                "public Bar get(Object o)",
            ),
            (
                "/p/Base.java",
                "<T> T same(T t) { return t; }",
                "<T> Baz same(T t) { return null; }",
            ),
            ("/p/Shape.java", "public Bar twice()", "public Baz twice()"),
            ("/p/Inner.java", "public Bar deep()", "public Baz deep()"),
            ("/p/Inner.java", "public Baz deep() { return null; }", ""),
            // Lombok generates no accessor next to these
            (
                "/p/Box.java",
                "void plain() {}",
                "void plain() {} public Baz getItem() { return null; }",
            ),
            (
                "/p/Box.java",
                "void plain() {}",
                "void plain() {} public boolean getActive() { return true; }",
            ),
            (
                "/p/Box.java",
                "void plain() {}",
                "void plain() {} public void setActive(int n) {}",
            ),
            (
                "/p/Box.java",
                "void plain() {}",
                "void plain() {} public static Baz builder() { return null; }",
            ),
            (
                "/p/Box.java",
                "public static Baz builder() { return null; }",
                "",
            ),
            (
                "/p/Box.java",
                "public boolean getActive() { return true; }",
                "",
            ),
            ("/p/Box.java", "public Baz getItem() { return null; }", ""),
            // removes, renames, twice the same
            (
                "/p/Child.java",
                "public Baz get(String o) { return null; }",
                "",
            ),
            ("/p/Base.java", "Bar get(Object o)", "Bar got(Object o)"),
            ("/p/Base.java", "Bar got(Object o)", "Bar get(Object o)"),
            (
                "/p/Base.java",
                "public Bar get(Object o)",
                "private Bar get(Object o)",
            ),
            (
                "/p/Child.java",
                "int own;",
                "public Bar area() { return null; } int own;",
            ),
            (
                "/p/Child.java",
                "int own;",
                "Bar b\\u0061r() { return null; } int own;",
            ),
        ] {
            project.edit(path, from, to);
            project.check(to);
        }
        project.edit(
            "/p/Child.java",
            "int own;",
            "public Baz twice(int n) { return null; } int own;",
        );
        project.edit(
            "/q/Use.java",
            "s.twice().bar();",
            "s.twice().bar(); c.twice(1).bar();",
        );
        project.edit(
            "/p/Base.java",
            "void local()",
            "public Bar twice(long n) { return null; } void local()",
        );
        project.check("several files");
    }

    /// Method changes that reach files not naming the method: these use it all the same.
    #[test]
    fn unnamed_methods_reach_other_files() {
        let mut project = Project::of(
            r#"
//- /java/lang/AutoCloseable.java
package java.lang;
public interface AutoCloseable { void close() throws Exception; }
//- /p/Bar.java
package p;
public class Bar { public int n; public Bar bar() { return this; } }
//- /p/Baz.java
package p;
public class Baz { public int n; public Baz bar() { return this; } }
//- /p/Fun.java
package p;
public interface Fun { Bar go(Bar x); }
//- /p/Sub.java
package p;
public interface Sub extends Fun { default int more() { return 1; } }
//- /p/Take.java
package p;
public class Take {
    public static void take(Fun f) {}
    public static Bar pick(Fun f) { return null; }
    public static Baz pick(Runnable f) { return null; }
}
//- /p/Items.java
package p;
public class Items implements Iterable<Bar> { public java.util.Iterator<Bar> iterator() { return null; } }
//- /p/Res.java
package p;
public class Res implements AutoCloseable { public Bar bar() { return null; } public void close() {} }
//- /p/Ann.java
package p;
public @interface Ann { Class<?> value(); int size() default 1; }
//- /p/Rec.java
package p;
public record Rec(Bar one) {}
//- /p/Kind.java
package p;
public enum Kind { ONE; public Bar bar() { return null; } }
//- /p/Box.java
package p;
@lombok.Data public class Box { private Bar item; }
//- /p/Top.java
package p;
public class Top { public Bar bar() { return null; } }
//- /q/Lambda.java
package q;
import p.*;
class Lambda {
    Fun f = x -> x.bar();
    Sub s = (x) -> { return x.bar(); };
    Fun r = Bar::bar;
    void use() { Take.take(x -> x.bar()); Take.pick(x -> x.bar()).bar(); Take.pick(() -> {}).bar(); }
}
//- /q/Loop.java
package q;
import p.*;
class Loop { void all(Items items) { for (var x : items) x.bar(); } }
//- /q/Try.java
package q;
import p.*;
class Try { void all() throws Exception { try (var x = new Res()) { x.bar(); } } }
//- /q/Marked.java
package q;
import p.*;
@Ann(Bar.class) class Marked { @Ann(value = Baz.class, size = 2) int n; }
//- /q/Match.java
package q;
import p.*;
class Match {
    void all(Object o, Kind k, Box b) {
        if (o instanceof Rec(var x)) x.bar();
        Kind.valueOf("ONE").bar();
        b.getItem().bar();
        new Top().bar();
    }
}
//- /q/Low.java
package q;
class Low extends p.Top { Low() { bar(); } }
"#,
        );
        project.check("initial");
        for (path, from, to) in [
            (
                "/p/Fun.java",
                "Bar go(Bar x);",
                "Bar go(Bar x); int second();",
            ),
            ("/p/Fun.java", "int second();", ""),
            ("/p/Fun.java", "Bar go(Bar x);", "Baz go(Baz x);"),
            ("/p/Fun.java", "Baz go(Baz x);", "Bar go(Bar x, int n);"),
            (
                "/p/Fun.java",
                "Bar go(Bar x, int n);",
                "default Bar go(Bar x) { return x; }",
            ),
            (
                "/p/Fun.java",
                "default Bar go(Bar x) { return x; }",
                "Bar went(Bar x);",
            ),
            (
                "/p/Sub.java",
                "default int more() { return 1; }",
                "int more();",
            ),
            (
                "/p/Sub.java",
                "int more();",
                "Bar went(Bar x); Baz went(Baz x);",
            ),
            ("/p/Sub.java", "Bar went(Bar x); Baz went(Baz x);", ""),
            (
                "/p/Items.java",
                "java.util.Iterator<Bar> iterator()",
                "java.util.Iterator<Baz> iterator()",
            ),
            (
                "/p/Items.java",
                "public java.util.Iterator<Baz> iterator() { return null; }",
                "",
            ),
            ("/p/Items.java", "Iterable<Bar>", "Iterable<Baz>"),
            (
                "/p/Items.java",
                "{ ",
                "{ public java.util.Iterator<Baz> iterator() { return null; } ",
            ),
            ("/p/Res.java", "public void close() {}", ""),
            (
                "/p/Res.java",
                "public Bar bar() { return null; }",
                "public Bar bar() { return null; } public void close() {}",
            ),
            ("/p/Ann.java", "Class<?> value();", "Class<?> kind();"),
            ("/p/Ann.java", "Class<?> kind();", "Class<?>[] value();"),
            ("/p/Rec.java", "{}", "{ public Bar one() { return one; } }"),
            ("/p/Rec.java", "Rec(Bar one)", "Rec(Baz one)"),
            ("/p/Rec.java", "{ public Bar one() { return one; } }", "{}"),
            (
                "/p/Kind.java",
                "public Bar bar()",
                "static Kind valueOf(int n) { return ONE; } public Bar bar()",
            ),
            (
                "/p/Kind.java",
                "enum Kind { ONE;",
                "enum Kind { ONE { public Bar bar() { return null; } };",
            ),
            ("/p/Box.java", "private Bar item;", "private Baz item;"),
            ("/p/Box.java", "private Baz item;", "private Baz thing;"),
            (
                "/p/Box.java",
                "private Baz thing;",
                "private Baz thing; private Bar item;",
            ),
            (
                "/p/Box.java",
                "private Bar item;",
                "@lombok.Getter(lombok.AccessLevel.NONE) private Bar item;",
            ),
            (
                "/p/Top.java",
                "public Bar bar()",
                "Top(int n) {} public Bar bar()",
            ),
            (
                "/p/Top.java",
                "public Bar bar()",
                "Top() {} public Bar bar()",
            ),
            (
                "/p/Top.java",
                "public Bar bar()",
                "@Deprecated public Bar bar()",
            ),
        ] {
            project.edit(path, from, to);
            project.check(to);
        }
    }

    #[test]
    fn moved_and_hard_to_find_methods_reach_other_files() {
        let mut project = Project::of(
            r#"
//- /p/Bar.java
package p;
public class Bar { public void bar() {} }
//- /p/Baz.java
package p;
public class Baz { public void bar() {} }
//- /p/Over.java
package p;
public class Over {
    public static void f() {}
    public static void f(int i) {}
    Baz make() { return null; }
}
//- /p/Twice.java
package p;
class Twice { Baz get() { return null; } }
class Twice { Bar get() { return null; } }
//- /p/User.java
package p;
import static p.Over.f;
/** {@link Over#f} */
class User {
    void use(Over o, Twice t) { f(); o\u002emake().bar(); t.get().bar(); }
}
//- /p/Sub.java
package p;
public class Sub extends lib.Open { public static void open() {} public Sub self() { return null; } }
//- /lib/lib/Open.java
package lib;
public class Open {
    public static void open() {}
    public void bar() {}
    void use(p.Sub s) { p.Sub.open(); s.self().bar(); }
}
"#,
        );
        project.check("initial");
        let (first, second) = (
            "public static void f() {}",
            "public static void f(int i) {}",
        );
        for (path, from, to) in [
            (
                "/p/Over.java",
                format!("{first}\n    {second}"),
                format!("{second}\n    {first}"),
            ),
            (
                "/p/Over.java",
                format!("{second}\n    {first}"),
                format!("{first} void helper() {{}}\n    {second}"),
            ),
            ("/p/Over.java", "Baz make".into(), "Bar make".into()),
            (
                "/p/Twice.java",
                "{ Baz get() { return null; } }\nclass Twice { Bar get()".into(),
                "{ Bar get() { return null; } }\nclass Twice { Baz get()".into(),
            ),
            (
                "/p/Twice.java",
                "{ Bar get() { return null; } }\nclass Twice {".into(),
                "{ }\nclass Twice { Bar get() { return null; }".into(),
            ),
            (
                "/p/Sub.java",
                "public static void open() {}".into(),
                String::new(),
            ),
            (
                "/p/Sub.java",
                "public Sub self".into(),
                "public Object self".into(),
            ),
        ] {
            project.edit(path, &from, &to);
            project.check(&to);
        }
    }

    /// Two JDKs, each with its own source of one library. Of a usage at the same place only one counts.
    /// A usage in several open copies of a library source is listed in one of them, whichever is left.
    #[test]
    fn open_copies_of_a_library_take_over() {
        let source =
            "package api;\npublic class Lib { public Lib() {} public void stop() { stop(); } }\n";
        let user =
            "//- /p/User.java\npackage p;\nclass User { void use(api.Lib lib) { lib.stop(); } }\n";
        let files =
            format!("{user}//- /jar0/api/Lib.java\n{source}//- /jar1/api/Lib.java\n{source}");
        let mut project = Project::of(&files);
        let jdk = |version: u32| base_db::JdkInfo {
            home: format!("/jdk-{version}").into(),
            version,
            java_version: version.to_string(),
            src_zip: None,
        };
        let plan = base_db::PlatformPlan {
            jdks: vec![jdk(8)],
            api_releases: vec![None; 2],
            ..Default::default()
        };
        let paths = [(); 2].map(|()| {
            let methods = [INIT, (PUBLIC, "stop", "()V")];
            let lib = class_file("api/Lib", OBJECT, PUBLIC, &[], &methods);
            let library = Classes(Mutex::new(vec![("api/Lib", lib)]));
            classfile::ClassPath::build(vec![
                Arc::new(library) as Arc<dyn classfile::ClassContainer>
            ])
        });
        let paths = base_db::ClassPaths::new(paths.into(), Some(&jdk(21)), plan, Vec::new());
        project.host.apply_change(Change {
            class_paths: Some(Arc::new(paths)),
            ..Change::default()
        });
        let copies = ["/jar0/api/Lib.java", "/jar1/api/Lib.java"].map(|path| project.id(path));
        project.check("both");
        for copy in copies {
            let usages = project.host.usages.clone();
            project.close(&[copy]);
            project.check("one left");
            project.apply(&[copy]);
            project.check("both again");
            assert!(Arc::ptr_eq(&usages, &project.host.usages));
        }
    }

    #[test]
    fn copies_of_a_library_count_once() {
        let mut project = Project::of(
            r#"
//- /p/A.java
package p;
class A { static B make() { return null; } }
//- /p/C.java
package p;
class C { void bar() {} }
//- /jar0/p/B.java
package p;
public class B { public void bar() {} static B self() { return null; } void use() { A.make().bar(); } }
//- /jar1/p/B.java
package p;
public class B { public void bar() {} static B self() { return null; } void use() { B.self().bar(); } }
"#,
        );
        let jdk = |version: u32| base_db::JdkInfo {
            home: format!("/jdk-{version}").into(),
            version,
            java_version: version.to_string(),
            src_zip: None,
        };
        let dir = std::env::temp_dir();
        let library = || -> Arc<dyn classfile::ClassContainer> {
            Arc::new(classfile::DirContainer::new(dir.join("ja-no-classes")))
        };
        let plan = base_db::PlatformPlan {
            jdks: vec![jdk(8)],
            api_releases: vec![None; 2],
            ..Default::default()
        };
        let paths =
            [library(), library()].map(|library| classfile::ClassPath::build(vec![library]));
        let paths = base_db::ClassPaths::new(paths.into(), Some(&jdk(21)), plan, Vec::new());
        project.host.apply_change(Change {
            class_paths: Some(Arc::new(paths)),
            ..Change::default()
        });
        project.check("initial");
        project.edit("/p/A.java", "B make", "C make");
        project.check("one copy left");
        project.edit("/p/A.java", "C make", "B make");
        project.check("both");
    }

    /// Nobody names the new method: other files are not even parsed.
    #[test]
    fn new_method_searches_only_the_files_that_name_it() {
        let mut project = Project::new();
        let id = project.id("/p/Base.java");
        project.edit(
            "/p/Base.java",
            "public void run(String s) {}",
            "public void run(String s) { class L {} } Object o = new Object() { int n; };",
        );
        let count = |project: &Project| {
            let text = &project.files[id].1;
            let position = FilePosition {
                file_id: FileId(id as u32),
                offset: (text.find("run(int").unwrap() as u32).into(),
            };
            let analysis = project.host.analysis(WindowScope::All);
            let (found, executed, validated) = analysis.record_query_events(|a| {
                a.code_lens_count(position, CodeLensKind::References)
                    .unwrap()
            });
            (found, executed.count("parse") + validated.count("parse"))
        };
        assert_eq!(count(&project).0, 5);
        project.edit(
            "/p/Base.java",
            "public int size;",
            "public int size; void more() {}",
        );
        assert_eq!(count(&project), (5, 1));
        // Annotations in a body, and an edit that changed no declaration
        project.edit("/p/Base.java", "int x = a", "@Deprecated int x = a");
        // The edited file was parsed as its text was replaced
        assert_eq!(count(&project), (5, 0));
        {
            let state = project.host.usages.0.lock().unwrap();
            let outlines: Vec<_> = state.edits.iter().filter_map(|e| e.outline.get()).collect();
            let last = outlines[outlines.len() - 1];
            let mut known = state.outlines.values();
            assert!(known.any(|(_, outline)| Arc::ptr_eq(outline, last)));
        }
        project.edit(
            "/q/Far.java",
            "return b.run(b.size);",
            "b.more(); return b.run(b.size);",
        );
        assert_eq!(count(&project).0, 5);
        project.edit("/p/Base.java", "void more() {}", "void more(int n) {}");
        assert_eq!(count(&project), (5, 2));
    }

    #[test]
    fn other_inputs_drop_the_cache() {
        let mut project = Project::new();
        project.check("initial");
        // 新增
        project.files.push((
            "/p/New.java".into(),
            "package p; class New { int n(Base b) { return b.run(b.size); } }".into(),
        ));
        let new = project.files.len() - 1;
        project.apply(&[new]);
        project.check("added");
        // 改名
        project.files[new].0 = "/p/Renamed.java".into();
        project.apply(&[new]);
        project.check("renamed");
        // Another kind
        let (path, text) = project.files[new].clone();
        let library = FileKind::Library { container: None };
        for kind in [library, kind(&path)] {
            let change = FileChange::at_path(&path, Arc::from(text.as_str()), kind);
            project.host.apply_change(Change {
                files: vec![(FileId(new as u32), Some(change))],
                ..Change::default()
            });
            project.check(&format!("{kind:?}"));
        }
        // 删除
        project.host.apply_change(Change {
            files: vec![(FileId(new as u32), None)],
            ..Change::default()
        });
        project.files.pop();
        project.check("removed");
        project.host.apply_change(Change {
            project: Some(Arc::default()),
            ..Change::default()
        });
        project.check("project");
        project.host.apply_change(Change {
            class_paths: Some(Arc::default()),
            ..Change::default()
        });
        project.check("class paths");
    }

    /// 方法体里的类影响别的文件：Lombok 看到名字像注解的类就不确定生成了什么，匿名类占用二进制名。
    #[test]
    fn classes_in_bodies_reach_other_files() {
        let mut project = Project::of(
            r#"
//- /p/A.java
package p;
@lombok.Data public class A {
    final String s;
    @lombok.experimental.Tolerate public A(Object x) { this.s = x.toString(); }
    void run() {}
}
//- /p/D.java
package p;
@lombok.Builder(toBuilder = /* copy */ true) public class D {
    final String s;
    @lombok.experimental.Tolerate public D(Object x) { this.s = x.toString(); }
}
//- /p/E.java
package p;
class E { D d = new D("test"); }
//- /p/P.java
package p;
public class P { public void hit() {} }
//- /p/Scope.java
package p;
class Scope { void run() { class P {} class L extends P {} } }
//- /q/Scope$1L.java
package q;
public class Scope$1L extends p.P {}
//- /p/F.java
package p;
import q.*;
class F { void use(Scope$1L o, Try$1$L t) { o.hit(); t.getX().hit(); } }
//- /p/Try.java
package p;
class Try {
    void run() throws Exception {
        try (new Object() { final AutoCloseable f = () -> {}; @lombok.Getter class L { X x; } }.f) {}
    }
}
//- /q/Try$1$L.java
package q;
public class Try$1$L { public p.P getX() { return new p.P(); } }
//- /p/B.java
package p;
class B { A b = new A("test"); }
//- /p/Outer.java
package p;
class Outer { void run() { new Object() {}; } }
//- /p/C.java
package p;
import q.*;
class C { void use(Outer$1 o) { o.hit(); } }
//- /q/Outer$1.java
package q;
public class Outer$1 extends X {}
//- /q/X.java
package q;
public class X { public void hit() {} }
"#,
        );
        project.check("initial");
        for (path, from, to) in [
            ("/p/A.java", "run() {}", "run() { class Helper {} }"),
            ("/p/A.java", "class Helper {}", ""),
            ("/p/Outer.java", "new Object() {};", ""),
            (
                "/p/Outer.java",
                "run() { ",
                "run() { new java.util.ArrayList<String>() {}; ",
            ),
            ("/p/Outer.java", "<String>", "<>"),
            ("/p/D.java", "/* copy */ ", ""),
            ("/p/Scope.java", "class P {}", "{ class P {} }"),
            ("/p/Try.java", "try (new", "try (AutoCloseable c = new"),
        ] {
            project.edit(path, from, to);
            project.check(to);
        }
    }

    #[test]
    fn library_source_edits_drop_the_cache() {
        let mut project = Project::of(
            r#"
//- /lib/p/A.java
package p;
class A { void run() { class L extends P { public void hit() {} } } }
//- /lib/p/B.java
package p;
class B { void use(P p) { p.hit(); } }
//- /lib/p/P.java
package p;
public class P { public void hit() {} }
//- /lib/p/Q.java
package p;
public class Q { public void hit() {} }
"#,
        );
        project.check("initial");
        project.edit("/lib/p/A.java", "extends P", "extends Q");
        project.check("other superclass");
        // 有几份副本时引用在它们之间去重，所以整个丢掉
        let before = project.host.usages.clone();
        project.edit("/lib/p/B.java", "p.hit();", "p.hit(); p.hit();");
        assert!(!Arc::ptr_eq(&before, &project.host.usages));
        project.check("statement");
    }

    /// A class file with these methods and constants of type int, given by access, name and descriptor.
    fn class_file(
        name: &str,
        super_name: &str,
        class_access: u16,
        fields: &[(u16, &str, &str)],
        methods: &[(u16, &str, &str)],
    ) -> Vec<u8> {
        let short = |out: &mut Vec<u8>, value: usize| out.extend((value as u16).to_be_bytes());
        let utf8 = |out: &mut Vec<u8>, text: &str| {
            out.push(1);
            short(out, text.len());
            out.extend(text.as_bytes());
        };
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        short(&mut out, 5 + 2 * (fields.len() + methods.len()));
        utf8(&mut out, name); // 1
        out.extend([7, 0, 1]); // 2
        utf8(&mut out, super_name); // 3
        out.extend([7, 0, 3]); // 4
        for (_, name, descriptor) in fields.iter().chain(methods) {
            utf8(&mut out, name);
            utf8(&mut out, descriptor);
        }
        for value in [class_access, 2, 4, 0] {
            out.extend(value.to_be_bytes());
        }
        let mut constant = 5;
        for members in [fields, methods] {
            short(&mut out, members.len());
            for (access, _, _) in members {
                for value in [*access as usize, constant, constant + 1, 0] {
                    short(&mut out, value);
                }
                constant += 2;
            }
        }
        short(&mut out, 0);
        out
    }

    #[derive(Debug)]
    struct Classes(Mutex<Vec<(&'static str, Vec<u8>)>>);

    impl classfile::ClassContainer for Classes {
        fn display_name(&self) -> String {
            "lib.jar".to_owned()
        }
        fn path(&self) -> &std::path::Path {
            std::path::Path::new("/none/lib.jar")
        }
        fn class_names(&self) -> Vec<String> {
            let classes = self.0.lock().unwrap();
            let names = classes.iter().map(|(name, _)| (*name).to_owned());
            names.collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            let classes = self.0.lock().unwrap();
            let class = classes.iter().find(|(name, _)| *name == binary_name);
            class.map(|(_, bytes)| bytes.clone())
        }
    }

    const PUBLIC: u16 = classfile::access::PUBLIC;
    const OBJECT: &str = "java/lang/Object";
    const INIT: (u16, &str, &str) = (PUBLIC, "<init>", "()V");

    impl Project {
        /// `classes` on the class path, those of package `p` in a jar of their own, and the library
        /// sources closed.
        fn with_library(files: &str, classes: Vec<(&'static str, Vec<u8>)>) -> Project {
            let (own, library) = classes
                .into_iter()
                .partition(|(name, _)| name.starts_with("p/"));
            let jar = |classes| Arc::new(Classes(Mutex::new(classes)));
            Project::with_jars(files, [jar(library), jar(own)])
        }

        fn with_jars<const N: usize>(files: &str, jars: [Arc<Classes>; N]) -> Project {
            let mut project = Project::of(files);
            let jars = jars.map(|jar| jar as Arc<dyn classfile::ClassContainer>);
            let class_path = classfile::ClassPath::build(jars.into());
            project.host.apply_change(Change {
                class_paths: Some(Arc::new(base_db::ClassPaths::single(class_path))),
                ..Change::default()
            });
            let library = project.library_files();
            project.close(&library);
            project
        }

        fn library_files(&self) -> Vec<usize> {
            let files = 0..self.files.len();
            files
                .filter(|&file| self.files[file].0.starts_with("/jar0/"))
                .collect()
        }

        fn close(&mut self, files: &[usize]) {
            let files = files.iter().map(|&file| (FileId(file as u32), None));
            self.host.apply_change(Change {
                files: files.collect(),
                ..Change::default()
            });
        }

        /// The usages in the workspace of every identifier of the workspace, from the cache.
        fn usages(&self) -> Vec<String> {
            let analysis = self.host.analysis(WindowScope::All);
            let ident = |c: char| c.is_alphanumeric() || c == '_';
            let mut found = Vec::new();
            for (file, (path, text)) in self.files.iter().enumerate() {
                if !path.starts_with("/p/") {
                    continue;
                }
                for (offset, _) in text.match_indices(ident) {
                    if text[..offset].ends_with(ident) {
                        continue;
                    }
                    let position = FilePosition {
                        file_id: FileId(file as u32),
                        offset: (offset as u32).into(),
                    };
                    let usages = analysis.find_all_refs(position, true).unwrap();
                    let in_workspace =
                        |file: FileId| self.files[file.0 as usize].0.starts_with("/p/");
                    let usages = usages.into_iter().flatten();
                    let usages: Vec<_> = usages.filter(|u| in_workspace(u.file_id)).collect();
                    let word = &text[offset..text.len().min(offset + 12)];
                    found.push(format!("{path} {word:?} {usages:?}"));
                }
            }
            found
        }
    }

    /// What the source of a library class declares and its class file does not changes what names mean
    /// in the workspace while the source is open, in files that name it and in others.
    #[test]
    fn declarations_only_in_a_library_source_reach_the_workspace() {
        use classfile::access::{ABSTRACT, FINAL, INTERFACE, STATIC};

        let lib = |methods: &[_]| {
            (
                "api/Lib",
                class_file("api/Lib", OBJECT, PUBLIC, &[], methods),
            )
        };
        let cases = [
            (
                "a nested class, through a signature",
                vec![lib(&[INIT])],
                r#"
//- /p/Entry.java
package p;
public class Entry { public void hit() {} }
//- /p/Sub.java
package p;
public class Sub extends api.Lib { public Entry entry() { return null; } }
//- /p/User.java
package p;
class User { void use(Sub sub) { sub.entry().hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public static class Entry { public void hit() {} } }
"#,
            ),
            (
                "a method that is not public",
                vec![lib(&[INIT, (PUBLIC, "put", "(Ljava/lang/Object;)V")])],
                r#"
//- /p/Sub.java
package p;
public class Sub extends api.Lib { void put(String s) {} void use(Sub sub) { sub.put(""); sub.add(1); } }
//- /p/Other.java
package p;
class Other extends Sub { void add(int n) {} void more(api.Lib lib) { lib.add(1); add(1); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public void put(Object o) {} void add(int n) {} }
"#,
            ),
            (
                "a constructor",
                vec![lib(&[(PUBLIC, "<init>", "(Ljava/lang/Object;)V")])],
                r#"
//- /p/Sub.java
package p;
class Sub extends api.Lib {
    Sub() { super(text(1)); }
    Sub(int n) {}
    static String text(int n) { return ""; }
}
//- /p/Deep.java
package p;
class Deep extends Sub { Deep() { super(1); } }
//- /p/Plain.java
package p;
class Plain extends Sub {}
//- /p/Anonymous.java
package p;
class Anonymous { Object made = new api.Lib(Sub.text(2)) {}; Object other = new api.Lib() {}; }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib(Object o) {} Lib() {} Lib(String s) {} }
"#,
            ),
            (
                "a superclass missing on the class path",
                vec![(
                    "api/Lib",
                    class_file("api/Lib", "api/Missing", PUBLIC, &[], &[INIT]),
                )],
                r#"
//- /p/Sub.java
package p;
public class Sub extends api.Lib {}
//- /p/Target.java
package p;
public class Target { void take(Object o) {} void take(int n) {} }
//- /p/User.java
package p;
class User { void use(Target target, Sub sub) { target.take(sub.count()); } }
//- /jar0/api/Missing.java
package api;
public class Missing { public Missing() {} public int count() { return 1; } }
"#,
            ),
            (
                "an abstract method",
                vec![(
                    "api/Lib",
                    class_file(
                        "api/Lib",
                        OBJECT,
                        PUBLIC | INTERFACE | ABSTRACT,
                        &[],
                        &[(PUBLIC | ABSTRACT, "run", "(Lp/Target;)V")],
                    ),
                )],
                r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User { api.Lib lib = target -> target.hit(); }
//- /jar0/api/Lib.java
package api;
public interface Lib { void run(p.Target target); void stop(); }
"#,
            ),
            (
                "the value of a constant, through another constant",
                vec![(
                    "api/Lib",
                    class_file(
                        "api/Lib",
                        OBJECT,
                        PUBLIC,
                        &[(PUBLIC | STATIC | FINAL, "LIMIT", "I")],
                        &[INIT],
                    ),
                )],
                r#"
//- /p/Own.java
package p;
public class Own extends api.Lib { static final int OWN = LIMIT; }
//- /p/User.java
package p;
class User {
    void take(char c) {}
    void take(int n) {}
    void use(boolean b) { take(b ? 'a' : Own.OWN); }
}
//- /jar0/api/Lib.java
package api;
public class Lib { public static final int LIMIT = 1; public Lib() {} }
"#,
            ),
            (
                "a constant, through another constant",
                vec![lib(&[INIT])],
                r#"
//- /p/Own.java
package p;
public class Own extends api.Lib { static final int OWN = LIMIT; }
//- /p/User.java
package p;
class User {
    void take(char c) {}
    void take(int n) {}
    void use(boolean b) { take(b ? 'a' : Own.OWN); }
}
//- /jar0/api/Lib.java
package api;
public class Lib { static final int LIMIT = 1; public Lib() {} }
"#,
            ),
            (
                "a default method for a function that has none",
                vec![
                    (
                        "api/Parent",
                        class_file(
                            "api/Parent",
                            OBJECT,
                            PUBLIC | INTERFACE | ABSTRACT,
                            &[],
                            &[(PUBLIC | ABSTRACT, "run", "(Lp/Target;)V")],
                        ),
                    ),
                    lib(&[INIT]),
                ],
                r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User { api.Parent parent = target -> target.hit(); }
//- /jar0/api/Parent.java
package api;
public interface Parent { default void run(p.Target target) {} void stop(); }
"#,
            ),
            (
                "a field that is synthetic in the class file",
                vec![(
                    "api/Lib",
                    class_file(
                        "api/Lib",
                        OBJECT,
                        PUBLIC,
                        &[(PUBLIC | classfile::access::SYNTHETIC, "state", "Lp/Target;")],
                        &[INIT],
                    ),
                )],
                r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User { void use(api.Lib lib) { lib.state.hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public p.Target state; }
"#,
            ),
            (
                "a class of the workspace that the library has too",
                vec![
                    lib(&[INIT, (PUBLIC, "make", "()Lp/Target;")]),
                    (
                        "p/Target",
                        class_file(
                            "p/Target",
                            OBJECT,
                            PUBLIC,
                            &[],
                            &[INIT, (PUBLIC, "hit", "()V")],
                        ),
                    ),
                ],
                r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User { void use(api.Lib lib) { lib.make().hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public p.Target make() { return null; } }
"#,
            ),
            (
                "members and types that differ",
                vec![lib(&[
                    INIT,
                    (PUBLIC, "gone", "()V"),
                    (PUBLIC, "take", "(I)V"),
                    (PUBLIC, "make", "()Lp/Target;"),
                ])],
                r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User extends api.Lib { void use() { gone(); take(1); take(""); make().hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public void take(String s) {} public String make() { return null; } }
"#,
            ),
        ];
        let mut unchanged = Vec::new();
        for (what, classes, files) in cases {
            let mut project = Project::with_library(files, classes);
            let library = project.library_files();
            let closed = project.usages();
            project.check(what);
            project.apply(&library);
            if project.usages() == closed {
                unchanged.push(what);
            }
            project.check(&format!("{what}, open"));
            project.close(&library);
            assert_eq!(project.usages(), closed, "{what}, closed again");
            project.check(&format!("{what}, closed again"));
        }
        // What the class file declares wins, whatever the source says
        assert_eq!(unchanged, ["members and types that differ"]);
    }

    /// Two sources of one class with different texts, such as a stub and the downloaded source: which
    /// of them counts changes when one is closed.
    #[test]
    fn another_open_source_of_a_class_takes_over() {
        let mut project = Project::with_library(
            r#"
//- /p/Target.java
package p;
public class Target { void take(Object o) {} void take(int n) {} }
//- /p/First.java
package p;
class First { void use(Target target, api.Lib lib) { target.take(lib.first()); } }
//- /p/Second.java
package p;
class Second { void use(Target target, api.Lib lib) { target.take(lib.second()); } }
//- /jar0/a/Lib.java
package api;
public class Lib { public Lib() {} public int first() { return 1; } }
//- /jar0/b/Other.java
package api;
public class Other {}
class Lib { public Lib() {} public int second() { return 1; } }
"#,
            vec![
                (
                    "api/Lib",
                    class_file("api/Lib", OBJECT, PUBLIC, &[], &[INIT]),
                ),
                (
                    "api/Other",
                    class_file("api/Other", OBJECT, PUBLIC, &[], &[INIT]),
                ),
            ],
        );
        let library = project.library_files();
        project.check("closed");
        for (one, other) in [(0, 1), (1, 0)] {
            project.apply(&library[one..=one]);
            project.check("one open");
            project.apply(&library[other..=other]);
            project.check("both open");
            project.close(&library[one..=one]);
            project.check("the other left");
            project.close(&library[other..=other]);
            project.check("closed again");
        }
    }

    /// Looking at a library source and coming back checks the source, and no file of the workspace.
    #[test]
    fn opening_a_library_source_keeps_the_usages_in_the_workspace() {
        let mut project = Project::with_library(
            r#"
//- /p/Base.java
package p;
public class Base extends api.Lib { public void run() {} }
//- /p/User.java
package p;
class User { void use(Base base) { base.run(); base.stop(1); } }
//- /p/Names.java
package p;
class Names { void use(Base base) { base.run(); base.hidden(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public void stop(int times) { new p.Base().run(); } }
//- /jar0/api/More.java
package api;
public class More { public More() {} void hidden() { new p.Base().run(); } }
"#,
            vec![
                (
                    "api/Lib",
                    class_file(
                        "api/Lib",
                        OBJECT,
                        PUBLIC,
                        &[],
                        &[INIT, (PUBLIC, "stop", "(I)V")],
                    ),
                ),
                (
                    "api/More",
                    class_file("api/More", OBJECT, PUBLIC, &[], &[INIT]),
                ),
            ],
        );
        let count = |project: &Project, path: &str, name: &str| {
            let file = project.id(path);
            let position = FilePosition {
                file_id: FileId(file as u32),
                offset: (project.files[file].1.find(name).unwrap() as u32).into(),
            };
            let analysis = project.host.analysis(WindowScope::All);
            let (found, executed, validated) = analysis.record_query_events(|a| {
                a.code_lens_count(position, CodeLensKind::References)
                    .unwrap()
            });
            // A result that is still valid is not computed again, but checked
            (found, executed.count("parse") + validated.count("parse"))
        };
        let run = |project: &Project| count(project, "/p/Base.java", "run()");
        let all = run(&project);
        assert_eq!(all.0, 2);
        assert!(all.1 >= 3, "{all:?}");
        let [lib, more] = project.library_files()[..] else {
            unreachable!()
        };
        project.apply(&[lib]);
        assert_eq!(run(&project), (2, 1), "opened");
        project.close(&[lib]);
        assert_eq!(run(&project), (2, 1), "closed");
        // Everything again: the class file lacks a method
        project.apply(&[more]);
        assert_eq!(run(&project), (2, 4), "opened with another method");
        project.close(&[more]);
        assert_eq!(run(&project), (2, 4), "closed with another method");
        project.check("closed");
    }

    /// Opening the source reads the class file again, which can have changed in a directory of classes.
    #[test]
    fn class_file_compiled_again_since_the_search() {
        let make = |ty: &str| {
            let methods = [INIT, (PUBLIC, "make", ty)];
            let bytes = class_file("api/Lib", OBJECT, PUBLIC, &[], &methods);
            vec![("api/Lib", bytes)]
        };
        let library = Arc::new(Classes(Mutex::new(make("()Ljava/lang/Object;"))));
        let mut project = Project::with_jars(
            r#"
//- /p/Target.java
package p;
public class Target { public void hit() {} }
//- /p/User.java
package p;
class User { void use(api.Lib lib) { lib.make().hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public Object make() { return null; } }
"#,
            [library.clone()],
        );
        project.check("closed");
        *library.0.lock().unwrap() = make("()Lp/Target;");
        let files = project.library_files();
        project.apply(&files);
        project.check("open");
    }

    /// With nothing to keep, the classes of the source are not read.
    #[test]
    fn empty_cache_is_replaced_when_a_library_source_closes() {
        let mut project = Project::with_library(
            "//- /jar0/api/Lib.java\npackage api;\npublic class Lib { public Lib() {} }\n",
            vec![(
                "api/Lib",
                class_file("api/Lib", OBJECT, PUBLIC, &[], &[INIT]),
            )],
        );
        let library = project.library_files();
        project.apply(&library);
        let searched = project.host.usages.clone();
        project.close(&library);
        assert!(!Arc::ptr_eq(&searched, &project.host.usages));
    }

    /// Each window sees its own usages only, whichever window opened or closed a library source.
    #[test]
    fn windows_keep_their_usages_when_a_library_source_opens() {
        use base_db::{WindowFiles, WindowProject};

        let mut project = Project::with_library(
            r#"
//- /p/one/A.java
package p.one;
class A { void use(api.Lib lib) { lib.stop(); } }
//- /p/two/B.java
package p.two;
class B { void use(api.Lib lib) { lib.stop(); lib.stop(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public void stop() {} }
"#,
            vec![(
                "api/Lib",
                class_file(
                    "api/Lib",
                    OBJECT,
                    PUBLIC,
                    &[],
                    &[INIT, (PUBLIC, "stop", "()V")],
                ),
            )],
        );
        let window = |id, root: &str| {
            let files = WindowFiles {
                roots: vec![root.into()],
                ..WindowFiles::default()
            };
            let project = WindowProject {
                libraries: [0].into_iter().collect(),
                ..WindowProject::default()
            };
            (id, Arc::new(project), files)
        };
        let windows = vec![window(1, "/p/one"), window(2, "/p/two")];
        project.host.set_windows(windows);
        let check = |project: &Project, what: &str| {
            for (window, path, usages) in [(1, "/p/one/A.java", 1), (2, "/p/two/B.java", 2)] {
                let file = project.id(path);
                let position = FilePosition {
                    file_id: FileId(file as u32),
                    offset: (project.files[file].1.find("stop").unwrap() as u32).into(),
                };
                let analysis = project.host.analysis(project.host.window_scope(window));
                let found = analysis.find_all_refs(position, false).unwrap().unwrap();
                let files: Vec<_> = found.iter().map(|usage| usage.file_id).collect();
                assert_eq!(
                    files,
                    vec![position.file_id; usages],
                    "{what}, window {window}"
                );
            }
        };
        let library = project.library_files();
        check(&project, "closed");
        project.apply(&library);
        check(&project, "open");
        project.close(&library);
        check(&project, "closed again");
    }

    /// A preview of a library source, and a rename that is undone, with no search between them that
    /// stored a result.
    const CHAIN: &str = r#"
//- /p/Foo.java
package p;
public class Foo { public void hit() {} }
//- /p/User.java
package p;
class User { void use(api.Lib lib) { lib.make().hit(); } }
//- /jar0/a/Lib.java
package api;
public class Lib { public Lib() {} public p.Foo make() { return null; } }
//- /jar0/b/Copy.java
package api;
public class Copy { public Copy() {} }
class Lib { public Lib() {} public p.Foo make() { return null; } }
//- /jar0/c/More.java
package api;
public class More { public More() {} public Lib lib() { return null; } }
"#;

    fn chain() -> Project {
        let lib = [INIT, (PUBLIC, "make", "()Lp/Foo;")];
        let more = [INIT, (PUBLIC, "lib", "()Lapi/Lib;")];
        let foo = [INIT, (PUBLIC, "hit", "()V")];
        Project::with_library(
            CHAIN,
            vec![
                ("api/Lib", class_file("api/Lib", OBJECT, PUBLIC, &[], &lib)),
                (
                    "api/Copy",
                    class_file("api/Copy", OBJECT, PUBLIC, &[], &[INIT]),
                ),
                (
                    "api/More",
                    class_file("api/More", OBJECT, PUBLIC, &[], &more),
                ),
                ("p/Foo", class_file("p/Foo", OBJECT, PUBLIC, &[], &foo)),
            ],
        )
    }

    #[test]
    fn edit_undone_after_a_library_source_closes() {
        let mut project = chain();
        let lib = project.library_files()[0];
        project.apply(&[lib]);
        project.check("open");
        project.edit("/p/Foo.java", "class Foo", "class Fox");
        project.close(&[lib]);
        project.edit("/p/Foo.java", "class Fox", "class Foo");
        project.check("closed");
    }

    #[test]
    fn any_order_of_library_sources_edits_and_searches() {
        for seed in 0..40u64 {
            let mut project = chain();
            let library = project.library_files();
            let mut open = [false; 3];
            let mut renamed = false;
            let mut random = seed;
            let mut steps = Vec::new();
            for _ in 0..12 {
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let step = (random >> 33) % 6;
                steps.push(step);
                match step {
                    0..=2 => {
                        let which = step as usize;
                        open[which] = !open[which];
                        if open[which] {
                            project.apply(&[library[which]]);
                        } else {
                            project.close(&[library[which]]);
                        }
                    }
                    3 | 4 => {
                        let (from, to) = [("class Foo", "class Fox"), ("class Fox", "class Foo")]
                            [usize::from(renamed)];
                        project.edit("/p/Foo.java", from, to);
                        renamed = !renamed;
                    }
                    _ => drop(project.usages()),
                }
            }
            project.check(&format!("{steps:?}"));
        }
    }

    /// The class an anonymous class of a library extends can change in a directory of classes.
    #[test]
    fn anonymous_library_class_compiled_again() {
        let classes = |parent: &str| {
            let hit = [INIT, (PUBLIC, "hit", "()V")];
            let make = [INIT, (PUBLIC, "make", "()Ljava/lang/Object;")];
            vec![
                ("api/A", class_file("api/A", OBJECT, PUBLIC, &[], &hit)),
                ("api/B", class_file("api/B", OBJECT, PUBLIC, &[], &hit)),
                ("api/Lib", class_file("api/Lib", OBJECT, PUBLIC, &[], &make)),
                ("api/Lib$1", class_file("api/Lib$1", parent, 0, &[], &hit)),
            ]
        };
        let library = Arc::new(Classes(Mutex::new(classes("api/A"))));
        let mut project = Project::with_jars(
            r#"
//- /p/User.java
package p;
class User { void use(api.A a, api.B b) { a.hit(); b.hit(); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} public Object make() { return new A() { public void hit() {} }; } }
"#,
            [library.clone()],
        );
        let files = project.library_files();
        project.apply(&files);
        project.check("open");
        project.close(&files);
        *library.0.lock().unwrap() = classes("api/B");
        project.apply(&files);
        project.check("open again");
    }

    /// A label that cannot be a constant is no usage of the field, and only the source shows that.
    #[test]
    fn labels_depend_on_the_initializer_of_a_library_field() {
        use classfile::access::{FINAL, STATIC};

        let fields = [
            (PUBLIC | STATIC | FINAL, "READY", "Ljava/lang/String;"),
            (PUBLIC | STATIC, "ready", "I"),
        ];
        let mut project = Project::with_library(
            r#"
//- /p/User.java
package p;
import static api.Lib.READY;
import static api.Lib.ready;
class User {
    void use(Unknown unknown) {
        switch (unknown.text()) { case READY: break; }
        switch (unknown.number()) { case ready: break; }
    }
}
//- /jar0/api/Lib.java
package api;
public class Lib {
    public Lib() {}
    public static final String READY = Config.PREFIX + "_READY";
    public static int ready = 0;
}
"#,
            vec![(
                "api/Lib",
                class_file("api/Lib", OBJECT, PUBLIC, &fields, &[INIT]),
            )],
        );
        let library = project.library_files();
        project.check("closed");
        project.apply(&library);
        project.check("open");
        project.close(&library);
        project.check("closed again");
    }

    /// Comparing the classes of many library sources costs more than the results they would keep.
    #[test]
    fn many_library_sources_drop_the_cache() {
        const NAMES: [&str; 9] = [
            "api/L0", "api/L1", "api/L2", "api/L3", "api/L4", "api/L5", "api/L6", "api/L7",
            "api/L8",
        ];
        let sources = NAMES.map(|name| {
            let simple = &name["api/".len()..];
            format!("//- /jar0/{name}.java\npackage api;\npublic class {simple} {{ public {simple}() {{}} }}\n")
        });
        let files = "//- /p/User.java\npackage p;\nclass User { api.L0 l; }\n".to_owned();
        let mut project = Project::with_library(
            &(files + &sources.concat()),
            NAMES
                .map(|name| (name, class_file(name, OBJECT, PUBLIC, &[], &[INIT])))
                .into(),
        );
        let library = project.library_files();
        for (count, kept) in [(8, true), (9, false)] {
            project.check("closed");
            let usages = project.host.usages.clone();
            project.apply(&library[..count]);
            assert_eq!(Arc::ptr_eq(&usages, &project.host.usages), kept, "{count}");
            project.close(&library[..count]);
        }
    }

    /// One change that opens or closes a library source and edits the workspace.
    #[test]
    fn library_sources_and_edits_in_one_change() {
        let mut project = Project::with_library(
            r#"
//- /p/Sub.java
package p;
public class Sub extends api.Lib { public void own(int n) {} }
//- /p/User.java
package p;
class User { void use(Sub sub) { sub.hidden(1); sub.own(1); } }
//- /p/Extra.java
package p;
class Extra extends Sub { void hidden(int n) {} void use() { hidden(1); own(1); added(1); } }
//- /jar0/api/Lib.java
package api;
public class Lib { public Lib() {} void hidden(int n) {} public static class Entry {} }
"#,
            vec![(
                "api/Lib",
                class_file("api/Lib", OBJECT, PUBLIC, &[], &[INIT]),
            )],
        );
        project.check("closed");
        let sub = project.id("/p/Sub.java");
        let user = project.id("/p/User.java");
        let lib = project.id("/jar0/api/Lib.java");
        let sources = [
            "public void own(int n) {} public void added(int n) {}",
            "public Entry own(int n) { return null; }",
            "public void own(Object o) {}",
        ];
        let mut from = "public void own(int n) {}";
        for to in sources {
            for (file, from, to) in [(sub, from, to), (user, "sub.own(1);", "sub.own(1); ")] {
                let text = &mut project.files[file].1;
                *text = text.replacen(from, to, 1);
            }
            from = to;
            project.apply(&[sub, lib, user]);
            project.check(&format!("opened, {to}"));
            let text = &mut project.files[sub].1;
            *text = text.replacen("extends api.Lib {", "extends api.Lib { int n; ", 1);
            let change = {
                let (path, text) = &project.files[sub];
                FileChange::at_path(path, Arc::from(text.as_str()), kind(path))
            };
            project.host.apply_change(Change {
                files: vec![
                    (FileId(lib as u32), None),
                    (FileId(sub as u32), Some(change)),
                ],
                ..Change::default()
            });
            project.check(&format!("closed, {to}"));
        }
    }

    #[test]
    fn hosts_do_not_share_results() {
        let (mut one, two) = (Project::new(), Project::new());
        one.check("one");
        two.check("two");
        one.edit("/p/Base.java", "int x = a + size;", "int x = run(a);");
        one.check("one edited");
        two.check("two unchanged");
    }

    /// 查询被编辑取消时不留下结果。
    #[test]
    fn cancelled_search_stores_nothing() {
        let mut project = Project::new();
        let id = project.id("/p/Base.java");
        let position = FilePosition {
            file_id: FileId(id as u32),
            offset: (project.files[id].1.find("size;").unwrap() as u32).into(),
        };
        for i in 0..20 {
            let analysis = project.host.analysis(WindowScope::All);
            let (started, running) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                started.send(()).unwrap();
                while analysis.find_all_refs(position, true).is_ok() {}
            });
            running.recv().unwrap();
            project.edit(
                "/p/Child.java",
                "return ",
                &format!("int v{i} = size; return "),
            );
            worker.join().unwrap();
            project.check("cancelled");
        }
    }

    /// 没有写入任何输入的变更不等旧快照结束：旧快照之后存的结果不影响新的缓存。
    #[test]
    fn old_snapshot_keeps_the_old_cache() {
        let mut project = Project::new();
        project.check("initial");
        project.edit("/p/Base.java", "return x;", "return x + 1;");
        let old = project.host.analysis(WindowScope::All);
        let id = project.id("/p/Base.java");
        project.host.apply_change(Change {
            kinds: vec![(FileId(id as u32), KIND)],
            ..Change::default()
        });
        let position = FilePosition {
            file_id: FileId(id as u32),
            offset: (project.files[id].1.find("run(int").unwrap() as u32).into(),
        };
        old.find_all_refs(position, true).unwrap();
        drop(old);
        project.check("same kind");
        project.edit("/p/Base.java", "return x + 1;", "return run(x);");
        project.check("edited");
    }

    #[test]
    fn modules_that_can_use_a_class() {
        use base_db::{
            salsa::Setter, workspace, Compilation, Dependency, DependencyTarget, FileEntry,
            FileKind, ModuleData, ModuleId, ProjectGraph, Scope, SourceRootKind,
        };
        use std::sync::Arc;

        let mut fx = test_fixture::fixture(
            "//- /core/lib/Core.java\npackage lib;\npublic class Core { int a() { return 1; } }\n",
        );
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        let core = fx.file_by_path("/core/lib/Core.java");
        let (id, source) = (core.file_id, core.source);
        let kind = FileKind::Workspace {
            module: Some(ModuleId(0)),
            root: SourceRootKind::Main,
        };
        files.insert(id, FileEntry { source, kind });
        let module = |target: Option<DependencyTarget>, scope| ModuleData {
            name: String::new(),
            root: Default::default(),
            source_roots: Vec::new(),
            compilations: Default::default(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies: Vec::from_iter(target.map(|target| Dependency { target, scope })),
            output_dirs: Vec::new(),
            encoding: None,
            replaced_jars: Vec::new(),
            repackaged_jars: Vec::new(),
            artifact: None,
            spring_active_profiles: None,
            rules: Default::default(),
            transitive_dependencies: false,
            source_sets: Vec::new(),
        };
        let on = |id| Some(DependencyTarget::Module(ModuleId(id)));
        let tests_of = |id| Some(DependencyTarget::ModuleTests(ModuleId(id)));
        // Of the class directories, only one with another copy of the class counts
        let dir = std::env::temp_dir().join(format!("ja-modules-using-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/Core.class"), "").unwrap();
        let with_class_dir = |path: &std::path::Path| {
            let mut module = module(None, Scope::Compile);
            module.compilations[0] = Compilation {
                class_dirs: vec![path.to_owned()],
                ..Default::default()
            };
            module
        };
        let project = ProjectGraph {
            modules: vec![
                module(on(2), Scope::Compile), // core itself, in a cycle with 2
                module(tests_of(0), Scope::Test),
                module(on(1), Scope::Runtime),
                with_class_dir(&dir.join("resources")),
                with_class_dir(&dir),
                module(on(4), Scope::Provided),
                module(on(3), Scope::Compile),
            ],
            ..ProjectGraph::default()
        };
        ws.set_files(&mut fx.db).to(Arc::new(files));
        ws.set_project(&mut fx.db).to(Arc::new(project));
        let db = &fx.db;
        let class = hir::class_in_file(db, source, "lib/Core");
        assert_eq!(
            *hir::modules_using(db, class).unwrap(),
            [true, true, true, false, true, true, false]
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // They do not depend on methods
        let edited =
            "package lib;\npublic class Core { int a() { return 2; } int b() { return 3; } }\n";
        hir::edit_text(
            &mut fx.db,
            source,
            edited.into(),
            base_db::salsa::Durability::LOW,
        );
        let db = &fx.db;
        let (users, executed) =
            ide_db::record_executions(db, || hir::modules_using(db, class).unwrap());
        assert_eq!(users.len(), 7);
        assert!(executed.count("item_tree_and_map") > 0, "{executed:?}");
        assert_eq!(executed.count("modules_using_tracked"), 0, "{executed:?}");
        // A class of the JDK is for everyone
        let object = hir::lookup_class(db, hir::Platform::of_workspace(db), "java/lang/Object");
        assert_eq!(hir::modules_using(db, object.unwrap()), None);
    }

    /// A window sees another file while it has it open, and `Mid` is a `Base` for `Kid` only while
    /// some window has both folders open.
    #[test]
    fn usages_follow_what_the_window_sees() {
        let mut project = Project::of(
            r#"
//- /x/p/Base.java
package p;
public class Base { public int run() { return 1; } }
//- /x/p/Kid.java
package p;
class Kid { int use(Mid m, Base b) { return m.run() + b.run(); } }
//- /y/p/Mid.java
package p;
public class Mid extends Base {}
//- /y/q/Other.java
package q;
class Other { int use() { return new p.Base().run(); } }
"#,
        );
        let id = |path| FileId(project.id(path) as u32);
        let (base, other) = (id("/x/p/Base.java"), id("/y/q/Other.java"));
        let offset = project.files[base.0 as usize].1.find("run").unwrap() as u32;
        let position = FilePosition {
            file_id: base,
            offset: offset.into(),
        };
        let mut count = |windows: &[(u64, &[&str], &[FileId])]| {
            let windows = windows.iter().map(|(window, roots, open)| {
                let files = base_db::WindowFiles {
                    roots: roots.iter().map(|root| (*root).into()).collect(),
                    open: open.iter().copied().collect(),
                };
                (*window, Arc::default(), files)
            });
            project.host.set_windows(windows.collect());
            let scope = project.host.window_scope(1);
            let analysis = project.host.analysis(scope);
            let found = analysis.find_all_refs(position, false).unwrap().unwrap();
            let fresh = analysis
                .with_db(|db| references::find_all_refs(db, scope, position, false))
                .unwrap();
            assert_eq!(found, fresh.unwrap());
            (found.len(), project.host.usages.clone())
        };
        let both = (2, &["/x", "/y"][..], &[][..]);
        for _ in 0..2 {
            assert_eq!(count(&[(1, &["/x"], &[]), both]).0, 2);
            assert_eq!(count(&[(1, &["/x"], &[other]), both]).0, 3);
            assert_eq!(count(&[(1, &["/x"], &[]), both, (3, &["/y"], &[])]).0, 2);
            assert_eq!(count(&[(1, &["/x"], &[]), (3, &["/y"], &[])]).0, 1);
            assert_eq!(count(&[(1, &["/x", "/y"], &[]), (3, &["/y"], &[])]).0, 3);
        }
        let (_, before) = count(&[(1, &["/x"], &[]), both]);
        let (_, after) = count(&[(1, &["/x"], &[]), both]);
        assert!(Arc::ptr_eq(&before, &after));
    }

    /// Opening a file of another project only makes the window that opens it search again.
    #[test]
    fn an_open_file_leaves_the_usages_of_other_windows() {
        let mut files = String::from("//- /y/q/Other.java\npackage q;\nclass Other {}\n");
        for root in ["x", "z"] {
            files += &format!("//- /{root}/p/Base.java\npackage p;\npublic class Base {{ public int run() {{ return 1; }} }}\n");
            for i in 0..5 {
                files += &format!("//- /{root}/p/U{i}.java\npackage p;\nclass U{i} {{ int use(Base b) {{ return b.run(); }} }}\n");
            }
        }
        let mut project = Project::of(&files);
        let id = |path| FileId(project.id(path) as u32);
        let bases = [id("/x/p/Base.java"), id("/z/p/Base.java")];
        let other = id("/y/q/Other.java");
        let offset = project.files[bases[0].0 as usize].1.find("run").unwrap() as u32;
        let open = |host: &mut AnalysisHost, tabs: &[FileId]| {
            let window = |number, root: &str, tabs: &[FileId]| {
                let files = base_db::WindowFiles {
                    roots: vec![root.into()],
                    open: tabs.iter().copied().collect(),
                };
                (number, Arc::default(), files)
            };
            let own = window(1, "/x", tabs);
            host.set_windows(vec![own, window(2, "/y", &[]), window(3, "/z", &[])]);
        };
        // How many files are parsed or checked for it
        let count = |host: &AnalysisHost, window, file_id| {
            let analysis = host.analysis(host.window_scope(window));
            let position = FilePosition {
                file_id,
                offset: offset.into(),
            };
            let (found, executed, validated) =
                analysis.record_query_events(|a| a.find_all_refs(position, false).unwrap());
            assert_eq!(found.unwrap().len(), 5);
            executed.count("parse") + validated.count("parse")
        };
        open(&mut project.host, &[]);
        assert_eq!(count(&project.host, 3, bases[1]), 6);
        assert_eq!(count(&project.host, 1, bases[0]), 6);
        for tabs in [&[other][..], &[], &[other]] {
            open(&mut project.host, tabs);
            // Only the file it is asked in
            assert!(count(&project.host, 3, bases[1]) <= 1, "{tabs:?}");
            assert_eq!(count(&project.host, 1, bases[0]), 6, "{tabs:?}");
            let state = project.host.usages.0.lock().unwrap();
            let entries = state.entries.values();
            let cost = entries.map(|entry| entry.references.len() + super::ENTRY_COST);
            assert_eq!(state.cost, cost.sum::<usize>());
        }
    }

    #[test]
    fn each_window_searches_and_caches_only_its_own_files() {
        use crate::usage_cache::{Key, UsageCache};
        use base_db::{ScopeContents, WindowFiles, WindowProject};
        use hir::Definition;
        use rustc_hash::FxHashSet;
        use std::sync::Arc;

        let project = Project::new();
        project
            .host
            .analysis(WindowScope::All)
            .with_db(|db| {
                let window = |root: &str| {
                    WindowScope::Window(
                        ScopeContents::builder(
                            Arc::new(WindowProject::default()),
                            Arc::new(WindowFiles {
                                roots: vec![root.into()],
                                open: FxHashSet::default(),
                            }),
                        )
                        .new(db),
                    )
                };
                let p_window = window("/p");
                let q_window = window("/q");
                let platform = hir::Platform::of_workspace(db);
                let base = hir::lookup_class(db, platform, "p/Base").unwrap();
                let q_far = base_db::file_entry(db, FileId(project.id("/q/Far.java") as u32))
                    .unwrap()
                    .source;
                let cache = UsageCache::default();
                let in_p =
                    |file_id| base_db::file_entry(db, file_id).unwrap().source.dir(db) == "/p";

                let refs_p =
                    cache.references_with_docs(db, p_window, &Definition::Class(base), false);
                assert!(!refs_p.is_empty());
                assert!(
                    refs_p.iter().all(|r| in_p(r.file_id)),
                    "the /p window must not pick up usages from /q"
                );

                let refs_q =
                    cache.references_with_docs(db, q_window, &Definition::Class(base), false);
                assert!(
                    refs_q.iter().any(|r| r.file_id == q_far.file_id(db)),
                    "the /q window still finds q/Far's usages of p/Base"
                );

                let state = cache.0.lock().unwrap();
                let entry = &state.entries[&(Key::Other(Definition::Class(base)), false, p_window)];
                assert!(
                    entry.references.iter().all(|r| in_p(r.file_id)),
                    "the /p entry must hold only the files the /p window searched"
                );
            })
            .unwrap();
    }
}
