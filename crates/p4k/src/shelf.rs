//! What a page has open, by number.

use sctoolbox_plugins::module::{ErrorKind, HostError};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The last number given, and what there is by session and number.
type Things<T> = (u64, BTreeMap<(u64, u64), Arc<T>>);

/// Things of one kind, each belonging to a session.
pub struct Shelf<T> {
    what: &'static str,
    /// A session's oldest makes room for a new one.
    limit: usize,
    /// The last number, and what there is by session and number.
    things: Mutex<Things<T>>,
}

impl<T: Send + Sync + 'static> Shelf<T> {
    pub fn new(what: &'static str, limit: usize) -> Self {
        Self { what, limit, things: Mutex::new((0, BTreeMap::new())) }
    }

    pub fn add(&self, session: u64, thing: Arc<T>) -> u64 {
        let mut things = lock(&self.things);
        things.0 += 1;
        let number = things.0;
        things.1.insert((session, number), thing);
        let own: Vec<_> = things.1.range((session, 0)..=(session, u64::MAX)).map(|(key, _)| *key).collect();
        let over = own.len().saturating_sub(self.limit);
        let old: Vec<_> = own[..over].iter().filter_map(|key| things.1.remove(key)).collect();
        drop(things);
        discard(old);
        number
    }

    pub fn get(&self, session: u64, number: u64) -> Result<Arc<T>, HostError> {
        let found = lock(&self.things).1.get(&(session, number)).cloned();
        found.ok_or_else(|| HostError::new(ErrorKind::Missing, format!("this {} is closed", self.what)))
    }

    pub fn remove(&self, session: u64, number: u64) {
        discard(lock(&self.things).1.remove(&(session, number)).into_iter().collect());
    }

    pub fn close(&self, session: u64) {
        let mut things = lock(&self.things);
        let own: Vec<_> = things.1.range((session, 0)..=(session, u64::MAX)).map(|(key, _)| *key).collect();
        let old = own.iter().filter_map(|key| things.1.remove(key)).collect();
        drop(things);
        discard(old);
    }
}

/// Freeing a million names takes a moment.
fn discard<T: Send + Sync + 'static>(old: Vec<Arc<T>>) {
    if !old.is_empty() {
        std::thread::spawn(move || drop(old));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_apart_and_the_oldest_goes() {
        let shelf = Shelf::new("thing", 2);
        let other = shelf.add(2, Arc::new("other"));
        let numbers: Vec<u64> = ["a", "b", "c"].map(|thing| shelf.add(1, Arc::new(thing))).to_vec();
        assert_eq!(shelf.get(1, numbers[0]).unwrap_err().kind, ErrorKind::Missing);
        assert_eq!(*shelf.get(1, numbers[2]).unwrap(), "c");
        assert!(shelf.get(1, other).is_err());
        shelf.close(1);
        assert!(shelf.get(1, numbers[2]).is_err() && shelf.get(2, other).is_ok());
    }
}
