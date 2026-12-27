//! Bounded, content-validated cache of locations in materialized library
//! sources. A fresh disk read remains authoritative; the cache only avoids
//! reparsing identical source text for previously located classes/members.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ide::{LibraryMember, LibrarySource};
use rustc_hash::FxHashMap;

const MAX_FILES: usize = 256;
const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TARGETS_PER_FILE: usize = 64;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Target {
    class: String,
    member: Option<LibraryMember>,
}

struct FileLocations {
    text: Arc<str>,
    targets: FxHashMap<Target, Option<LibrarySource>>,
    used: u64,
}

#[derive(Default)]
struct Cache {
    files: FxHashMap<PathBuf, FileLocations>,
    text_bytes: usize,
    clock: u64,
}

impl Cache {
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn remove(&mut self, path: &Path) {
        if let Some(file) = self.files.remove(path) {
            self.text_bytes -= file.text.len();
        }
    }

    fn lookup(
        &mut self,
        path: &Path,
        text: &str,
        target: &Target,
    ) -> Option<Option<LibrarySource>> {
        if self.files.get(path).is_some_and(|file| &*file.text != text) {
            self.remove(path);
            return None;
        }
        let used = self.tick();
        let file = self.files.get_mut(path)?;
        file.used = used;
        file.targets.get(target).cloned()
    }

    fn insert(
        &mut self,
        path: &Path,
        text: &Arc<str>,
        target: Target,
        source: Option<LibrarySource>,
    ) {
        if text.len() > MAX_TEXT_BYTES {
            return;
        }
        let used = self.tick();
        if let Some(file) = self.files.get_mut(path) {
            // Another request may have read a different file revision while
            // we parsed outside the lock. Never store an old result there.
            if file.text != *text {
                return;
            }
            file.used = used;
            if file.targets.len() < MAX_TARGETS_PER_FILE || file.targets.contains_key(&target) {
                file.targets.insert(target, source);
            }
            return;
        }

        while self.files.len() >= MAX_FILES || self.text_bytes + text.len() > MAX_TEXT_BYTES {
            let Some(oldest) = self
                .files
                .iter()
                .min_by_key(|(_, file)| file.used)
                .map(|(path, _)| path.clone())
            else {
                return;
            };
            self.remove(&oldest);
        }
        let mut targets = FxHashMap::default();
        targets.insert(target, source);
        self.text_bytes += text.len();
        self.files.insert(
            path.to_path_buf(),
            FileLocations {
                text: text.clone(),
                targets,
                used,
            },
        );
    }
}

#[derive(Default)]
pub(crate) struct LibraryNavigationCache {
    cache: Mutex<Cache>,
}

impl LibraryNavigationCache {
    pub(crate) fn locate(
        &self,
        path: &Path,
        text: &Arc<str>,
        class: &str,
        member: Option<&LibraryMember>,
    ) -> Option<LibrarySource> {
        let target = Target {
            class: class.to_owned(),
            member: member.cloned(),
        };
        if let Some(source) = self
            .cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .lookup(path, text, &target)
        {
            return source;
        }
        let source = ide::locate_in_library_source(text, class, member);
        self.cache
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(path, text, target, source.clone());
        source
    }

    pub(crate) fn clear(&self) {
        *self.cache.lock().unwrap_or_else(|err| err.into_inner()) = Cache::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_locations_are_verified_against_exact_content() {
        let cache = LibraryNavigationCache::default();
        let path = Path::new("/materialized/Outer.java");
        let text: Arc<str> = Arc::from("package a; class Outer { int field; class Inner {} }");
        let field = LibraryMember {
            name: "field".into(),
            kind: ide::LibraryMemberKind::Field,
            params: Vec::new(),
        };
        for (class, member) in [
            ("a/Outer", None),
            ("a/Outer$Inner", None),
            ("a/Outer", Some(&field)),
            ("a/NotPresent", None),
        ] {
            let expected = ide::locate_in_library_source(&text, class, member);
            assert_eq!(cache.locate(path, &text, class, member), expected);
            // A new allocation with identical disk bytes is a valid hit.
            assert_eq!(
                cache.locate(path, &Arc::from(&*text), class, member),
                expected
            );
        }
        assert_eq!(cache.cache.lock().unwrap().files[path].targets.len(), 4);
        // Same length but shifted declaration: compare bytes, never just
        // length or a timestamp. Replaced materialized files stay correct.
        let replacement: Arc<str> =
            Arc::from("package a; class Outer {  int field;class Inner {} }");
        assert_eq!(replacement.len(), text.len());
        let old = cache.locate(path, &text, "a/Outer", Some(&field));
        let new = cache.locate(path, &replacement, "a/Outer", Some(&field));
        assert_ne!(old, new);
        assert_eq!(
            new,
            ide::locate_in_library_source(&replacement, "a/Outer", Some(&field))
        );
        assert_eq!(
            cache.locate(path, &replacement, "a/Outer", Some(&field)),
            new
        );
        // An old snapshot must still return its own result, not newer ranges.
        assert_eq!(cache.locate(path, &text, "a/Outer", Some(&field)), old);
        let a: Arc<str> = Arc::from("class A {}");
        let b: Arc<str> = Arc::from("class B {}");
        assert!(cache.locate(path, &a, "B", None).is_none());
        assert_eq!(
            cache.locate(path, &b, "B", None),
            ide::locate_in_library_source(&b, "B", None)
        );
        assert!(cache.locate(path, &b, "B", None).is_some());
        cache.clear();
        assert!(cache.cache.lock().unwrap().files.is_empty());
    }

    #[test]
    fn concurrent_snapshots_never_share_wrong_offsets() {
        let cache = Arc::new(LibraryNavigationCache::default());
        let a: Arc<str> = Arc::from("class Outer { int value; }");
        let b: Arc<str> = Arc::from("class Outer {  int value;}");
        assert_eq!(a.len(), b.len());
        let path = Path::new("/materialized/Outer.java");
        let field = LibraryMember {
            name: "value".into(),
            kind: ide::LibraryMemberKind::Field,
            params: Vec::new(),
        };
        let expected_a = ide::locate_in_library_source(&a, "Outer", Some(&field));
        let expected_b = ide::locate_in_library_source(&b, "Outer", Some(&field));
        assert_ne!(expected_a, expected_b);

        std::thread::scope(|scope| {
            for i in 0..4 {
                let cache = &cache;
                let (text, expected) = if i % 2 == 0 {
                    (&a, &expected_a)
                } else {
                    (&b, &expected_b)
                };
                let field = &field;
                scope.spawn(move || {
                    for _ in 0..16 {
                        assert_eq!(&cache.locate(path, text, "Outer", Some(field)), expected);
                    }
                });
            }
        });
    }

    #[test]
    fn location_cache_bounds_and_racing_revisions() {
        let mut cache = Cache::default();
        let a: Arc<str> = Arc::from("class A {}");
        let b: Arc<str> = Arc::from("class B {}");
        let target = Target {
            class: "A".into(),
            member: None,
        };
        let new_path = Path::new("/new.java");
        cache.insert(new_path, &b, target.clone(), None);
        cache.insert(new_path, &a, target.clone(), None);
        assert_eq!(cache.files[new_path].text, b);
        assert!(cache.lookup(new_path, &a, &target).is_none());

        for i in 0..MAX_FILES + 1 {
            cache.insert(Path::new(&format!("/{i}.java")), &a, target.clone(), None);
        }
        assert_eq!(cache.files.len(), MAX_FILES);
        assert!(cache.text_bytes <= MAX_TEXT_BYTES);
        assert!(!cache.files.contains_key(Path::new("/0.java")));
        let oversized: Arc<str> = Arc::from(" ".repeat(MAX_TEXT_BYTES + 1));
        cache.insert(
            Path::new("/oversized.java"),
            &oversized,
            target.clone(),
            None,
        );
        assert!(!cache.files.contains_key(Path::new("/oversized.java")));

        let mut cache = Cache::default();
        for i in 0..MAX_TARGETS_PER_FILE + 1 {
            cache.insert(
                new_path,
                &a,
                Target {
                    class: format!("A{i}"),
                    member: None,
                },
                None,
            );
        }
        assert_eq!(cache.files[new_path].targets.len(), MAX_TARGETS_PER_FILE);
        let large: Arc<str> = Arc::from(" ".repeat(MAX_TEXT_BYTES / 2 + 1));
        cache.insert(Path::new("/large1.java"), &large, target.clone(), None);
        cache.insert(Path::new("/large2.java"), &large, target, None);
        assert_eq!(cache.files.len(), 1);
        assert!(cache.files.contains_key(Path::new("/large2.java")));
        assert!(cache.text_bytes <= MAX_TEXT_BYTES);
    }
}
