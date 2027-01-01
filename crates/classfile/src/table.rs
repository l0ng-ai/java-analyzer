//! The classes of a class path in flat arrays. Names are kept once, without their package, and
//! everything else refers to classes by number: a workspace can have hundreds of thousands.

use std::hash::{Hash, Hasher};

use hashbrown::HashTable;
use rustc_hash::FxHasher;
use smol_str::{SmolStr, SmolStrBuilder};

use crate::{access, package_of, simple_name, ClassSummary};

const AT_OWN_PATH: u32 = 1 << 31;
/// Of a class: other containers have it too
const SHADOWED: u32 = 1 << 30;
/// Of a shadowed copy, which has no access flags of its own
const PUBLIC: u32 = SHADOWED;
const CONTAINER: u32 = SHADOWED - 1;
/// Limit for each: classes, packages, supertypes of all classes
const MAX_ENTRIES: usize = CONTAINER as usize;
/// In `parents` and while resolving: the number is one of `externals`.
const EXTERNAL: u32 = 1 << 31;

#[derive(Clone, Copy)]
struct Class {
    name: u32,
    name_len: u16,
    access: u16,
    package: u32,
    /// Container with [`AT_OWN_PATH`] and [`SHADOWED`]
    place: u32,
}

#[derive(Clone, Copy)]
struct ShadowedCopy {
    class: u32,
    /// Container with [`AT_OWN_PATH`] and [`PUBLIC`]
    place: u32,
}

/// Lists of numbers, one after the other.
#[derive(Clone, Default)]
struct Lists {
    starts: Vec<u32>,
    items: Vec<u32>,
}

impl Lists {
    /// `pairs` goes over the same (list, item) pairs each time; a list keeps their order.
    fn new<I: Iterator<Item = (u32, u32)>>(lists: usize, pairs: impl Fn() -> I) -> Lists {
        let mut starts = vec![0u32; lists + 1];
        for (list, _) in pairs() {
            starts[list as usize + 1] += 1;
        }
        for i in 0..lists {
            starts[i + 1] += starts[i];
        }
        let mut items = vec![0u32; starts[lists] as usize];
        let mut next = starts.clone();
        for (list, item) in pairs() {
            let at = &mut next[list as usize];
            items[*at as usize] = item;
            *at += 1;
        }
        Lists { starts, items }
    }

    fn get(&self, list: u32) -> &[u32] {
        let list = list as usize;
        &self.items[self.starts[list] as usize..self.starts[list + 1] as usize]
    }

    fn sort_by_key<'a>(&mut self, key: impl Fn(u32) -> &'a str) {
        for pair in self.starts.windows(2) {
            self.items[pair[0] as usize..pair[1] as usize].sort_unstable_by_key(|&item| key(item));
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct ClassTable {
    /// Names without package, one after the other
    text: String,
    classes: Vec<Class>,
    index: HashTable<u32>,
    /// Packages of classes and the packages around them; the first is the default package
    packages: Vec<SmolStr>,
    package_index: HashTable<u32>,
    /// Superclass and interfaces of each class: numbers of classes, or of `externals`. Which one
    /// is the superclass is not kept: every class with interfaces has one
    parent_starts: Vec<u32>,
    parents: Vec<u32>,
    /// Supertypes that no container has
    externals: Vec<SmolStr>,
    external_index: HashTable<u32>,
    /// Class, then external → direct subtypes that have a name of their own
    subtypes: Lists,
    /// Package → its top-level classes by name
    top_level: Lists,
    /// Package → packages directly in it by name
    subpackages: Lists,
    /// By class; the copies of one class in class path order, misplaced ones last
    shadowed: Vec<ShadowedCopy>,
}

fn hash(value: impl Hash) -> u64 {
    #[cfg(test)]
    if tests::COLLIDE.get() {
        return 0;
    }
    let mut hasher = FxHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

fn split(binary_name: &str) -> (&str, &str) {
    // A slash in front is part of the name of a broken class
    match binary_name.bytes().rposition(|byte| byte == b'/') {
        Some(slash) if slash > 0 => (&binary_name[..slash], &binary_name[slash + 1..]),
        _ => ("", binary_name),
    }
}

#[derive(Clone, Copy)]
pub struct ClassRef<'a> {
    table: &'a ClassTable,
    idx: u32,
}

impl<'a> ClassRef<'a> {
    fn class(self) -> &'a Class {
        &self.table.classes[self.idx as usize]
    }

    /// Binary name.
    pub fn name(self) -> SmolStr {
        self.table.full_name(self.idx)
    }

    /// The binary name after the package.
    pub fn nested_name(self) -> &'a str {
        self.table.name(self.class())
    }

    pub fn package(self) -> &'a str {
        &self.table.packages[self.class().package as usize]
    }

    pub fn simple_name(self) -> &'a str {
        simple_name(self.nested_name())
    }

    pub fn access(self) -> u16 {
        self.class().access
    }

    pub fn is_public(self) -> bool {
        self.access() & access::PUBLIC != 0
    }

    pub fn at_own_path(self) -> bool {
        self.class().place & AT_OWN_PATH != 0
    }

    pub fn container(self) -> u32 {
        self.class().place & CONTAINER
    }

    /// See [`crate::is_anonymous_or_local`].
    pub fn is_anonymous_or_local(self) -> bool {
        crate::is_anonymous_or_local(self.nested_name())
    }

    /// Every container that has the class: the one in effect, then the others in order.
    pub fn containers(self) -> impl Iterator<Item = u32> + 'a {
        let others = self.table.shadowed_copies(self.idx);
        std::iter::once(self.container()).chain(others.map(|copy| copy.place & CONTAINER))
    }

    /// (container, public, at own path) of every copy.
    pub fn copies(self) -> impl Iterator<Item = (u32, bool, bool)> + 'a {
        let others = self.table.shadowed_copies(self.idx).map(|copy| {
            let (public, own) = (copy.place & PUBLIC != 0, copy.place & AT_OWN_PATH != 0);
            (copy.place & CONTAINER, public, own)
        });
        std::iter::once((self.container(), self.is_public(), self.at_own_path())).chain(others)
    }

    pub fn is_shadowed(self) -> bool {
        self.class().place & SHADOWED != 0
    }
}

impl ClassTable {
    pub(crate) fn with_capacity(classes: usize) -> ClassTable {
        let mut res = ClassTable::default();
        res.classes.reserve_exact(classes);
        res.parent_starts.reserve_exact(classes + 1);
        res.index.reserve(classes, |_| unreachable!());
        res
    }

    fn name(&self, class: &Class) -> &str {
        &self.text[class.name as usize..][..class.name_len as usize]
    }

    fn full_name(&self, idx: u32) -> SmolStr {
        let class = &self.classes[idx as usize];
        let package = self.packages[class.package as usize].as_str();
        if package.is_empty() {
            return SmolStr::new(self.name(class));
        }
        let mut name = SmolStrBuilder::new();
        name.push_str(package);
        name.push('/');
        name.push_str(self.name(class));
        name.finish()
    }

    fn package(&self, package: &str) -> Option<u32> {
        let same = |&id: &u32| self.packages[id as usize] == package;
        self.package_index.find(hash(package), same).copied()
    }

    fn find(&self, binary_name: &str) -> Option<u32> {
        let (package, name) = split(binary_name);
        self.find_in(self.package(package)?, name)
    }

    fn find_in(&self, package: u32, name: &str) -> Option<u32> {
        let same = |&idx: &u32| {
            let class = &self.classes[idx as usize];
            class.package == package && self.name(class) == name
        };
        self.index.find(hash((package, name)), same).copied()
    }

    /// The package and, new or not, every package around it.
    fn add_package(&mut self, package: &str) -> u32 {
        if let Some(id) = self.package(package) {
            return id;
        }
        // Not recursive: the name of a broken class can have thousands of packages
        let mut missing = vec![package];
        let mut outer = package;
        while !outer.is_empty() {
            outer = package_of(outer);
            if self.package(outer).is_some() {
                break;
            }
            missing.push(outer);
        }
        for package in missing.into_iter().rev() {
            let id = self.packages.len() as u32;
            self.packages.push(SmolStr::new(package));
            let packages = &self.packages;
            self.package_index.insert_unique(hash(package), id, |&id| {
                hash(packages[id as usize].as_str())
            });
        }
        self.packages.len() as u32 - 1
    }

    /// Whether the numbers that refer to the class fit their fields.
    fn has_room(&self, container: u32, package: &str, name: &str, parents: usize) -> bool {
        container <= CONTAINER
            && name.len() <= u16::MAX as usize
            && self.text.len() + name.len() <= u32::MAX as usize
            && self.classes.len() < MAX_ENTRIES
            && self.packages.len() + package.len() < MAX_ENTRIES
            && self.parents.len() + parents <= MAX_ENTRIES
    }

    /// Call [`Self::finish`] after the last one. A class there is no room for is left out, as if the
    /// container did not have it.
    pub(crate) fn push(&mut self, container: u32, summary: &ClassSummary) {
        let (package, name) = split(&summary.name);
        if !self.has_room(container, package, name, 1 + summary.interfaces.len()) {
            tracing::warn!("no room in the index for a class of container {container}");
            return;
        }
        // Classes of a package mostly follow each other
        let package = match self.classes.last() {
            Some(last) if self.packages[last.package as usize] == package => last.package,
            _ => self.add_package(package),
        };
        let place = container | if summary.at_own_path { AT_OWN_PATH } else { 0 };
        if let Some(class) = self.find_in(package, name) {
            self.classes[class as usize].place |= SHADOWED;
            let place = place | if summary.is_public() { PUBLIC } else { 0 };
            self.shadowed.push(ShadowedCopy { class, place });
            return;
        }
        let idx = self.classes.len() as u32;
        self.classes.push(Class {
            name: self.text.len() as u32,
            name_len: name.len() as u16,
            access: summary.access,
            package,
            place,
        });
        self.text.push_str(name);
        let (classes, text) = (&self.classes, &self.text);
        self.index
            .insert_unique(hash((package, name)), idx, |&idx| {
                let class = &classes[idx as usize];
                hash((
                    class.package,
                    &text[class.name as usize..][..class.name_len as usize],
                ))
            });
        self.parent_starts.truncate(idx as usize);
        self.parent_starts.push(self.parents.len() as u32);
        for parent in summary.super_name.iter().chain(&summary.interfaces) {
            let parent = self
                .find(parent)
                .unwrap_or_else(|| EXTERNAL | self.add_external(parent));
            self.parents.push(parent);
        }
    }

    fn external(&self, name: &str) -> Option<u32> {
        let same = |&id: &u32| self.externals[id as usize] == name;
        self.external_index.find(hash(name), same).copied()
    }

    fn add_external(&mut self, name: &SmolStr) -> u32 {
        if let Some(id) = self.external(name) {
            return id;
        }
        let id = self.externals.len() as u32;
        self.externals.push(name.clone());
        let externals = &self.externals;
        self.external_index
            .insert_unique(hash(name.as_str()), id, |&id| {
                hash(externals[id as usize].as_str())
            });
        id
    }

    /// Brings the lists that are not in push order up to date.
    pub(crate) fn finish(&mut self) {
        // Supertypes seen before the container that has them
        let externals = std::mem::take(&mut self.externals);
        self.external_index = HashTable::new();
        let resolved: Vec<u32> = externals
            .iter()
            .map(|name| {
                self.find(name)
                    .unwrap_or_else(|| EXTERNAL | self.add_external(name))
            })
            .collect();
        drop(externals);
        for parent in &mut self.parents {
            if *parent & EXTERNAL != 0 {
                *parent = resolved[(*parent & !EXTERNAL) as usize];
            }
        }
        self.parent_starts.truncate(self.classes.len());
        self.parent_starts.push(self.parents.len() as u32);

        let count = self.classes.len() as u32;
        let named: Vec<bool> = (0..count)
            .map(|idx| !self.get(idx).is_anonymous_or_local())
            .collect();
        self.subtypes = Lists::new(self.classes.len() + self.externals.len(), || {
            (0..count)
                .filter(|&idx| named[idx as usize])
                .flat_map(|idx| {
                    self.parents_of(idx).iter().map(move |&parent| {
                        let external = parent & EXTERNAL != 0;
                        (
                            if external {
                                count + (parent & !EXTERNAL)
                            } else {
                                parent
                            },
                            idx,
                        )
                    })
                })
        });
        let mut top_level = Lists::new(self.packages.len(), || {
            (0..count)
                .map(|idx| (self.classes[idx as usize].package, idx))
                .filter(|&(_, idx)| !self.name(&self.classes[idx as usize]).contains('$'))
        });
        top_level.sort_by_key(|idx| self.name(&self.classes[idx as usize]));
        self.top_level = top_level;
        let mut subpackages = Lists::new(self.packages.len(), || {
            let packages = self.packages.iter().enumerate();
            packages
                .filter(|(_, name)| !name.is_empty())
                .map(|(id, name)| {
                    let parent = self.package(package_of(name));
                    (parent.expect("parents are added first"), id as u32)
                })
        });
        subpackages.sort_by_key(|id| split(&self.packages[id as usize]).1);
        self.subpackages = subpackages;
        // Stable: the copies of a class stay in order
        self.shadowed.sort_by_key(|copy| copy.class);

        self.text.shrink_to_fit();
        self.classes.shrink_to_fit();
        self.parents.shrink_to_fit();
        self.parent_starts.shrink_to_fit();
        self.packages.shrink_to_fit();
        self.externals.shrink_to_fit();
        self.shadowed.shrink_to_fit();
        let (classes, text) = (&self.classes, &self.text);
        self.index.shrink_to_fit(|&idx| {
            let class = &classes[idx as usize];
            hash((
                class.package,
                &text[class.name as usize..][..class.name_len as usize],
            ))
        });
    }

    fn parents_of(&self, idx: u32) -> &[u32] {
        let idx = idx as usize;
        &self.parents[self.parent_starts[idx] as usize..self.parent_starts[idx + 1] as usize]
    }

    /// Binary names of the superclass and interfaces.
    pub(crate) fn parent_names(&self, idx: u32) -> impl Iterator<Item = SmolStr> + '_ {
        self.parents_of(idx)
            .iter()
            .map(|&parent| match parent & EXTERNAL {
                0 => self.full_name(parent),
                _ => self.externals[(parent & !EXTERNAL) as usize].clone(),
            })
    }

    /// Searched only when the first one is asked for: most callers stop at the class in effect.
    fn shadowed_copies(&self, class: u32) -> impl Iterator<Item = &ShadowedCopy> {
        std::iter::once_with(move || {
            let start = match self.classes[class as usize].place & SHADOWED {
                0 => self.shadowed.len(),
                _ => self.shadowed.partition_point(|copy| copy.class < class),
            };
            let copies = self.shadowed[start..].iter();
            copies.take_while(move |copy| copy.class == class)
        })
        .flatten()
    }

    pub(crate) fn len(&self) -> usize {
        self.classes.len()
    }

    pub(crate) fn get(&self, idx: u32) -> ClassRef<'_> {
        ClassRef { table: self, idx }
    }

    pub(crate) fn class(&self, binary_name: &str) -> Option<ClassRef<'_>> {
        self.find(binary_name).map(|idx| self.get(idx))
    }

    pub(crate) fn has_package(&self, package: &str) -> bool {
        !package.is_empty() && self.package(package).is_some()
    }

    pub(crate) fn package_classes(&self, package: &str) -> impl ExactSizeIterator<Item = &str> {
        let classes = self
            .package(package)
            .map_or(&[][..], |id| self.top_level.get(id));
        classes
            .iter()
            .map(|&idx| self.name(&self.classes[idx as usize]))
    }

    pub(crate) fn subpackages(&self, package: &str) -> impl ExactSizeIterator<Item = &str> {
        let packages = self
            .package(package)
            .map_or(&[][..], |id| self.subpackages.get(id));
        packages
            .iter()
            .map(|&id| split(&self.packages[id as usize]).1)
    }

    pub(crate) fn direct_subtypes(&self, binary_name: &str) -> impl Iterator<Item = ClassRef<'_>> {
        let list = self
            .find(binary_name)
            .or_else(|| Some(self.classes.len() as u32 + self.external(binary_name)?));
        let subtypes = list.map_or(&[][..], |list| self.subtypes.get(list));
        subtypes.iter().map(|&idx| self.get(idx))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        /// Every hash is the same
        pub(super) static COLLIDE: Cell<bool> = const { Cell::new(false) };
    }

    fn class(name: &str, parents: &[&str]) -> ClassSummary {
        let mut parents = parents.iter().map(SmolStr::new);
        ClassSummary {
            name: name.into(),
            access: access::PUBLIC,
            super_name: parents.next(),
            interfaces: parents.collect(),
            at_own_path: true,
        }
    }

    fn table(classes: &[(u32, ClassSummary)]) -> ClassTable {
        let mut table = ClassTable::with_capacity(classes.len());
        for (container, summary) in classes {
            table.push(*container, summary);
        }
        table.finish();
        table
    }

    fn subtypes(table: &ClassTable, name: &str) -> Vec<String> {
        let subtypes = table.direct_subtypes(name);
        subtypes.map(|class| class.name().to_string()).collect()
    }

    fn containers(table: &ClassTable, name: &str) -> Vec<u32> {
        let class = table.class(name);
        class.into_iter().flat_map(ClassRef::containers).collect()
    }

    #[test]
    fn empty_table() {
        for table in [ClassTable::default(), table(&[])] {
            assert_eq!(table.len(), 0);
            assert!(table.class("a/B").is_none() && table.class("").is_none());
            assert!(!table.has_package("a") && !table.has_package(""));
            assert_eq!(table.package_classes("").len(), 0);
            assert_eq!(table.subpackages("").len(), 0);
            assert!(subtypes(&table, "java/lang/Object").is_empty());
        }
    }

    fn check_names_and_supertypes() {
        let object = "java/lang/Object";
        let mut table = table(&[
            (0, class("a/b/Late", &["a/Base", "a/Missing"])),
            (0, class("Top", &[object])),
            (1, class("a/Base", &[object])),
            (1, class("a/Base$In", &["a/Base"])),
            (1, class("a/Base$1", &["a/Base"])),
            (1, class("ab/Base", &["a/b/Late"])),
            (2, class(object, &[])),
        ]);
        let names = [
            "a/b/Late",
            "Top",
            "a/Base",
            "a/Base$In",
            "a/Base$1",
            "ab/Base",
            object,
        ];
        for (idx, name) in names.into_iter().enumerate() {
            let class = table.class(name).unwrap();
            assert_eq!((class.idx, class.name().as_str()), (idx as u32, name));
        }
        for missing in [
            "a/Missing",
            "a/b",
            "a/b/Base",
            "Base",
            "/Top",
            "a/Base$",
            "",
        ] {
            assert!(table.class(missing).is_none(), "{missing}");
        }
        let inner = table.class("a/Base$In").unwrap();
        assert_eq!((inner.package(), inner.simple_name()), ("a", "In"));
        assert!(table.class("a/Base$1").unwrap().is_anonymous_or_local());

        assert!(table.package_classes("").eq(["Top"]));
        assert!(table.package_classes("a").eq(["Base"]));
        assert!(table.subpackages("").eq(["a", "ab", "java"]));
        assert!(table.subpackages("a").eq(["b"]));
        assert!(table.has_package("java") && !table.has_package("b"));

        assert_eq!(subtypes(&table, "a/Base"), ["a/b/Late", "a/Base$In"]);
        assert_eq!(subtypes(&table, "a/Missing"), ["a/b/Late"]);
        assert_eq!(subtypes(&table, object), ["Top", "a/Base"]);
        assert!(table.parent_names(0).eq(["a/Base", "a/Missing"]));
        assert_eq!(table.parent_names(6).count(), 0);

        // A container added later has the missing one
        table.push(3, &class("a/Missing", &[object]));
        table.push(3, &class("a/Base", &["a/Missing"]));
        table.finish();
        assert_eq!(subtypes(&table, "a/Missing"), ["a/b/Late"]);
        assert_eq!(subtypes(&table, object), ["Top", "a/Base", "a/Missing"]);
        assert!(table.parent_names(0).eq(["a/Base", "a/Missing"]));
        assert_eq!(containers(&table, "a/Base"), [1, 3]);
    }

    #[test]
    fn names_and_supertypes() {
        check_names_and_supertypes();
    }

    /// Only the name of the class tells whether it is anonymous or local: `package p$1;` is legal.
    #[test]
    fn package_with_a_dollar_sign_and_a_digit() {
        let table = table(&[
            (0, class("p$1/C", &["a/Base"])),
            (0, class("p$1/C$1", &["a/Base"])),
        ]);
        assert!(!table.class("p$1/C").unwrap().is_anonymous_or_local());
        assert!(table.class("p$1/C$1").unwrap().is_anonymous_or_local());
        assert_eq!(subtypes(&table, "a/Base"), ["p$1/C"]);
        assert!(table.package_classes("p$1").eq(["C"]));
    }

    #[test]
    fn names_with_the_same_hash() {
        COLLIDE.set(true);
        check_names_and_supertypes();
        check_copies();
        COLLIDE.set(false);
    }

    fn check_copies() {
        let hidden = ClassSummary {
            access: 0,
            at_own_path: false,
            ..class("a/Twice", &["a/Other"])
        };
        let mut table = table(&[
            (0, class("a/Once", &[])),
            (4, class("a/Twice", &["a/Once"])),
            (5, class("b/Twice", &[])),
            (2, class("b/Twice", &[])),
            (7, hidden),
            (1, class("a/Twice", &[])),
        ]);
        let check = |table: &ClassTable| {
            assert_eq!(table.len(), 3);
            assert!(!table.class("a/Once").unwrap().is_shadowed());
            assert_eq!(containers(table, "a/Once"), [0]);
            // The first is in effect, with its supertypes
            let twice = table.class("a/Twice").unwrap();
            assert!(twice.is_shadowed() && twice.is_public() && twice.at_own_path());
            assert_eq!(twice.container(), 4);
            assert_eq!(subtypes(table, "a/Once"), ["a/Twice"]);
            assert!(subtypes(table, "a/Other").is_empty());
            let copies: Vec<_> = twice.copies().take(3).collect();
            assert_eq!(
                copies,
                [(4, true, true), (7, false, false), (1, true, true)]
            );
        };
        check(&table);
        assert_eq!(containers(&table, "a/Twice"), [4, 7, 1]);
        assert_eq!(containers(&table, "b/Twice"), [5, 2]);

        table.push(8, &class("a/Twice", &[]));
        table.finish();
        check(&table);
        assert_eq!(containers(&table, "a/Twice"), [4, 7, 1, 8]);
        assert_eq!(containers(&table, "b/Twice"), [5, 2]);
    }

    #[test]
    fn copies_in_several_containers() {
        check_copies();
    }

    #[test]
    fn package_with_thousands_of_parts() {
        let check = || {
            let depth = 8_000;
            let name = format!("{}C", "a/".repeat(depth));
            let table = table(&[(0, class(&name, &[])), (0, class("a/a/D", &[]))]);
            assert_eq!(table.class(&name).unwrap().name(), name);
            assert_eq!(table.packages.len(), depth + 1);
            assert!(table.subpackages("a/a").eq(["a"]));
            assert!(table.package_classes("a/a").eq(["D"]));
        };
        let small_stack = std::thread::Builder::new().stack_size(256 << 10);
        small_stack.spawn(check).unwrap().join().unwrap();
    }

    #[test]
    fn classes_without_room_are_left_out() {
        let longest = format!("a/{}", "x".repeat(u16::MAX as usize));
        let table = table(&[
            (0, class(&format!("{longest}x"), &["a/Base"])),
            (CONTAINER + 1, class("a/Far", &["a/Base"])),
            (CONTAINER, class(&longest, &["a/Base"])),
            (1, class("a/Next", &["a/Base"])),
        ]);
        assert_eq!(table.len(), 2);
        assert!(table.class(&format!("{longest}x")).is_none());
        assert!(table.class("a/Far").is_none());
        assert_eq!(containers(&table, &longest), [CONTAINER]);
        assert_eq!(subtypes(&table, "a/Base"), [longest.as_str(), "a/Next"]);

        let empty = ClassTable::default();
        assert!(empty.has_room(0, "", "A", MAX_ENTRIES));
        assert!(!empty.has_room(0, "", "A", MAX_ENTRIES + 1));
    }
}
