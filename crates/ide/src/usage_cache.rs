//! 查找引用的结果缓存。
//!
//! 编辑器在每个声明上方显示用法个数，每次停下输入都会把可见的声明重新查一遍，而查一次要看
//! 工作区里所有出现过这个名字的文件。方法体里的语句不影响别的文件里的名字指向什么：别的文件只
//! 看得到声明。所以这时只要重新查编辑过的文件，其余沿用上次的结果。
//!
//! 不做成 salsa 的查询：按（文件，名字）缓存时，每次编辑后要核对的缓存有文件数乘名字数那么多。

use std::{
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, OnceLock},
};

use base_db::{Db, SourceFile, WindowScope};
use hir::{Definition, ItemTree};
use ide_db::search::{self, Reference};
use rustc_hash::{FxHashMap, FxHasher};
use syntax::{ast, AstNode, NodeOrToken, SyntaxKind, SyntaxNode, WalkEvent};

/// 缓存里引用总数的上限（每条 16 字节），每个条目另外按 [`ENTRY_COST`] 条计。超过时全部丢掉重来。
const MAX_COST: usize = 200_000;
const ENTRY_COST: usize = 16;
/// 编辑记录超过这么多时全部丢掉重来。
const MAX_EDITS: usize = 256;

/// 文本以外的输入变了时，宿主换一个新的（还在用旧快照的查询仍把结果存进旧的那个）。
#[derive(Debug, Default)]
pub(crate) struct UsageCache(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// 查过引用之后改过文本的文件，按先后排列
    edits: Vec<Arc<Edit>>,
    /// Apart for the searches that leave out modules: their results can be shorter
    entries: FxHashMap<(Definition, bool), Entry>,
    /// 最近一次保存结果时 `edits` 的长度
    seen: usize,
    /// 编辑过的文件最近一次算出的 [`outline_hash`] 和当时的文本
    outlines: FxHashMap<SourceFile, (Arc<str>, u64)>,
    cost: usize,
}

#[derive(Debug)]
struct Edit {
    file: SourceFile,
    before: Arc<str>,
    outline: OnceLock<u64>,
}

#[derive(Debug)]
struct Entry {
    references: Arc<[Reference]>,
    /// 结果反映了 `edits` 里前这么多条
    seen: usize,
}

impl UsageCache {
    /// 文件的文本换掉之后调用（这时已经没有查询还在用旧的文本）。
    pub(crate) fn edited(&self, file: SourceFile, before: Arc<str>) {
        let mut state = self.0.lock().unwrap();
        if state.entries.is_empty() || state.edits.len() >= MAX_EDITS {
            *state = State::default();
            return;
        }
        // 上次保存结果之后已经记过这个文件：没有结果是按中间的文本算的
        let unseen = &state.edits[state.seen..];
        if unseen.iter().any(|edit| edit.file == file) {
            return;
        }
        // 算过这份文本就只留哈希，不留整份旧文本
        let known = state
            .outlines
            .get(&file)
            .filter(|(text, _)| Arc::ptr_eq(text, &before))
            .map(|(_, hash)| *hash);
        state.edits.push(Arc::new(match known {
            Some(hash) => Edit {
                file,
                before: Arc::from(""),
                outline: hash.into(),
            },
            None => Edit {
                file,
                before,
                outline: OnceLock::new(),
            },
        }));
    }

    /// 同 [`search::find_usages`]。
    pub(crate) fn references_with_docs(
        &self,
        db: &dyn Db,
        def: &Definition,
        by_module: bool,
    ) -> Vec<Reference> {
        if !search::searches_workspace(db, def) {
            return search::find_references_with_docs(db, WindowScope::All, def);
        }
        // Modules are only left out for methods
        let by_module = by_module && matches!(def, Definition::Method(_));
        let key = (def.clone(), by_module);
        let (cached, edits, now) = {
            let state = self.0.lock().unwrap();
            let entry = state.entries.get(&key);
            let edits = entry.map_or_else(Vec::new, |entry| state.edits[entry.seen..].to_vec());
            let cached = entry.map(|entry| entry.references.clone());
            (cached, edits, state.edits.len())
        };
        let reusable = cached.filter(|_| edits.iter().all(|edit| !self.outline_changed(db, edit)));
        let references = match reusable {
            // This result already reflects every edit. Storing it again would
            // copy it a second time and could evict other cached entries.
            Some(cached) if edits.is_empty() => return cached.to_vec(),
            Some(cached) => {
                let files: Vec<SourceFile> = edits.iter().map(|edit| edit.file).collect();
                let ids: Vec<_> = files.iter().map(|file| file.file_id(db)).collect();
                let mut references: Vec<Reference> = cached
                    .iter()
                    .copied()
                    .filter(|reference| !ids.contains(&reference.file_id))
                    .collect();
                references.extend(search::find_usages(db, def, Some(&files), by_module));
                references
            }
            None => search::find_usages(db, def, None, by_module),
        };
        self.store(key, &references, now);
        references
    }

    fn outline_changed(&self, db: &dyn Db, edit: &Edit) -> bool {
        let before = *edit.outline.get_or_init(|| {
            let cu = ast::CompilationUnit::parse(&edit.before).tree();
            let (tree, _) = hir::lower_source(db, edit.file, &cu);
            outline_hash(&tree, cu.syntax())
        });
        let text = edit.file.text(db);
        let known = match self.0.lock().unwrap().outlines.get(&edit.file) {
            Some((known, hash)) if Arc::ptr_eq(known, text) => Some(*hash),
            _ => None,
        };
        let after = known.unwrap_or_else(|| {
            let root = base_db::parse(db, edit.file).syntax_node();
            let hash = outline_hash(&hir::item_tree(db, edit.file), &root);
            let mut state = self.0.lock().unwrap();
            state.outlines.insert(edit.file, (text.clone(), hash));
            hash
        });
        before != after
    }

    fn store(&self, key: (Definition, bool), references: &[Reference], seen: usize) {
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

/// 别的文件看得到的全部内容：条目树（别的文件的查询依赖的就是它，包括方法体里的局部类和
/// 匿名类），以及不在条目树里的字段初始化式（常量的值）。后者按方法、构造器和初始化块的体以外的
/// 记号算，体里的类也算。
fn outline_hash(tree: &ItemTree, root: &SyntaxNode) -> u64 {
    let mut hasher = FxHasher::default();
    tree.hash(&mut hasher);
    // 每层节点里的记号是不是略过
    let mut skipped = vec![false];
    for event in root.preorder_with_tokens() {
        match event {
            WalkEvent::Enter(NodeOrToken::Node(node)) => {
                let outer = skipped[skipped.len() - 1];
                skipped.push(is_body(&node) || (outer && node.kind() != SyntaxKind::CLASS_BODY));
            }
            WalkEvent::Leave(NodeOrToken::Node(_)) => {
                skipped.pop();
            }
            WalkEvent::Enter(NodeOrToken::Token(token)) => {
                if !skipped[skipped.len() - 1] && !token.kind().is_trivia() {
                    token.text().hash(&mut hasher);
                }
            }
            WalkEvent::Leave(NodeOrToken::Token(_)) => {}
        }
    }
    hasher.finish()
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
    use std::sync::Arc;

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
        use super::{Reference, UsageCache, ENTRY_COST, MAX_COST};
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
                cache.store((base.clone(), false), &refs, 0);
                cache.store((child.clone(), false), &refs, 0);
                let expected_cost = 2 * (refs.len() + ENTRY_COST);
                assert_eq!(cache.references_with_docs(db, &base, false), refs);
                {
                    let state = cache.0.lock().unwrap();
                    assert_eq!(state.entries.len(), 2, "warm hit must not evict child");
                    assert_eq!(state.cost, expected_cost);
                }
                cache.store((base.clone(), false), &refs[..refs.len() - 1], 0);
                let state = cache.0.lock().unwrap();
                assert_eq!(state.entries.len(), 2, "replacement still fits");
                assert_eq!(state.cost, expected_cost - 1);
                assert!(state.entries.contains_key(&(child.clone(), false)));
            })
            .unwrap();
    }

    #[test]
    fn oversized_results_do_not_discard_other_cached_results() {
        use super::{Reference, UsageCache, ENTRY_COST, MAX_COST};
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
                cache.store((base.clone(), false), &[reference], 0);
                cache.store((child.clone(), false), &[reference], 0);
                let oversized = vec![reference; MAX_COST - ENTRY_COST + 1];
                cache.store((base.clone(), false), &oversized, 0);
                {
                    let state = cache.0.lock().unwrap();
                    assert_eq!(state.entries.len(), 1);
                    assert!(state.entries.contains_key(&(child.clone(), false)));
                    assert_eq!(state.cost, 1 + ENTRY_COST);
                }
                // A result that fits by itself but not alongside other entries
                // still triggers the original full-cache eviction policy.
                cache.store(
                    (base.clone(), false),
                    &oversized[..MAX_COST - ENTRY_COST],
                    0,
                );
                let state = cache.0.lock().unwrap();
                assert_eq!(state.entries.len(), 1);
                assert!(state.entries.contains_key(&(base.clone(), false)));
                assert_eq!(state.cost, MAX_COST);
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
        assert_eq!(executed.count("parse"), 1, "{executed:?}");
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
            spring_active_profiles: None,
            transitive_dependencies: false,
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
        // They do not depend on method bodies
        let edited = "package lib;\npublic class Core { int a() { return 2; } }\n";
        source.set_text(&mut fx.db).to(edited.into());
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
}
