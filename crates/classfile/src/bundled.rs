//! What the jar that a build packages adds to the libraries that went into it: the relocated classes of
//! a shaded library, and libraries copied in whole.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::container::JarContainer;
#[cfg(feature = "disk-cache")]
use {
    crate::cache::{self, file_key},
    rkyv::{rancor, Archive, Deserialize, Serialize},
};

#[cfg(feature = "disk-cache")]
const FORMAT_VERSION: u32 = 1;

/// The jar of a module.
pub struct PackagedJar<'a> {
    pub path: &'a Path,
    /// The libraries that the module depends on, and whether some module that uses the jar lacks them
    pub libraries: Vec<(&'a Path, bool)>,
}

/// What a [`PackagedJar`] has. Without anonymous and local classes: no source can name them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "disk-cache", derive(Archive, Serialize, Deserialize))]
pub struct Bundled {
    /// Classes that are from none of the libraries
    pub added: Vec<String>,
    /// Classes of the lacking libraries that are in the jar in part, or partly rewritten
    pub copied: Vec<String>,
    /// Which of [`PackagedJar::libraries`] are lacking and are in the jar with every class as it was
    pub libraries: Vec<u32>,
    /// A hash of the class files of `added` and `copied`
    pub contents: u64,
}

/// `is_source` tells which classes of a jar, given by its index, have a source in the workspace. A jar
/// with nothing else is most modules' jar; it has nothing to look up, and nothing is written to the
/// cache for it.
pub fn bundled(
    jars: &[PackagedJar],
    mut is_source: impl FnMut(usize, &str) -> bool,
) -> Vec<Bundled> {
    // The stamps are taken before the contents are read
    let cached: Vec<(Option<PathBuf>, Option<Bundled>)> = jars
        .par_iter()
        .map(|jar| {
            let path = cache_path(jar);
            let bundled = path.as_deref().and_then(read_cache);
            (path, bundled)
        })
        .collect();
    let mut classes: Vec<Vec<(String, u32)>> = jars
        .par_iter()
        .zip(&cached)
        .map(|(jar, (_, bundled))| match bundled {
            Some(_) => Vec::new(),
            None => named_classes(jar.path),
        })
        .collect();
    for (jar, classes) in classes.iter_mut().enumerate() {
        if classes.iter().all(|(name, _)| is_source(jar, name)) {
            classes.clear();
        }
    }
    let libraries: FxHashMap<&Path, OnceLock<FxHashMap<u64, u32>>> = jars
        .iter()
        .zip(&classes)
        .filter(|(_, classes)| !classes.is_empty())
        .flat_map(|(jar, _)| {
            jar.libraries
                .iter()
                .map(|(path, _)| (*path, OnceLock::new()))
        })
        .collect();
    jars.par_iter()
        .zip(cached)
        .zip(classes)
        .map(|((jar, (path, bundled)), classes)| {
            if let Some(bundled) = bundled {
                return bundled;
            }
            if classes.is_empty() {
                return Bundled::default();
            }
            let tables = jar.libraries.iter().map(|(library, lacking)| {
                let table = libraries[library].get_or_init(|| {
                    let classes = named_classes(library).into_iter();
                    classes.map(|(name, crc)| (name_key(&name), crc)).collect()
                });
                (*lacking, table)
            });
            let bundled = compare(classes, &tables.collect::<Vec<_>>());
            if let Some(path) = path {
                if let Err(err) = write_cache(&path, &bundled) {
                    tracing::debug!("cannot write {}: {err}", path.display());
                }
            }
            bundled
        })
        .collect()
}

fn compare(classes: Vec<(String, u32)>, libraries: &[(bool, &FxHashMap<u64, u32>)]) -> Bundled {
    let mut unchanged = vec![0; libraries.len()];
    for (name, crc) in &classes {
        let key = name_key(name);
        for ((_, library), unchanged) in libraries.iter().zip(&mut unchanged) {
            *unchanged += usize::from(library.get(&key) == Some(crc));
        }
    }
    let mut bundled = Bundled::default();
    let mut contents = DefaultHasher::new();
    for (name, crc) in classes {
        let key = name_key(&name);
        let (mut known, mut copied, mut whole) = (false, false, false);
        for ((lacking, library), unchanged) in libraries.iter().zip(&unchanged) {
            let Some(original) = library.get(&key) else {
                continue;
            };
            if !lacking {
                known = true;
            } else if *unchanged > 0 {
                copied = true;
                whole |= *unchanged == library.len() && *original == crc;
            }
        }
        let classes = if copied && !whole {
            &mut bundled.copied
        } else if !copied && !known {
            &mut bundled.added
        } else {
            continue;
        };
        (&name, crc).hash(&mut contents);
        classes.push(name);
    }
    bundled.contents = contents.finish();
    let whole = libraries.iter().zip(&unchanged).enumerate();
    let whole = whole.filter(|(_, ((lacking, library), unchanged))| {
        *lacking && **unchanged > 0 && **unchanged == library.len()
    });
    bundled.libraries = whole.map(|(idx, _)| idx as u32).collect();
    bundled
}

/// The classes of a jar that a source can name, with their checksums.
fn named_classes(jar: &Path) -> Vec<(String, u32)> {
    let mut classes = JarContainer::new(jar.to_owned()).class_checksums();
    classes.retain(|(name, _)| {
        let mut nested = name.split('$').skip(1);
        // `BOOT-INF/classes/` is no package
        !name.contains('-') && !nested.any(|part| part.starts_with(|c: char| c.is_ascii_digit()))
    });
    classes
}

fn name_key(name: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    hasher.finish()
}

#[cfg(feature = "disk-cache")]
fn cache_path(jar: &PackagedJar) -> Option<PathBuf> {
    let mut hasher = DefaultHasher::new();
    FORMAT_VERSION.hash(&mut hasher);
    file_key(jar.path)?.hash(&mut hasher);
    for (library, lacking) in &jar.libraries {
        (file_key(library)?, lacking).hash(&mut hasher);
    }
    Some(cache::cache_dir()?.join(format!("{:016x}.jar", hasher.finish())))
}

#[cfg(feature = "disk-cache")]
fn read_cache(path: &Path) -> Option<Bundled> {
    let bytes = cache::read_aligned(path)?;
    rkyv::from_bytes::<Bundled, rancor::Error>(&bytes).ok()
}

#[cfg(feature = "disk-cache")]
fn write_cache(path: &Path, bundled: &Bundled) -> std::io::Result<()> {
    let bytes = rkyv::to_bytes::<rancor::Error>(bundled)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    cache::replace_file(path, &bytes)
}

/// Without the disk cache every jar is compared again.
#[cfg(not(feature = "disk-cache"))]
fn cache_path(_: &PackagedJar) -> Option<PathBuf> {
    None
}

#[cfg(not(feature = "disk-cache"))]
fn read_cache(_: &Path) -> Option<Bundled> {
    None
}

#[cfg(not(feature = "disk-cache"))]
fn write_cache(_: &Path, _: &Bundled) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_a_jar_with_the_libraries_in_it() {
        let table = |classes: &[(&str, u32)]| -> FxHashMap<u64, u32> {
            let classes = classes.iter();
            classes.map(|(name, crc)| (name_key(name), *crc)).collect()
        };
        let whole = table(&[("a/One", 1), ("a/Two", 2)]);
        let rewritten = table(&[("b/Same", 3), ("b/Changed", 4)]);
        let part = table(&[("c/Same", 5), ("c/NotPacked", 6), ("a/One", 7)]);
        let other = table(&[("d/Patched", 8), ("d/NotPacked", 9)]);
        let seen = table(&[("e/Seen", 10)]);
        let classes = [
            ("a/One", 1),
            ("a/Two", 2),
            ("b/Same", 3),
            ("b/Changed", 40),
            ("c/Same", 5),
            ("d/Patched", 80),
            ("e/Seen", 100),
            ("moved/New", 11),
        ];
        let classes = classes.map(|(name, crc)| (name.to_owned(), crc)).to_vec();
        let lacking = [&whole, &rewritten, &part, &other].map(|library| (true, library));
        let libraries: Vec<_> = lacking.into_iter().chain([(false, &seen)]).collect();
        let bundled = compare(classes, &libraries);
        // Nothing else of the library with `d/Patched` is in the jar
        assert_eq!(bundled.added, ["d/Patched", "moved/New"]);
        assert_eq!(bundled.copied, ["b/Same", "b/Changed", "c/Same"]);
        assert_eq!(bundled.libraries, [0]);
    }

    #[cfg(feature = "disk-cache")]
    #[test]
    fn a_broken_cache_file_is_not_read() {
        let dir = std::env::temp_dir().join(format!("ja-bundled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cached.jar");
        let bundled = Bundled {
            added: vec!["a/B".to_owned()],
            copied: vec!["c/D".to_owned()],
            libraries: vec![3],
            contents: 4,
        };
        write_cache(&path, &bundled).unwrap();
        assert_eq!(read_cache(&path), Some(bundled));
        let bytes = std::fs::read(&path).unwrap();
        for len in 0..bytes.len() {
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert_eq!(read_cache(&path), None, "{len}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
