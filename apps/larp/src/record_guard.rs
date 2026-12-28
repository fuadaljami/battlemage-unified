//! The title's record sets kept from passing their 16-bit capacity (fail-closed,
//! verified against exact retail build 1.0.2.1 code bytes before hooking).
//!
//! A set grows with a capacity computed in 32 bits but stored in 16, so a set
//! whose records pass 0xFFE0 bytes gets a wrapped capacity and subsequent pushes
//! corrupt memory ~64 KiB below its buffer. Type-0x1A records are never dropped
//! by compaction, so 1,365 pushes reach 0xFFF0.
//!
//! At entry to the type-0x1A pusher, if the push would push live bytes past
//! [`NEAR`], the oldest live records are killed via the title's own kill helper
//! down to [`KEEP`] and the set is compacted before proceeding. A set whose
//! record walk does not add up is left untouched.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use larp_game::hooks::RecordSetGuard;

/// A push is near the limit when it would take the set's used bytes past this.
const NEAR: u32 = 0xFF00;
/// The oldest live records are killed down to this many live bytes.
const KEEP: u32 = 0x8000;
/// A type-0x1A record's size, which each push adds.
const PUSH: u32 = 0x30;
/// The least time between two log lines of the count.
const LINE_EVERY_MS: u64 = 30_000;

static TABLE: OnceLock<(RecordSetGuard, usize)> = OnceLock::new();
static PREVENTED: AtomicU64 = AtomicU64::new(0);
static KILLED: AtomicU64 = AtomicU64::new(0);
static BROKEN: AtomicU64 = AtomicU64::new(0);
static AFTER_BAD: AtomicU64 = AtomicU64::new(0);
static LAST_LINE: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();
static BROKEN_TOLD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Inside the remedy: a push it causes is not looked at again.
    static BUSY: Cell<bool> = const { Cell::new(false) };
}

type TitleFn = unsafe extern "system" fn(u64);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Head {
    base: u64,
    count: u16,
    used: u16,
    cap: u16,
}

impl Head {
    fn from(t: &RecordSetGuard, b: &[u8; 0x30]) -> Head {
        let u16_at = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let mut base = [0; 8];
        base.copy_from_slice(&b[t.base_at..t.base_at + 8]);
        Head {
            base: u64::from_le_bytes(base),
            count: u16_at(t.count_at),
            used: u16_at(t.used_at),
            cap: u16_at(t.cap_at),
        }
    }
}

fn records(t: &RecordSetGuard, h: &Head, rd: impl Fn(u64) -> [u8; 16]) -> Option<Vec<(u64, u8, u8)>> {
    if h.cap == 0
        || h.used > h.cap
        || h.base < 1 << 16
        || h.base >= 1 << 47
        || u32::from(h.count) * 0x10 > u32::from(h.used)
    {
        return None;
    }
    let end = h.base + u64::from(h.cap);
    let mut pos = end - u64::from(h.used);
    let mut v = Vec::with_capacity(usize::from(h.count));
    for _ in 0..h.count {
        if pos + 0x10 > end {
            return None;
        }
        let r = rd(pos);
        let (size, ty) = (r[t.record_size_at], r[t.record_type_at]);
        if size < 0x10 || ty > 0x24 || pos + u64::from(size) > end {
            return None;
        }
        v.push((pos, size, ty));
        pos += u64::from(size);
    }
    (pos == end).then_some(v)
}

fn live(recs: &[(u64, u8, u8)]) -> u32 {
    recs.iter().filter(|r| r.2 != 0).map(|r| u32::from(r.1)).sum()
}

fn oldest_to_kill(recs: &[(u64, u8, u8)], keep: u32) -> (Vec<u64>, u32) {
    let mut left = live(recs);
    let mut kill = Vec::new();
    for &(at, size, ty) in recs.iter().rev() {
        if left <= keep {
            break;
        }
        if ty != 0 {
            kill.push(at);
            left -= u32::from(size);
        }
    }
    (kill, left)
}

fn plan(t: &RecordSetGuard, h: &Head, rd: impl Fn(u64) -> [u8; 16]) -> Result<Option<Vec<u64>>, ()> {
    if u32::from(h.used) + PUSH <= NEAR {
        return Ok(None);
    }
    let recs = records(t, h, rd).ok_or(())?;
    if live(&recs) + PUSH <= NEAR {
        return Ok(None);
    }
    Ok(Some(oldest_to_kill(&recs, KEEP).0))
}

unsafe fn head(t: &RecordSetGuard, c: u64) -> Head {
    // SAFETY: the caller's promise (`c` is a live record set on this thread).
    Head::from(t, &unsafe { std::ptr::read_volatile(c as *const [u8; 0x30]) })
}

fn record_bytes(at: u64) -> [u8; 16] {
    // SAFETY: inside the buffer of the set being pushed into on this thread.
    unsafe { std::ptr::read_volatile(at as *const [u8; 16]) }
}

fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

unsafe extern "C" fn pushing(regs: *mut larp_loader::callhook::Regs) {
    if BUSY.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    let Some(&(ref t, base)) = TABLE.get() else {
        return;
    };
    // SAFETY: the thunk passes its saved registers.
    let c = unsafe { (*regs).rcx };
    if c == 0 || c & 7 != 0 || c >= 1 << 47 {
        return;
    }
    // SAFETY: the set the title is pushing into on this thread.
    let h = unsafe { head(t, c) };
    let kill = match plan(t, &h, record_bytes) {
        Ok(Some(kill)) => kill,
        Ok(None) => return,
        Err(()) => {
            BROKEN.fetch_add(1, Relaxed);
            if BROKEN_TOLD.fetch_add(1, Relaxed) < 16 {
                tracing::warn!(
                    "record guard: set {c:#x} near the 16-bit limit but its records do not add up (left alone): count {} used {:#x} cap {:#x}",
                    h.count,
                    h.used,
                    h.cap
                );
            }
            return;
        }
    };
    let _ = BUSY.try_with(|b| b.set(true));
    // SAFETY: the title's own kill and compaction (their bytes compared at
    // install), on the pushing thread, on live records of this set and on the set.
    unsafe {
        let kill_fn: TitleFn = std::mem::transmute(base + t.kill.rva);
        let compact_fn: TitleFn = std::mem::transmute(base + t.compact.rva);
        for &at in &kill {
            kill_fn(at);
        }
        compact_fn(c);
    }
    let _ = BUSY.try_with(|b| b.set(false));
    // SAFETY: as above.
    let after = unsafe { head(t, c) };
    let ok = records(t, &after, record_bytes).is_some() && u32::from(after.used) + PUSH <= NEAR;
    if !ok && AFTER_BAD.fetch_add(1, Relaxed) < 16 {
        tracing::warn!(
            "record guard: set {c:#x} after the remedy does not add up or is still near the limit: count {} used {:#x} cap {:#x} (before: count {} used {:#x} cap {:#x})",
            after.count,
            after.used,
            after.cap,
            h.count,
            h.used,
            h.cap
        );
    }
    let n = PREVENTED.fetch_add(1, Relaxed) + 1;
    let killed = KILLED.fetch_add(kill.len() as u64, Relaxed) + kill.len() as u64;
    let now = now_ms() + 1;
    let last = LAST_LINE.load(Relaxed);
    if (last == 0 || now >= last + LINE_EVERY_MS)
        && LAST_LINE.compare_exchange(last, now, Relaxed, Relaxed).is_ok()
    {
        tracing::warn!(
            "record guard: {n} record-set overflows prevented so far ({killed} oldest records dropped; sets left alone {}, remedies that did not add up {} (must be 0)); this one: set {c:#x} count {} used {:#x} -> count {} used {:#x}",
            BROKEN.load(Relaxed),
            AFTER_BAD.load(Relaxed),
            h.count,
            h.used,
            after.count,
            after.used
        );
    }
}

fn differences(t: &RecordSetGuard, base: usize) -> Vec<String> {
    let mut places = vec![
        ("pusher", t.pusher.rva, t.pusher.entry),
        ("pusher call", t.pusher_call.rva, &t.pusher_call.bytes[..]),
    ];
    for (what, code) in [
        ("pusher body", &t.pusher_body),
        ("kill", &t.kill),
        ("kill clear", &t.kill_clear),
        ("kill release", &t.kill_release),
        ("compaction", &t.compact),
        ("grow's 16-bit store", &t.grow_cap_store),
        ("dedup's keep", &t.dedup_keep),
    ] {
        places.push((what, code.rva, code.bytes));
    }
    let mut bad = Vec::new();
    for (what, rva, want) in places {
        // SAFETY: the table is for this exact image (its hash), mapped at `base`.
        let got = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, want.len()) };
        if got != want {
            bad.push(format!("{what} at title+{rva:#x}: {got:02x?}, expected {want:02x?}"));
        }
    }
    bad
}

/// Hooks the entry of the title's type-0x1A pusher with the fail-closed guard,
/// verifying every relied-on byte sequence first. Call once before title entry.
pub(crate) fn install(blake3_hex: &str, base: usize) {
    const WITHOUT: &str = "a record set past 0xFFE0 bytes writes below its buffer";
    let Some(t) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.record_set_guard) else {
        tracing::warn!("hook: none for this build (record guard): {WITHOUT}");
        return;
    };
    let bad = differences(&t, base);
    if !bad.is_empty() {
        tracing::warn!("hook: record guard not placed, the image differs: {}; {WITHOUT}", bad.join("; "));
        return;
    }
    let _ = TABLE.set((t, base));
    let _ = START.get_or_init(Instant::now);
    let f = &t.pusher;
    // SAFETY: the table is for this exact image (its hash), mapped at `base`,
    // and no title code runs yet; `hook_entry` compares the prologue.
    if let Err(e) = unsafe { larp_loader::callhook::hook_entry(base + f.rva, f.entry, pushing) } {
        tracing::warn!("hook: record guard at title+{:#x} not placed: {e}; {WITHOUT}", f.rva);
        return;
    }
    tracing::info!(
        "hook: record guard active at type-0x1a pusher title+{:#x}; a push past {NEAR:#x} live bytes drops oldest records to {KEEP:#x} and compacts",
        f.rva
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> RecordSetGuard {
        larp_game::hooks::hooks(larp_game::hooks::RETAIL_BLAKE3)
            .and_then(|h| h.record_set_guard)
            .expect("the build's record_set_guard entry")
    }

    fn set(n: usize, cap: u16) -> (Vec<u8>, Head) {
        let mut buf = vec![0u8; usize::from(cap)];
        let used = n * 0x30;
        let start = usize::from(cap) - used;
        for i in 0..n {
            buf[start + i * 0x30 + 0xE] = 0x30;
            buf[start + i * 0x30 + 0xF] = 0x1A;
        }
        (buf, Head { base: 0x10_0000, count: n as u16, used: used as u16, cap })
    }

    fn rd(buf: &[u8], base: u64) -> impl Fn(u64) -> [u8; 16] + '_ {
        move |at| {
            let o = (at - base) as usize;
            buf[o..o + 16].try_into().unwrap()
        }
    }

    #[test]
    fn the_header_is_read_where_the_table_says() {
        let mut b = [0u8; 0x30];
        b[8..16].copy_from_slice(&0x1234_5678_9ABCu64.to_le_bytes());
        b[0x24..0x2A].copy_from_slice(&[3, 0, 0x90, 0, 0xE0, 0]);
        assert_eq!(
            Head::from(&table(), &b),
            Head { base: 0x1234_5678_9ABC, count: 3, used: 0x90, cap: 0xE0 }
        );
    }

    #[test]
    fn a_set_under_the_limit_is_left_alone() {
        let t = table();
        let (buf, h) = set(1000, 0xFFE0);
        assert_eq!(plan(&t, &h, rd(&buf, h.base)), Ok(None));
    }

    #[test]
    fn a_full_set_loses_its_oldest_half() {
        let t = table();
        let (buf, h) = set(1364, 0xFFE0);
        let recs = records(&t, &h, rd(&buf, h.base)).unwrap();
        let kill = plan(&t, &h, rd(&buf, h.base)).unwrap().unwrap();
        let (_, left) = oldest_to_kill(&recs, KEEP);
        assert!(left <= KEEP && left + 0x30 > KEEP);
        assert_eq!(kill[0], recs.last().unwrap().0, "the oldest first");
        assert_eq!(kill.len() + (left / 0x30) as usize, 1364);
    }

    #[test]
    fn dead_records_are_left_to_the_title() {
        let t = table();
        let (mut buf, h) = set(1364, 0xFFE0);
        let start = 0xFFE0 - 1364 * 0x30;
        for i in 0..700 {
            buf[start + i * 0x30 + 0xF] = 0;
        }
        assert_eq!(plan(&t, &h, rd(&buf, h.base)), Ok(None));
    }

    #[test]
    fn a_set_that_does_not_add_up_is_refused() {
        let t = table();
        let (mut buf, h) = set(1364, 0xFFE0);
        buf[0xFFE0 - 1364 * 0x30 + 0x30 + 0xE] = 0x08;
        assert_eq!(plan(&t, &h, rd(&buf, h.base)), Err(()));
        let (buf, mut h) = set(10, 0x200);
        h.count = 11;
        assert!(records(&t, &h, rd(&buf, h.base)).is_none());
    }
}
