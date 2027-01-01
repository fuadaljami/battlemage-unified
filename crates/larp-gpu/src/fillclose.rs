//! Fills of table constant views done at the list's close, on the thread
//! that records it, instead of by the submitting thread at submission.
//! A fill the close does not take stays a step of the submission.
//!
//! A table's constant view reads its bytes from the list's scratch memory,
//! filled from title memory (`draw.rs` `table_constants`). A fill whose
//! source lies in the transient pool, the one reservation labelled GPU
//! execute-read (`crate::regions::in_execute_read`), is done when the
//! title closes the list (`HostList::close`, at the title's Close or at a
//! cut): the GPU never writes that memory, so no title copy, shader or
//! flight changes it and no step of a submission orders against it; its
//! pages are reused only once the GPU passed the submission that released
//! them; the title's upload functions write a range before they bind it;
//! and what the title hands its callers to write is written by the
//! recording context before it closes the list (the premise; the check
//! below counts it).

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Since the last report: fills done at a close and their bytes, their
/// microseconds summed over threads, the closes that did any; fills left
/// to the submission with the source outside the transient pool, and the
/// bytes of those left; fills held for a
/// close that the submission did (no close came); the check's fills
/// compared, different and their bytes that differ.
#[cfg(feature = "diagnostics")]
static COUNTS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

#[cfg(feature = "diagnostics")]
mod at {
    pub(super) const DONE: usize = 0;
    pub(super) const DONE_BYTES: usize = 1;
    pub(super) const DONE_US: usize = 2;
    pub(super) const CLOSES: usize = 3;
    pub(super) const LEFT_ELSEWHERE: usize = 4;
    pub(super) const LEFT: usize = 5;
    pub(super) const LEFT_BYTES: usize = 6;
    pub(super) const UNCLOSED: usize = 7;
    pub(super) const COMPARED: usize = 8;
    pub(super) const DIFFERENT: usize = 9;
    pub(super) const DIFFERENT_BYTES: usize = 10;
}

#[cfg(feature = "diagnostics")]
fn add(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Relaxed);
}

/// A list's fills held for its close: (destination in its scratch memory,
/// source in title memory, bytes); with the check, the bytes each copied
/// and where they are kept.
#[derive(Default)]
pub(crate) struct AtClose {
    fills: Vec<(usize, usize, usize)>,
    #[cfg(feature = "diagnostics")]
    kept: Vec<u8>,
    /// (source, bytes, offset in `kept`).
    #[cfg(feature = "diagnostics")]
    copied: Vec<(usize, usize, usize)>,
}

impl AtClose {
    #[cfg(test)]
    pub(crate) fn push_test_fill(&mut self, dst: *mut u8, src: *const u8, len: usize) {
        self.fills.push((dst as usize, src as usize, len));
    }

    /// Whether a fill of `len` bytes from `src` (made by `from`) is held for
    /// the close, then held; else it stays a step of the submission.
    pub(crate) fn hold(&mut self, dst: usize, src: usize, len: usize, from: crate::host::StepFrom) -> bool {
        if from != crate::host::StepFrom::FillTable {
            return false;
        }
        if !crate::regions::in_execute_read(src, len) {
            #[cfg(feature = "diagnostics")]
            {
                add(at::LEFT_ELSEWHERE, 1);
                add(at::LEFT, 1);
                add(at::LEFT_BYTES, len as u64);
            }
            return false;
        }
        self.fills.push((dst, src, len));
        true
    }

    /// The held fills, done now on this thread: at the list's close, or
    /// (`closed` false) by the submission for a list that came to it
    /// without one.
    pub(crate) fn run(&mut self, closed: bool) {
        if self.fills.is_empty() {
            return;
        }
        let _zone = larp_tracy::zone!("list: fills of table constant views at the close");
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        for &(dst, src, len) in &self.fills {
            // Its source in place where views the runtime mapped show it
            // (`crate::safecopy::read`), as the step at submission reads it.
            let read = crate::safecopy::step();
            // With the check, the bytes are kept for [`Self::check`].
            #[cfg(feature = "diagnostics")]
            {
                let offset = self.kept.len();
                self.kept.resize(offset + len, 0);
                crate::host::copy_mapped(self.kept[offset..].as_mut_ptr(), src as *const u8, len, false);
                // SAFETY: `dst` is `len` bytes of the list's scratch memory,
                // which it holds until its reset; `kept` is ours.
                unsafe { std::ptr::copy_nonoverlapping(self.kept[offset..].as_ptr(), dst as *mut u8, len) };
                self.copied.push((src, len, offset));
            }
            #[cfg(feature = "diagnostics")]
            crate::safecopy::count_step(crate::host::StepFrom::FillTable, read.how(), len);
            drop(read);
            #[cfg(feature = "diagnostics")]
            add(if closed { at::DONE_BYTES } else { at::LEFT_BYTES }, len as u64);
        }
        #[cfg(feature = "diagnostics")]
        {
            let n = self.fills.len() as u64;
            if closed {
                add(at::DONE, n);
                add(at::CLOSES, 1);
                add(at::DONE_US, started.elapsed().as_micros() as u64);
            } else {
                add(at::UNCLOSED, n);
                add(at::LEFT, n);
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        {
            let _ = closed;
            copy_fills(
                &self.fills,
                readable,
                |(dst, src, len)| crate::safecopy::copy_known(src as *const u8, dst as *mut u8, len),
                |(dst, src, len)| {
                    if len != 0 {
                        let _read = crate::safecopy::step();
                        crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    }
                },
            );
        }
        self.fills.clear();
    }

    /// Diagnostics builds, at the list's submission: each fill's bytes, kept
    /// at the close, against its source now, which the fill at submission
    /// would copy.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn check(&mut self) {
        if self.copied.is_empty() {
            return;
        }
        static SAID: AtomicU64 = AtomicU64::new(0);
        let mut now: Vec<u8> = Vec::new();
        for &(src, len, offset) in &self.copied {
            now.clear();
            now.resize(len, 0);
            // Read as the fill at submission reads it.
            let read = crate::safecopy::step();
            crate::host::copy_mapped(now.as_mut_ptr(), src as *const u8, len, false);
            drop(read);
            add(at::COMPARED, 1);
            let then = &self.kept[offset..offset + len];
            if then != now.as_slice() {
                let differ = then.iter().zip(&now).filter(|(a, b)| a != b).count();
                let first = then.iter().zip(&now).position(|(a, b)| a != b).unwrap_or(0);
                add(at::DIFFERENT, 1);
                add(at::DIFFERENT_BYTES, differ as u64);
                if SAID.fetch_add(1, Relaxed) < 16 {
                    tracing::warn!(
                        "fills of table constant views: one filled at its list's close differs from its source at \
                         submission: {src:#x}+{len:#x}, {differ} bytes, the first at +{first:#x} ({}) (the first 16)",
                        crate::regions::describe(crate::regions::base_of(src))
                    );
                }
            }
        }
        self.kept.clear();
        self.copied.clear();
    }

    /// Whether no fill is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.fills.is_empty()
    }

    /// At the list's reset.
    pub(crate) fn reuse(&mut self) {
        use crate::host::Reuse;
        self.fills.reuse();
        #[cfg(feature = "diagnostics")]
        {
            self.kept.reuse();
            self.copied.reuse();
        }
    }
}

/// Diagnostics: the report's line, per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn line(frames: f64) {
    let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Relaxed) as f64).collect();
    let f = |i: usize| c[i] / frames;
    if f(at::DONE) + f(at::LEFT) == 0.0 {
        return;
    }
    let check = format!(
        "; check: {:.0} compared with their source at submission, {:.1} different ({:.0} bytes)",
        f(at::COMPARED),
        f(at::DIFFERENT),
        f(at::DIFFERENT_BYTES)
    );
    tracing::debug!(
        "  fills of table constant views per frame: {:.0} done at their list's close ({:.2} MB, {:.2} ms summed over the \
         recording threads, at {:.0} closes); {:.0} left to the submission ({:.2} MB): {:.0} with the source \
         outside the transient pool, {:.0} held for a close that did not come{check}",
        f(at::DONE),
        f(at::DONE_BYTES) / 1e6,
        f(at::DONE_US) / 1e3,
        f(at::CLOSES),
        f(at::LEFT),
        f(at::LEFT_BYTES) / 1e6,
        f(at::LEFT_ELSEWHERE),
        f(at::UNCLOSED),
    );
}

type Fill = (usize, usize, usize);

/// OS page size used to partition consecutive fills without spanning
/// uncommitted gaps between them.
#[cfg(any(test, not(feature = "diagnostics")))]
const FILL_PAGE: usize = 4096;

/// Whether two ordered non-overlapping byte intervals (`end <= next`, with
/// `end > 0`) are separated by at least one untouched 4 KiB page.
///
/// Consecutive fills on the same page or adjacent pages (`next / 4096 <=
/// (end - 1) / 4096 + 1`) introduce zero intermediate gap pages, so their
/// union covers only pages actually touched by the fills (including
/// cross-page fills).
#[cfg(any(test, not(feature = "diagnostics")))]
#[inline]
fn separated(end: usize, next: usize) -> bool {
    if end == 0 {
        return true;
    }
    let last_page = (end - 1) / FILL_PAGE;
    let next_page = next / FILL_PAGE;
    next_page > last_page.saturating_add(1)
}

#[cfg(not(feature = "diagnostics"))]
enum Readable {
    Committed,
    Views { _held: crate::watch::Reading },
}

/// Validates `[start, start + len)` for direct copying: rejects taken buffers,
/// bypasses `watch::Reading` on the committed heap, else acquires a scoped
/// nonblocking `watch::Reading` and confirms `titleviews::shown`.
#[cfg(not(feature = "diagnostics"))]
fn readable(start: usize, len: usize) -> Option<Readable> {
    if crate::regions::touches_taken(start, len) {
        return None;
    }
    if crate::regions::in_committed_heap(start, len) {
        return Some(Readable::Committed);
    }
    let held = crate::watch::title_memory_reading_now(start, len)?;
    crate::titleviews::shown(start, len).then_some(Readable::Views { _held: held })
}

/// Adapted from larpcity/larp #5409 (GPL-3.0-or-later) with the Astra
/// ordered-suffix invariant:
/// - Partitions consecutive fills by [`separated`] 4 KiB page boundaries
///   WITHOUT reordering fills, expanding bounds across cross-page fills so
///   every fill's complete source range is validated.
/// - Scopes `watch::Reading` (`G`) strictly to ONE validated group.
/// - On validation refusal or mid-group copy failure after `copied` entries
///   in group `k`: exits the `Reading` guard scope, STOPS fast-path
///   processing of all later groups, and retries the exact remaining suffix
///   `fills[batch_start_k + copied ..]` in original order via `mapped`.
#[cfg(any(test, not(feature = "diagnostics")))]
fn copy_fills<G>(
    fills: &[Fill],
    mut readable: impl FnMut(usize, usize) -> Option<G>,
    mut direct: impl FnMut(Fill) -> bool,
    mut mapped: impl FnMut(Fill),
) {
    let mut i = 0usize;
    while i < fills.len() {
        if fills[i].2 == 0 {
            i += 1;
            continue;
        }
        let batch_start = i;
        let mut start = fills[i].1;
        let Some(mut end) = start.checked_add(fills[i].2) else {
            for &fill in &fills[batch_start..] {
                mapped(fill);
            }
            return;
        };
        let mut batch_end = i + 1;
        while batch_end < fills.len() {
            let (_, src, bytes) = fills[batch_end];
            if bytes == 0 {
                batch_end += 1;
                continue;
            }
            let Some(stop) = src.checked_add(bytes) else {
                break;
            };
            let gap = if src >= end {
                separated(end, src)
            } else if stop <= start {
                separated(stop, start)
            } else {
                false
            };
            if gap {
                break;
            }
            start = start.min(src);
            end = end.max(stop);
            batch_end += 1;
        }

        let group = &fills[batch_start..batch_end];
        let mut copied = 0usize;
        let mut ok = false;
        if let Some(len) = end.checked_sub(start)
            && len != 0
        {
            if let Some(_held) = readable(start, len) {
                ok = true;
                for &fill in group {
                    if fill.2 != 0 && !direct(fill) {
                        ok = false;
                        break;
                    }
                    copied += 1;
                }
            }
            // `_held` is dropped here before any `mapped` fallback call.
        }

        if !ok {
            for &fill in &fills[batch_start + copied..] {
                mapped(fill);
            }
            return;
        }
        i = batch_end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn separated_detects_4k_page_gaps_and_allows_cross_page_or_adjacent() {
        // Same page.
        assert!(!separated(0x1004, 0x1800));
        // Adjacent pages (page 1 -> page 2, zero gap pages).
        assert!(!separated(0x1004, 0x2000));
        assert!(!separated(0x2000, 0x2000));
        // Separated by page 2 (page 1 -> page 3).
        assert!(separated(0x1004, 0x3000));
        // Boundary near usize::MAX does not overflow.
        assert!(!separated(usize::MAX, usize::MAX));
        assert!(separated(0, 0x1000));
    }

    #[test]
    fn multi_group_mid_failure_retries_exact_ordered_suffix_with_guard_dropped() {
        struct Held<'a>(&'a Cell<bool>);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                assert!(self.0.replace(false), "Reading guard must be active when dropped");
            }
        }

        // Source buffer across 5 x 4 KiB pages (pages 0, 1, 2, 3, 4).
        // Group A (page 0 + cross-page into page 1): fills 0, 1 (succeeds).
        // Group B (page 3, separated by page 2 gap): fills 2, 3, 4 (fill 3 fails mid-group!).
        // Group C (page 5 -> page 4+gap? use page 6 in 7-page buffer, overlaps B's dst!).
        let src: Vec<u8> = (0..(7 * FILL_PAGE)).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let fills: [Fill; 7] = [
            // Group A: page 0 and a cross-page fill spanning page 0 -> page 1.
            (0, 0x0010, 8),
            (8, FILL_PAGE - 4, 12), // cross-page [4092, 4104)
            // Group B: separated by page 2 gap; 3 fills on page 3.
            (20, 3 * FILL_PAGE + 0x10, 8), // B[0]: succeeds
            (24, 3 * FILL_PAGE + 0x40, 8), // B[1]: FAILS mid-group (overlaps dst 24..28)
            (28, 3 * FILL_PAGE + 0x80, 8), // B[2]: must retry after B[1]
            // Group C: separated by page 4..5 gap; overlaps B's dst [24..36)!
            (24, 6 * FILL_PAGE + 0x20, 10), // C[0]: MUST run AFTER B[1], B[2]!
            (34, 6 * FILL_PAGE + 0x60, 4),  // C[1]
        ];

        let mut expected = [0u8; 40];
        for &(dst, at, n) in &fills {
            expected[dst..dst + n].copy_from_slice(&src[at..at + n]);
        }

        let held = Cell::new(false);
        let validated_groups = RefCell::new(Vec::new());
        let direct_order = RefCell::new(Vec::new());
        let mapped_order = RefCell::new(Vec::new());
        let out = RefCell::new([0u8; 40]);

        copy_fills(
            &fills,
            |start, len| {
                // Previous group's guard MUST already be dropped before validating next group.
                assert!(!held.get(), "previous Reading guard leaked into next group");
                validated_groups.borrow_mut().push((start, len));
                held.set(true);
                Some(Held(&held))
            },
            |fill @ (dst, at, n)| {
                assert!(held.get(), "direct copy must run inside Reading guard");
                direct_order.borrow_mut().push(fill);
                if fill == fills[3] {
                    // Simulate partial write + fault on B[1].
                    out.borrow_mut()[dst..dst + 2].copy_from_slice(&src[at..at + 2]);
                    return false;
                }
                out.borrow_mut()[dst..dst + n].copy_from_slice(&src[at..at + n]);
                true
            },
            |fill @ (dst, at, n)| {
                assert!(!held.get(), "Reading guard MUST be dropped before mapped fallback");
                mapped_order.borrow_mut().push(fill);
                out.borrow_mut()[dst..dst + n].copy_from_slice(&src[at..at + n]);
            },
        );

        assert!(!held.get());
        // Group A validated full cross-page span [0x10, 4104); Group B validated [3*4096+0x10, 3*4096+0x88).
        // Group C MUST NOT have been validated by fast path after Group B failed!
        assert_eq!(
            *validated_groups.borrow(),
            vec![
                (0x0010, (FILL_PAGE + 8) - 0x0010),
                (3 * FILL_PAGE + 0x10, 0x78),
            ]
        );
        // Direct ran A[0], A[1], B[0], then attempted B[1] and stopped.
        assert_eq!(*direct_order.borrow(), vec![fills[0], fills[1], fills[2], fills[3]]);
        // Exact suffix retried via mapped in original order: B[1], B[2], C[0], C[1].
        // B[0] was NOT re-copied, and C NEVER ran before B[1..]!
        assert_eq!(*mapped_order.borrow(), vec![fills[3], fills[4], fills[5], fills[6]]);
        assert_eq!(*out.borrow(), expected);
    }

    #[test]
    fn overflow_address_falls_back_cleanly_for_exact_suffix() {
        let max = usize::MAX;
        let fills: [Fill; 3] = [(0, 0x1000, 4), (4, max - 2, 8), (12, 0x1008, 4)];
        let mut direct_seen = Vec::new();
        let mut mapped_seen = Vec::new();
        copy_fills(
            &fills,
            |_, _| Some(()),
            |f| {
                direct_seen.push(f);
                true
            },
            |f| mapped_seen.push(f),
        );
        // Fill 0 ran directly; Fill 1 overflowed checked_add -> Fill 1 & Fill 2 ran via mapped in order.
        assert_eq!(direct_seen, vec![fills[0]]);
        assert_eq!(mapped_seen, vec![fills[1], fills[2]]);
    }

    #[cfg(not(feature = "diagnostics"))]
    #[test]
    fn uncommitted_gap_partitions_outer_pages_without_touching_hole() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const PAGE: usize = 4096;
        // SAFETY: reserve three pages, commit only the outer pages, and keep
        // the reservation alive until both copy paths have finished.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_READWRITE) as usize;
            assert_ne!(base, 0);
            let mut close = AtClose::default();
            let mut expected = [0u8; 8];
            let mut actual = [0u8; 8];
            for (i, src) in [base, base + 2 * PAGE].into_iter().enumerate() {
                let page = VirtualAlloc(src as *const _, PAGE, MEM_COMMIT, PAGE_READWRITE);
                assert_eq!(page as usize, src);
                page.cast::<u8>().write_bytes(1 + i as u8, 4);
                crate::titleviews::title_memory_view(src, PAGE, src, 0);
                crate::host::copy_mapped(expected.as_mut_ptr().add(i * 4), page.cast(), 4, false);
                close.fills.push((actual.as_mut_ptr().add(i * 4) as usize, src, 4));
            }
            close.run(true);
            crate::titleviews::views_gone(base, 3 * PAGE);
            assert_ne!(VirtualFree(base as *mut _, 0, MEM_RELEASE), 0);
            assert_eq!(expected, [1, 1, 1, 1, 2, 2, 2, 2]);
            assert_eq!(actual, expected);
            assert!(close.is_empty());
        }
    }
}
