//! What an import read from the file system. The import can be reused as long as everything it asked
//! still has the same answer, including the files and directories that were not there.
//!
//! All code that an import reaches has to ask through this module: something that is read directly is
//! an input that nobody compares.

use std::{
    cell::RefCell,
    fs::{DirEntry, Metadata},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    path::{Path, PathBuf},
};

use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// Whether it is a file or a directory
    Kind,
    Content,
    /// Complete contents only while the file fits the small-input limit.
    SmallContent,
    /// The names in a directory, and which of them are directories
    List,
    /// The path without symbolic links
    Real,
}

/// `None` when there is nothing at the path.
type Answer = Option<u64>;

pub(crate) struct Inputs(Box<[(Box<Path>, Ask, Answer)]>);

#[derive(Default)]
struct Record {
    /// By [`Ask`]
    answers: [FxHashMap<PathBuf, Answer>; 5],
    unsettled: bool,
}

thread_local! {
    static RECORD: RefCell<Option<Record>> = const { RefCell::new(None) };
}

fn hash<T: Hash + ?Sized>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// `Err` when the answer may be another one next time although nothing changed: a file that is locked
/// at the moment, or too many open files. A file in place of a directory (NotADirectory) is not the
/// same as nothing there, and rare enough not to be reused.
fn settle<T>(result: &io::Result<T>, answer: impl Fn(&T) -> u64) -> Result<Answer, ()> {
    match result {
        Ok(value) => Ok(Some(answer(value))),
        Err(err) => match err.kind() {
            io::ErrorKind::NotFound => Ok(None),
            _ => Err(()),
        },
    }
}

fn kind(meta: &Metadata) -> u64 {
    hash(&(meta.is_file(), meta.is_dir()))
}

/// The entries that could be read, and whether these are all.
type Listing = (Vec<DirEntry>, bool);

fn names(listing: &io::Result<Listing>) -> Result<Answer, ()> {
    if let Ok((_, false)) = listing {
        return Err(());
    }
    let is_dir = |entry: &DirEntry| entry.file_type().is_ok_and(|kind| kind.is_dir());
    settle(listing, |(entries, _)| {
        let names = entries.iter().map(|e| (e.file_name(), is_dir(e)));
        hash(&names.collect::<Vec<_>>())
    })
}

fn list(path: &Path) -> io::Result<Listing> {
    let mut complete = true;
    let mut entries: Vec<DirEntry> = std::fs::read_dir(path)?
        .inspect(|entry| complete &= entry.is_ok())
        .flatten()
        .collect();
    entries.sort_by_key(DirEntry::file_name);
    Ok((entries, complete))
}

fn note(path: &Path, ask: Ask, answer: impl FnOnce() -> Result<Answer, ()>) {
    RECORD.with_borrow_mut(|record| {
        let Some(record) = record else { return };
        let answers = &mut record.answers[ask as usize];
        match (answer(), answers.get(path)) {
            (Ok(new), Some(old)) if new == *old => {}
            (Ok(new), None) => {
                answers.insert(path.to_path_buf(), new);
            }
            // Changed during the import, or no reliable answer
            _ => record.unsettled = true,
        }
    });
}

/// The result of the current import cannot be reused.
pub(crate) fn unsettle() {
    RECORD.with_borrow_mut(|record| {
        if let Some(record) = record {
            record.unsettled = true;
        }
    });
}

/// Runs `f` and returns what it asked, or `None` when its result cannot be reused.
pub(crate) fn record<T>(f: impl FnOnce() -> T) -> (T, Option<Inputs>) {
    RECORD.set(Some(Record::default()));
    let result = f();
    let Some(record) = RECORD.take() else {
        return (result, None);
    };
    let inputs = [
        Ask::Kind,
        Ask::Content,
        Ask::SmallContent,
        Ask::List,
        Ask::Real,
    ]
    .into_iter()
    .zip(record.answers)
    .flat_map(|(ask, answers)| {
        let answers = answers.into_iter();
        answers.map(move |(path, answer)| (path.into_boxed_path(), ask, answer))
    });
    let inputs = (!record.unsettled).then(|| Inputs(inputs.collect()));
    (result, inputs)
}

impl Inputs {
    pub(crate) fn unchanged(&self) -> bool {
        self.0.iter().all(|(path, ask, was)| {
            let now = match ask {
                Ask::Kind => settle(&path.metadata(), kind),
                Ask::Content => settle(&std::fs::read(path), hash),
                Ask::SmallContent => settle(&small_content(path), hash),
                Ask::List => names(&list(path)),
                Ask::Real => settle(&crate::canonicalize(path), hash),
            };
            now == Ok(*was)
        })
    }
}

pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let result = std::fs::read(path);
    note(path, Ask::Content, || settle(&result, hash));
    result
}

pub(crate) const MAX_SMALL_INPUT_BYTES: u64 = 64 * 1024;

fn small_content(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_SMALL_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SMALL_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input exceeds the byte limit",
        ));
    }
    Ok(bytes)
}

/// Read complete bounded contents, including during cache revalidation.
/// An oversized or otherwise unreliable answer cannot be reused.
pub(crate) fn read_small(path: &Path) -> io::Result<Vec<u8>> {
    let result = small_content(path);
    note(path, Ask::SmallContent, || settle(&result, hash));
    result
}

pub(crate) fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    let text = String::from_utf8(read(path.as_ref())?);
    text.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// The entries of a directory, by name.
pub(crate) fn read_dir(path: impl AsRef<Path>) -> io::Result<Vec<DirEntry>> {
    let result = list(path.as_ref());
    note(path.as_ref(), Ask::List, || names(&result));
    result.map(|(entries, _)| entries)
}

/// A directory proof must not treat a partial listing as a complete set.
/// The ordinary best-effort importer may still use read_dir.
pub(crate) fn read_dir_complete(path: &Path) -> io::Result<Vec<DirEntry>> {
    let result = list(path);
    note(path, Ask::List, || names(&result));
    result.and_then(|(entries, complete)| {
        if complete {
            Ok(entries)
        } else {
            Err(io::Error::other("incomplete directory listing"))
        }
    })
}

pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let result = crate::canonicalize(path);
    note(path, Ask::Real, || settle(&result, hash));
    result
}

pub(crate) trait Probe {
    fn probe(&self) -> io::Result<Metadata>;

    /// Probe a regular file without discarding errors. The recorded input
    /// establishes kind, not length; callers that depend on length must also
    /// record contents or mark the import unsettled.
    fn probe_file_len(&self) -> io::Result<Option<u64>> {
        self.probe()
            .map(|meta| meta.is_file().then_some(meta.len()))
    }

    fn probe_file(&self) -> bool {
        self.probe().is_ok_and(|meta| meta.is_file())
    }

    fn probe_dir(&self) -> bool {
        self.probe().is_ok_and(|meta| meta.is_dir())
    }
}

impl Probe for Path {
    fn probe(&self) -> io::Result<Metadata> {
        let result = self.metadata();
        note(self, Ask::Kind, || settle(&result, kind));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreliable_answers_are_not_reused() {
        let dir = crate::maven::temporary_dir("inputs");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, "a").unwrap();
        let inputs = |f: &dyn Fn()| record(f).1;

        assert!(inputs(&|| drop(read(&file))).unwrap().unchanged());
        assert!(
            inputs(&|| {
                let _ = read(&file);
                std::fs::write(&file, "b").unwrap();
                let _ = read(&file);
            })
            .is_none(),
            "changed in between"
        );

        // Nothing there, then a file in place of the directory
        let below = dir.join("build/generated");
        let absent = inputs(&|| drop(below.probe())).unwrap();
        assert!(absent.unchanged());
        std::fs::write(dir.join("build"), "").unwrap();
        // Windows reports the same error for both
        let same = below
            .probe()
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        assert_eq!(absent.unchanged(), same);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
