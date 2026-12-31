//! Frees large query results on a background thread when a write to the database drops many of them.

use std::{any::Any, cell::RefCell, thread};

/// Fewer results are freed right away. An edit in a file replaces two small results per method, which is
/// not worth a thread; this many syntax trees take a few milliseconds.
const MIN_BACKGROUND: usize = 256;

/// Deeply nested trees are freed recursively: as large as the largest stack a tree is built on (the CLI's).
const STACK_SIZE: usize = 64 * 1024 * 1024;

thread_local! {
    static DROPPED: RefCell<Option<Vec<Box<dyn Any + Send>>>> = const { RefCell::new(None) };
}

/// A memoized result that takes long to free: a syntax tree, the inference of a body.
///
/// Salsa evicts the results over the LRU capacity only at the next write, before the write returns. After
/// counting the usages of a page in a large project that is thousands of trees, and the first keystroke
/// would wait until all are freed. See [`free_in_background`].
#[derive(Debug, PartialEq, Eq)]
pub struct Evictable<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Evictable<T> {
    pub fn new(value: T) -> Evictable<T> {
        Evictable(Some(value))
    }
}

impl<T: Send + 'static> std::ops::Deref for Evictable<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("taken only on drop")
    }
}

impl<T: Send + 'static> Drop for Evictable<T> {
    fn drop(&mut self) {
        let _ = DROPPED.try_with(|dropped| {
            if let Some(dropped) = &mut *dropped.borrow_mut() {
                if let Some(value) = self.0.take() {
                    dropped.push(Box::new(value));
                }
            }
        });
    }
}

/// Runs `write`, one write to the database, and leaves freeing the many results it may evict to a
/// background thread. Several writes would keep what each of them replaced until the last one is done.
pub fn free_in_background<R>(write: impl FnOnce() -> R) -> R {
    let _collecting = Collecting(DROPPED.replace(Some(Vec::new())));
    write()
}

/// Holds what was collected before, for nested calls.
struct Collecting(Option<Vec<Box<dyn Any + Send>>>);

impl Drop for Collecting {
    fn drop(&mut self) {
        let dropped = DROPPED.replace(self.0.take());
        let Some(dropped) = dropped.filter(|dropped| dropped.len() >= MIN_BACKGROUND) else {
            return;
        };
        // If no thread can be started, the closure and the results in it are dropped here
        let _ = thread::Builder::new()
            .name("ja-free".to_owned())
            .stack_size(STACK_SIZE)
            .spawn(move || drop(dropped));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc::{channel, Sender},
        thread::ThreadId,
        time::Duration,
    };

    use super::*;

    /// Reports the thread that frees it.
    struct Probe(Sender<ThreadId>);

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.send(thread::current().id()).unwrap();
        }
    }

    fn freed_by(count: usize, collect: bool) -> Vec<ThreadId> {
        let (sender, receiver) = channel();
        let results: Vec<_> = (0..count)
            .map(|_| Evictable::new(Probe(sender.clone())))
            .collect();
        if collect {
            free_in_background(|| {
                // A nested call neither ends the outer one nor frees what it collected
                free_in_background(|| ());
                drop(results);
                assert!(receiver.try_recv().is_err());
            });
        } else {
            drop(results);
        }
        let wait = Duration::from_secs(60);
        (0..count)
            .map(|_| receiver.recv_timeout(wait).unwrap())
            .collect()
    }

    #[test]
    fn only_many_results_go_to_the_background() {
        let here = thread::current().id();
        assert!(freed_by(MIN_BACKGROUND, true).iter().all(|&id| id != here));
        assert!(freed_by(MIN_BACKGROUND - 1, true)
            .iter()
            .all(|&id| id == here));
        assert!(freed_by(MIN_BACKGROUND, false).iter().all(|&id| id == here));
    }

    #[test]
    fn deeply_nested_results_do_not_overflow_the_stack() {
        #[allow(dead_code)]
        struct Nested(Option<Box<Nested>>, Option<Probe>);
        let (sender, receiver) = channel();
        let mut nested = Nested(None, Some(Probe(sender)));
        for _ in 0..100_000 {
            nested = Nested(Some(Box::new(nested)), None);
        }
        free_in_background(|| {
            drop(Evictable::new(nested));
            for _ in 0..MIN_BACKGROUND {
                drop(Evictable::new(()));
            }
        });
        assert!(receiver.recv_timeout(Duration::from_secs(60)).is_ok());
    }
}
