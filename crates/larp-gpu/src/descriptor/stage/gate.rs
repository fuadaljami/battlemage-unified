//! One raw Weak per published slot. The low bit excludes clear while a
//! reader borrows the Weak. No assumptions about Arc's allocation layout.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicPtr, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use std::sync::{Arc, Weak};

pub(super) struct Word<T> {
    ptr: AtomicPtr<T>,
    marker: std::marker::PhantomData<Weak<T>>,
}

impl<T> Default for Word<T> {
    fn default() -> Self {
        Self { ptr: AtomicPtr::default(), marker: std::marker::PhantomData }
    }
}

impl<T> Word<T> {
    /// Writers are serialized by slot ownership or the entry lock.
    pub(super) fn publish(&self, owner: &Arc<T>) {
        const { assert!(std::mem::align_of::<T>() >= 2) };
        debug_assert!(self.ptr.load(Relaxed).is_null());
        self.ptr.store(Weak::into_raw(Arc::downgrade(owner)).cast_mut(), Release);
    }

    pub(super) fn named(&self) -> *const T {
        self.ptr.load(Acquire).map_addr(|a| a & !1)
    }

    /// Borrows the published value with a single lock-free `Acquire` load (zero
    /// CAS, zero spinlock, zero `Arc` refcount traffic).
    ///
    /// # Safety
    /// The caller must guarantee via an external epoch/quiescent guard (such as
    /// `&'a stage::Live` registered in `ORDER` before calling `borrow`) that any
    /// `T` previously published here cannot be dropped while `'a` is alive — i.e.,
    /// every removal calls `Word::clear()` *before* retiring the owning `Arc<T>`
    /// through the same epoch lock.
    pub(super) unsafe fn borrow<'a>(&self) -> Option<&'a T> {
        let p = self.ptr.load(Acquire).map_addr(|a| a & !1);
        if p.is_null() {
            None
        } else {
            // SAFETY: `publish` stores `Weak::into_raw(Arc::downgrade(owner))`,
            // which points to the immutable `T` payload kept alive for `'a` by
            // the caller's epoch invariant.
            Some(unsafe { &*p })
        }
    }

    pub(super) fn lease(&self, expected: *const T) -> Option<Arc<T>> {
        self.lease_with(expected, || {})
    }

    fn lease_with(&self, expected: *const T, inside: impl FnOnce()) -> Option<Arc<T>> {
        if expected.is_null() || expected.addr() & 1 != 0 {
            return None;
        }
        let p = expected.cast_mut();
        let held = p.map_addr(|a| a | 1);
        let named = loop {
            match self.ptr.compare_exchange_weak(p, held, Acquire, Relaxed) {
                // Use the observed pointer's provenance even on address reuse.
                Ok(current) => break current,
                Err(now) if now.addr() & !1 == p.addr() => std::hint::spin_loop(),
                Err(_) => return None,
            }
        };
        inside();
        // SAFETY: only clear consumes the published Weak. It cannot pass
        // the bit until upgrade finishes, even if the last strong ref goes.
        let got = ManuallyDrop::new(unsafe { Weak::from_raw(named) }).upgrade();
        self.ptr.store(named, Release);
        got
    }

    pub(super) fn clear(&self) {
        let mut now = self.ptr.load(Relaxed);
        while !now.is_null() {
            if now.addr() & 1 != 0 {
                std::hint::spin_loop();
                now = self.ptr.load(Relaxed);
                continue;
            }
            match self.ptr.compare_exchange_weak(now, std::ptr::null_mut(), AcqRel, Relaxed) {
                Ok(named) => {
                    // SAFETY: this CAS exclusively removed the Weak from publish.
                    drop(unsafe { Weak::from_raw(named) });
                    return;
                }
                Err(seen) => now = seen,
            }
        }
    }
}

impl<T> Drop for Word<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, atomic::AtomicUsize};
    use std::thread;

    struct Probe<'a> {
        slot: Arc<Word<Self>>,
        drops: &'a AtomicUsize,
        entering: Option<&'a Barrier>,
        id: usize,
    }

    impl Drop for Probe<'_> {
        fn drop(&mut self) {
            if let Some(b) = self.entering {
                b.wait();
            }
            self.slot.clear();
            self.drops.fetch_add(1, Release);
        }
    }

    #[test]
    fn balanced_leases_and_replacement() {
        let slot = Arc::new(Word::default());
        let a = Arc::new(1u64);
        slot.publish(&a);
        let p = slot.named();
        let lease = slot.lease(p).unwrap();
        assert_eq!((Arc::strong_count(&a), Arc::weak_count(&a)), (2, 1));
        slot.clear();
        assert_eq!(Arc::weak_count(&a), 0);
        drop(a);
        let b = Arc::new(2u64);
        slot.publish(&b);
        assert!(slot.lease(p).is_none());
        assert_eq!(*lease, 1);
        drop(slot);
        assert_eq!((Arc::strong_count(&b), Arc::weak_count(&b)), (1, 0));
    }

    #[test]
    fn last_drop_inside_gate_cannot_be_resurrected() {
        let drops = AtomicUsize::new(0);
        let entered = Barrier::new(2);
        let dropping = Barrier::new(2);
        let slot = Arc::new(Word::default());
        let owner = Arc::new(Probe { slot: slot.clone(), drops: &drops, entering: Some(&dropping), id: 0 });
        slot.publish(&owner);
        thread::scope(|s| {
            s.spawn(|| {
                let got = slot.lease_with(slot.named(), || {
                    entered.wait();
                    dropping.wait();
                    assert_eq!(drops.load(Acquire), 0);
                });
                assert!(got.is_none());
            });
            entered.wait();
            drop(owner);
        });
        assert!(slot.named().is_null());
        assert_eq!(drops.load(Acquire), 1);
    }

    #[test]
    fn concurrent_leases_and_last_drop_across_slot_reuse() {
        let drops = AtomicUsize::new(0);
        let slot = Arc::new(Word::<Probe>::default());
        let sync = Barrier::new(5);
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for id in 0..2000 {
                        sync.wait();
                        let lease = slot.lease(slot.named()).unwrap();
                        assert_eq!(lease.id, id);
                        sync.wait();
                        sync.wait();
                        drop(lease);
                        drop(slot.lease(slot.named()));
                        sync.wait();
                    }
                });
            }
            for id in 0..2000 {
                let owner = Arc::new(Probe { slot: slot.clone(), drops: &drops, entering: None, id });
                slot.publish(&owner);
                sync.wait();
                sync.wait();
                assert_eq!((Arc::strong_count(&owner), Arc::weak_count(&owner)), (5, 1));
                drop(owner);
                sync.wait();
                sync.wait();
                assert_eq!(drops.load(Acquire), id + 1);
                assert!(slot.named().is_null());
            }
        });
    }
}
