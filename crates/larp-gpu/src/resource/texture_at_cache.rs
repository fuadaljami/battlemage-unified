//! Bounded per-thread lookup for [`super::texture_at`], from vodka v0.8.1
//! (after LarpCity #1279 via Clancy).
//!
//! Weak entries and the raw handoff pin are adapted from tequila 49973e7
//! (GPL-3.0). A live allocation can already be evicted, so both fast and
//! slow answers must pass the entry's eviction check. Whether the cache is
//! on or off, the answer is pinned on its thread ([`pin`]) until the caller
//! has taken the host copy ([`handed_off`]) or four newer lookups displace it.

use std::cell::RefCell;
use std::sync::{Arc, Weak};

use super::{Placed, This};
use crate::host::FastMap;

type Entries = FastMap<(u64, [u32; 14]), Weak<Placed>>;
const LIMIT: usize = 16_384;

thread_local! {
    static LOCAL: RefCell<Entries> = RefCell::new(Entries::default());
    static PIN: RefCell<Vec<Arc<Placed>>> = const { RefCell::new(Vec::new()) };
}

fn resolve(
    address: u64,
    key: &[u32; 14],
    table: impl FnOnce(u64, &[u32; 14]) -> Option<Arc<Placed>>,
) -> Option<Arc<Placed>> {
    let hit = LOCAL.try_with(|map| map.borrow().get(&(address, *key)).and_then(Weak::upgrade)).ok().flatten();
    if let Some(entry) = hit.filter(|entry| entry.live()) {
        return Some(entry);
    }
    // No TLS borrow across creation, callbacks or final drops.
    let found = table(address, key)?;
    let _ = LOCAL.try_with(|map| {
        let mut map = map.borrow_mut();
        if map.len() >= LIMIT {
            map.clear();
        }
        map.insert((address, *key), Arc::downgrade(&found));
    });
    Some(found)
}

pub(super) fn lookup(
    address: u64,
    key: &[u32; 14],
    table: impl Fn(u64, &[u32; 14]) -> Option<Arc<Placed>>,
) -> Option<This> {
    for _ in 0..3 {
        let found = resolve(address, key, &table)?;
        // Unmap can take the reservation while its creator runs.
        if !found.live() {
            continue;
        }
        return pin(found);
    }
    pin(table(address, key).filter(|entry| entry.live())?)
}

fn pin(found: Arc<Placed>) -> Option<This> {
    let this = found.get()?;
    // Even with lookup caching off the borrowed pointer needs an owner.
    // During TLS teardown we cannot return a safe raw answer.
    let previous = PIN.try_with(|pins| {
        let mut pins = pins.borrow_mut();
        let old = pins.iter().position(|p| Arc::ptr_eq(p, &found))
            .or_else(|| (pins.len() == 4).then_some(0))
            .map(|i| pins.remove(i));
        pins.push(found);
        old
    }).ok()?;
    drop(previous);
    Some(this)
}

pub(super) fn handed_off(this: This) {
    let previous = PIN.try_with(|pin| {
        let mut pin = pin.borrow_mut();
        pin.iter().position(|p| p.get() == Some(this)).map(|i| pin.remove(i))
    });
    drop(previous);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::placed_desc_key;

    #[test]
    fn stale_lookup_stops_after_three_attempts_and_one_direct_lookup() {
        let calls = std::cell::Cell::new(0);
        let stale = Arc::new(Placed::default());
        stale.evicted.store(true, std::sync::atomic::Ordering::Release);
        assert!(lookup(42, &[0; 14], |_, _| {
            calls.set(calls.get() + 1);
            assert!(calls.get() <= 4);
            Some(stale.clone())
        }).is_none());
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn canonical_hits_retry_failures_and_distinguish_address_and_description() {
        std::thread::spawn(|| {
            let first = Arc::new(Placed::default());
            let other = Arc::new(Placed::default());
            let mut desc = [3; 14];
            let key = placed_desc_key(&desc);
            assert!(resolve(7, &key, |_, _| None).is_none());
            let found = resolve(7, &key, |_, _| Some(first.clone())).unwrap();
            assert!(Arc::ptr_eq(&found, &first));
            desc[1] = 8;
            desc[13] = 9;
            let hit = resolve(7, &placed_desc_key(&desc), |_, _| unreachable!()).unwrap();
            assert!(Arc::ptr_eq(&hit, &first));
            let second = resolve(8, &key, |_, _| Some(other.clone())).unwrap();
            assert!(Arc::ptr_eq(&second, &other));
            desc[2] += 1;
            let changed = resolve(7, &placed_desc_key(&desc), |_, _| Some(other.clone())).unwrap();
            assert!(Arc::ptr_eq(&changed, &other));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn weak_hit_misses_after_eviction_even_with_a_fence_or_thread_pin() {
        let key = [0; 14];
        let old = resolve(9, &key, |_, _| Some(Arc::default())).unwrap();
        let weak = Arc::downgrade(&old);
        old.evicted.store(true, std::sync::atomic::Ordering::Release);
        let new = resolve(9, &key, |_, _| Some(Arc::default())).unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        drop(old);
        assert!(weak.upgrade().is_none());
        drop(new);
        assert!(resolve(9, &key, |_, _| None).is_none());
    }

    #[test]
    fn misses_allow_nested_lookup_and_remain_bounded() {
        std::thread::spawn(|| {
            let key = [0; 14];
            let id = Arc::new(Placed::default());
            let nested = resolve(1, &key, |_, _| resolve(2, &key, |_, _| Some(id.clone())));
            assert!(Arc::ptr_eq(&nested.unwrap(), &id));
            for addr in 3..=LIMIT as u64 {
                assert!(resolve(addr, &key, |_, _| Some(id.clone())).is_some());
            }
            LOCAL.with(|map| assert_eq!(map.borrow().len(), LIMIT));
            assert!(resolve(0, &key, |_, _| Some(id.clone())).is_some());
            LOCAL.with(|map| assert_eq!(map.borrow().len(), 1));
            assert!(resolve(1, &key, |_, _| None).is_none());
        })
        .join()
        .unwrap();
    }
}
