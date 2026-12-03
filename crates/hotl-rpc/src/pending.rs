use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::peer::RpcError;

struct Inner<T> {
    entries: HashMap<u64, T>,
    next: u64,
    closed: Option<String>,
}

pub struct Pending<T> {
    inner: Mutex<Inner<T>>,
}

pub struct PendingGuard<'a, T> {
    pending: &'a Pending<T>,
    id: Option<u64>,
}

impl<T> PendingGuard<'_, T> {
    pub fn disarm(mut self) {
        self.id = None;
    }
}

impl<T> Drop for PendingGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            drop(self.pending.take(id));
        }
    }
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Pending<T> {
    pub fn new() -> Self {
        Pending {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                next: 1,
                closed: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<T>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn insert(&self, value: T) -> Result<(u64, PendingGuard<'_, T>), RpcError> {
        self.insert_with(|_| value)
    }

    pub fn insert_with(
        &self,
        make: impl FnOnce(u64) -> T,
    ) -> Result<(u64, PendingGuard<'_, T>), RpcError> {
        let mut inner = self.lock();
        if let Some(reason) = &inner.closed {
            return Err(RpcError::Dead(reason.clone()));
        }
        let id = inner.next;
        inner.next += 1;
        inner.entries.insert(id, make(id));
        Ok((
            id,
            PendingGuard {
                pending: self,
                id: Some(id),
            },
        ))
    }

    pub fn take(&self, id: u64) -> Option<T> {
        self.lock().entries.remove(&id)
    }

    pub fn drain(&self) -> Vec<(u64, T)> {
        self.lock().entries.drain().collect()
    }

    pub fn retain(&self, mut keep: impl FnMut(u64, &T) -> bool) -> Vec<(u64, T)> {
        let mut inner = self.lock();
        let gone: Vec<u64> = inner
            .entries
            .iter()
            .filter(|(id, value)| !keep(**id, value))
            .map(|(id, _)| *id)
            .collect();
        gone.into_iter()
            .filter_map(|id| inner.entries.remove(&id).map(|value| (id, value)))
            .collect()
    }

    pub fn each_mut(&self, mut visit: impl FnMut(u64, &mut T)) {
        for (id, value) in self.lock().entries.iter_mut() {
            visit(*id, value);
        }
    }

    pub fn close(&self, reason: String) -> Vec<(u64, T)> {
        let mut inner = self.lock();
        inner.closed.get_or_insert(reason);
        inner.entries.drain().collect()
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn an_entry_is_removed_when_its_guard_drops() {
        let pending = Pending::new();
        let (first, guard) = pending.insert("first").unwrap();
        assert_eq!(pending.len(), 1);
        drop(guard);
        assert!(pending.is_empty());
        assert_eq!(pending.take(first), None);

        let (second, guard) = pending.insert("second").unwrap();
        assert_ne!(first, second);
        guard.disarm();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.take(second), Some("second"));
        assert!(pending.is_empty());

        let (third, guard) = pending.insert("third").unwrap();
        assert_eq!(pending.take(third), Some("third"));
        drop(guard);
        let (_, keep) = pending.insert("odd").unwrap();
        keep.disarm();
        let (_, keep) = pending.insert("even").unwrap();
        keep.disarm();
        let removed = pending.retain(|_, v| *v == "odd");
        assert_eq!(
            removed.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
            vec!["even"]
        );
        assert_eq!(pending.drain().len(), 1);
        assert!(pending.is_empty());
    }

    #[test]
    fn insert_with_builds_the_entry_from_its_own_id() {
        let pending = Pending::new();
        let (first, guard) = pending.insert_with(|id| format!("entry {id}")).unwrap();
        guard.disarm();
        let (second, guard) = pending.insert_with(|id| format!("entry {id}")).unwrap();
        guard.disarm();
        assert_eq!(pending.take(first), Some(format!("entry {first}")));
        pending.each_mut(|id, value| value.push_str(&format!(" seen as {id}")));
        assert_eq!(
            pending.take(second),
            Some(format!("entry {second} seen as {second}"))
        );
        pending.close("gone".into());
        let mut built = false;
        assert!(pending
            .insert_with(|_| {
                built = true;
                String::new()
            })
            .is_err());
        assert!(!built);
    }

    #[test]
    fn insert_after_close_fails_at_once() {
        let pending = Pending::new();
        let (id, guard) = pending.insert(1).unwrap();
        guard.disarm();
        assert_eq!(pending.close("gone".into()), vec![(id, 1)]);
        assert_eq!(pending.insert(2).err(), Some(RpcError::Dead("gone".into())));
        assert!(pending.close("again".into()).is_empty());
        assert_eq!(pending.insert(3).err(), Some(RpcError::Dead("gone".into())));
        assert!(pending.is_empty());
    }

    #[test]
    fn close_and_insert_cannot_both_win() {
        for _ in 0..10_000 {
            let pending = Pending::new();
            let barrier = Barrier::new(2);
            let (inserted, closed) = std::thread::scope(|s| {
                let insert = s.spawn(|| {
                    barrier.wait();
                    pending.insert(()).map(|(id, guard)| {
                        guard.disarm();
                        id
                    })
                });
                let close = s.spawn(|| {
                    barrier.wait();
                    pending.close("gone".into())
                });
                (insert.join().unwrap(), close.join().unwrap())
            });
            match inserted {
                Ok(id) => assert_eq!(
                    closed.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                    vec![id],
                    "an entry inserted before the close must be failed by it"
                ),
                Err(e) => {
                    assert_eq!(e, RpcError::Dead("gone".into()));
                    assert!(closed.is_empty());
                }
            }
            assert!(pending.is_empty());
        }
    }
}
