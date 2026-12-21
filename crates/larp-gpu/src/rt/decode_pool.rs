//! Pages for the decoded inputs of host ray-tracing structure builds.
//!
//! Without pooling, every recording with packed indices or quantised
//! positions allocates a fresh card buffer for the decode passes and frees
//! it when the list resets. Up to [`SLOTS`] pages of at most [`PAGE_MOST`]
//! bytes each are kept for the process and lent to one list at a time: a
//! page is lent only while the pool holds the sole reference to it (with an
//! `Acquire` fence synchronizing with the dropping thread's `Release`), and
//! the list holds its lease until reset (after all GPU submissions finish).
//! While the card is past its memory target (`crate::cardmem::over_target`),
//! no pages are kept (`slots(true) == 0`).
//!
//! Always enabled with no env-var switches. After larpcity 1438ed3b (#340).

use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};

/// The largest page kept; a bigger call gets a buffer of its own.
pub(super) const PAGE_MOST: u64 = 8 << 20;
/// The most pages kept (64 MiB at most).
pub(super) const SLOTS: usize = 8;

pub(super) struct Page<R> {
    pub(super) bytes: u64,
    pub(super) resource: R,
}

/// Pages lent from the pool and pages made.
pub(super) static COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
pub(super) const C_LENT: usize = 0;
pub(super) const C_MADE: usize = 1;

/// How many pages may be kept: none while the card is past its target.
pub(super) fn slots(card_over: bool) -> usize {
    if card_over { 0 } else { SLOTS }
}

/// Removes idle pages (`Arc::strong_count == 1`), up to `max_take`.
/// Emits an `Acquire` fence after observing `strong_count == 1` to synchronize
/// with the dropping thread's `Arc` `Release` decrement.
fn extract_idle<R>(pages: &mut Vec<Arc<Page<R>>>, max_take: usize) -> Vec<Arc<Page<R>>> {
    let mut removed = Vec::new();
    let mut i = 0;
    while i < pages.len() && removed.len() < max_take {
        if Arc::strong_count(&pages[i]) == 1 {
            fence(Ordering::Acquire);
            removed.push(pages.swap_remove(i));
        } else {
            i += 1;
        }
    }
    removed
}

/// A page of at least `bytes` (rounded up to 256) that no list holds, kept or
/// created via `make`. A failed `make` drops idle pages outside the lock and
/// retries once.
pub(super) fn take<R>(
    pool: &Mutex<Vec<Arc<Page<R>>>>,
    bytes: u64,
    limit: usize,
    mut make: impl FnMut(u64) -> Option<R>,
) -> Option<Arc<Page<R>>> {
    let bytes = bytes.checked_next_multiple_of(256)?;
    let mut pages = pool.lock().unwrap_or_else(|e| e.into_inner());
    let excess = pages.len().saturating_sub(limit);
    let trimmed = extract_idle(&mut pages, excess);
    let hit = pages
        .iter()
        .take(limit)
        .filter(|p| p.bytes >= bytes && Arc::strong_count(p) == 1)
        .min_by_key(|p| p.bytes)
        .cloned();
    if hit.is_some() {
        fence(Ordering::Acquire);
    }
    drop(pages);
    drop(trimmed);
    if let Some(hit) = hit {
        COUNTS[C_LENT].fetch_add(1, Ordering::Relaxed);
        return Some(hit);
    }
    let resource = make(bytes).or_else(|| {
        let mut pages = pool.lock().unwrap_or_else(|e| e.into_inner());
        let idle = extract_idle(&mut pages, usize::MAX);
        drop(pages);
        if idle.is_empty() {
            return None;
        }
        drop(idle);
        make(bytes)
    })?;
    COUNTS[C_MADE].fetch_add(1, Ordering::Relaxed);
    let page = Arc::new(Page { bytes, resource });
    if limit != 0 && bytes <= PAGE_MOST {
        let mut pages = pool.lock().unwrap_or_else(|e| e.into_inner());
        if pages.len() < limit {
            pages.push(page.clone());
        } else if let Some(slot) = pages
            .iter_mut()
            .find(|p| p.bytes < bytes && Arc::strong_count(p) == 1)
        {
            fence(Ordering::Acquire);
            let old = std::mem::replace(slot, page.clone());
            drop(pages);
            drop(old);
        }
    }
    Some(page)
}

#[cfg(test)]
mod tests {
    use super::{PAGE_MOST, SLOTS, slots, take};
    use std::sync::{Arc, Mutex};

    #[test]
    fn pages_are_rounded_and_lent_to_one_holder_at_a_time() {
        let pool = Mutex::new(Vec::new());
        let first = take(&pool, 257, SLOTS, |_| Some(1)).unwrap();
        assert_eq!(first.bytes, 512);
        let second = take(&pool, 256, SLOTS, |_| Some(2)).unwrap();
        assert_eq!(second.resource, 2);
        drop(first);
        let again = take(&pool, 512, SLOTS, |_| None).unwrap();
        assert_eq!(again.resource, 1);
        assert!(take(&pool, u64::MAX, SLOTS, |_| Some(3)).is_none());
    }

    #[test]
    fn a_failed_make_lets_idle_pages_go_and_asks_once_more() {
        let pool = Mutex::new(Vec::new());
        let busy = take(&pool, 256, SLOTS, |_| Some(1)).unwrap();
        let idle = [2, 3].map(|id| take(&pool, 256, SLOTS, |_| Some(id)).unwrap());
        let weak = idle.each_ref().map(Arc::downgrade);
        drop(idle);
        let mut calls = 0;
        let page = take(&pool, 512, SLOTS, |bytes| {
            calls += 1;
            assert_eq!(bytes, 512);
            if calls == 1 {
                assert!(weak.iter().all(|p| p.upgrade().is_some()));
                return None;
            }
            assert!(weak.iter().all(|p| p.upgrade().is_none()));
            let pages = pool.try_lock().unwrap();
            assert_eq!(pages.len(), 1);
            assert!(Arc::ptr_eq(&pages[0], &busy));
            Some(4)
        });
        assert_eq!(calls, 2);
        assert_eq!(page.unwrap().resource, 4);
    }

    #[test]
    fn no_second_make_when_every_page_is_held() {
        let pool = Mutex::new(Vec::new());
        let busy = take(&pool, 256, SLOTS, |_| Some(1)).unwrap();
        let mut calls = 0;
        let page = take(&pool, 256, SLOTS, |_| {
            calls += 1;
            None
        });
        assert!(page.is_none());
        assert_eq!(calls, 1);
        let pages = pool.lock().unwrap();
        assert_eq!(pages.len(), 1);
        assert!(Arc::ptr_eq(&pages[0], &busy));
    }

    #[test]
    fn the_pool_stays_in_its_slots_and_empties_past_the_card_target() {
        let pool = Mutex::new(Vec::new());
        let mut held: Vec<_> = (0..SLOTS)
            .map(|i| take(&pool, 256, SLOTS, |_| Some(i)).unwrap())
            .collect();
        held.pop();
        let grown = take(&pool, 1024, SLOTS, |_| Some(99)).unwrap();
        assert_eq!(grown.bytes, 1024);
        drop(grown);
        let grown = take(&pool, 768, SLOTS, |_| None).unwrap();
        assert_eq!(grown.resource, 99);
        assert_eq!(pool.lock().unwrap().len(), SLOTS);
        drop(held);
        let one_off = take(&pool, 256, slots(true), |_| Some(100)).unwrap();
        assert_eq!(one_off.resource, 100);
        assert_eq!(pool.lock().unwrap().len(), 1, "only the held page stays");
        drop(grown);
        drop(one_off);
        assert!(take(&pool, 256, slots(true), |_| None).is_none());
        assert!(pool.lock().unwrap().is_empty());
        drop(take(&pool, PAGE_MOST + 1, slots(false), |_| Some(101)));
        assert!(
            pool.lock().unwrap().is_empty(),
            "a page past the most is not kept"
        );
    }
}
