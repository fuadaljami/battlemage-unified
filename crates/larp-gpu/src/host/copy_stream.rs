//! Stream a single run directly when the input already proves its order and disjointness.

/// Destination and source identity, byte offsets, length and accounting class.
pub(super) type Info = (usize, usize, u64, u64, u64, usize);

pub(super) enum Runs {
    Direct(usize),
    Indexed(Vec<Vec<usize>>),
}

// If already in emission order and disjoint, the input itself is the sole run.
// The destination offset must still increase across source changes.
fn linear(n: usize, info: &impl Fn(usize) -> Info) -> bool {
    let mut prev = None;
    for i in 0..n {
        let (dst, src, at, _, len, _) = info(i);
        let Some(end) = at.checked_add(len) else {
            return false;
        };
        if len == 0 || prev.is_some_and(|(d, s, e)| dst < d || (dst == d && (src < s || at < e))) {
            return false;
        }
        prev = Some((dst, src, end));
    }
    n != 0
}

pub(super) fn prepare(
    n: usize,
    info: impl Fn(usize) -> Info,
    fallback: impl FnOnce() -> Vec<Vec<usize>>,
) -> Runs {
    if linear(n, &info) {
        Runs::Direct(n)
    } else {
        Runs::Indexed(fallback())
    }
}

/// A large batch often writes mostly to the fed heap, even when
/// writes to that heap also appear among the other destinations.
/// Sort just (offset, original index) for its writes, keeping the others
/// in the front of the same array. The full range is restored before any
/// coverage or barrier decisions. The caller has filled the original
/// indices in input order and reads lengths from the same immutable batch.
/// False leaves the input intact for the ordinary sort.
pub(super) fn sort_dominant(
    items: &mut [(usize, u64, u64, u32)],
    scratch: &mut Vec<u64>,
    get: &impl Fn(usize) -> (usize, u64, u64),
) -> bool {
    let n = items.len();
    // Bound retained scratch and leave 16 bits for every original index.
    const LIMIT: usize = super::KEEP_BYTES / std::mem::size_of::<u64>();
    if !(512..=LIMIT.min(u16::MAX as usize)).contains(&n) {
        return false;
    }
    // These samples only reject unlikely batches. Count every destination
    // and check every offset fits the remaining 48 bits before compacting.
    let dst = items[n / 2].0;
    if items[n / 4].0 != dst || items[n * 3 / 4].0 != dst {
        return false;
    }
    let mut other = 0;
    for &(to, at, _, _) in items.iter() {
        other += usize::from(to != dst);
        if at >> 48 != 0 || other > n / 4 {
            return false;
        }
    }
    scratch.clear();
    // Round up once so a rising write count does not grow scratch one key at a time.
    scratch.reserve_exact((n - other).next_power_of_two());
    let mut head = 0;
    for i in 0..n {
        let (to, at, _, index) = items[i];
        if to == dst {
            scratch.push((at << 16) | u64::from(index));
        } else {
            items[head] = items[i];
            head += 1;
        }
    }
    scratch.sort_unstable();
    items[..head].sort_unstable_by_key(|x| (x.0, x.1));
    let first = items[..head].partition_point(|x| x.0 < dst);
    // Move the larger destination IDs to the back, leaving exactly the
    // space needed for all writes to dst, including any repeated offsets.
    let end = first + scratch.len();
    items.copy_within(first..head, end);
    for (item, &key) in items[first..end].iter_mut().zip(scratch.iter()) {
        let i = (key & u64::from(u16::MAX)) as u32;
        let at = key >> 16;
        let len = get(i as usize).2;
        *item = (dst, at, at.saturating_add(len), i);
    }
    true
}

impl Runs {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Direct(_) => 1,
            Self::Indexed(r) => r.len(),
        }
    }
    pub(super) fn emit(
        &mut self,
        k: usize,
        info: impl Fn(usize) -> Info,
        batch: bool,
        copy: impl FnMut(usize, u64),
    ) {
        match self {
            Self::Direct(n) => send(0..*n, info, batch, copy),
            Self::Indexed(r) => emit(&mut r[k], info, batch, copy),
        }
    }
}

fn emit(
    run: &mut [usize],
    info: impl Fn(usize) -> Info,
    batch: bool,
    copy: impl FnMut(usize, u64),
) {
    if batch && run.len() > 1 {
        run.sort_unstable_by_key(|&i| {
            let c = info(i);
            (c.0, c.1, c.2)
        });
    }
    send(run.iter().copied(), info, batch, copy);
}

// Fold adjacent source and destination spans only within the same barrier
// interval and accounting class. Never read the next descriptor twice.
fn send(
    indices: impl Iterator<Item = usize>,
    info: impl Fn(usize) -> Info,
    batch: bool,
    mut copy: impl FnMut(usize, u64),
) {
    if !batch {
        for i in indices {
            copy(i, info(i).4)
        }
        return;
    }
    let mut it = indices;
    let Some(mut first) = it.next() else { return };
    let mut current = info(first);
    for i in it {
        let next = info(i);
        let (dst, src, at, off, len, class) = current;
        if (dst, src, class) == (next.0, next.1, next.5)
            && at.checked_add(len) == Some(next.2)
            && off.checked_add(len) == Some(next.3)
            && let Some(total) = len.checked_add(next.4)
        {
            current.4 = total;
        } else {
            copy(first, len);
            first = i;
            current = next;
        }
    }
    copy(first, current.4);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sequence(v: &[Info], fast: bool, batch: bool) -> Vec<Vec<(usize, u64)>> {
        let fallback = || super::super::copy_runs_core(v.len(), |i| (v[i].0, v[i].2, v[i].4));
        let mut p = if fast {
            prepare(v.len(), |i| v[i], fallback)
        } else {
            Runs::Indexed(fallback())
        };
        (0..p.len())
            .map(|k| {
                let mut ops = vec![];
                p.emit(k, |i| v[i], batch, |i, n| ops.push((i, n)));
                ops
            })
            .collect()
    }

    #[test]
    fn direct_only_for_disjoint_writes_in_emission_order() {
        let mut v = vec![
            (1, 1, 0, 0, 4, 0),
            (1, 1, 4, 4, 4, 0),
            (1, 1, 8, 8, 4, 1),
            (2, 1, 0, 0, 4, 0),
        ];
        assert!(linear(v.len(), &|i| v[i]));
        assert_eq!(sequence(&v, true, true), [vec![(0, 8), (2, 4), (3, 4)]]);
        assert_eq!(sequence(&v, true, false), sequence(&v, false, false));
        for bad in [
            (1, 1, 3, 4, 4, 0),
            (1, 0, 4, 4, 4, 0),
            (0, 1, 4, 4, 4, 0),
            (1, 1, 4, 4, 0, 0),
            (1, 1, u64::MAX, 4, 4, 0),
        ] {
            v[1] = bad;
            assert!(!linear(v.len(), &|i| v[i]));
        }
        assert_eq!(prepare(0, |_| unreachable!(), Vec::new).len(), 0);
    }

    #[test]
    fn direct_and_indexed_emission_agree() {
        let mut seed = 391u64;
        for trial in 0..1200 {
            let mut v = vec![];
            for i in 0..trial % 97 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let d = (seed >> 60) as usize % 3;
                let pos = match trial % 4 {
                    0 => i * 8,
                    1 => ((seed >> 30) % 4) * 7,
                    2 => 0,
                    _ => (seed >> 31) % 48,
                };
                let len = if trial % 4 == 3 { 1 + seed % 20 } else { 7 };
                v.push((d, 2, pos, i * 32, len, i as usize % 2));
            }
            for batch in [false, true] {
                assert_eq!(sequence(&v, true, batch), sequence(&v, false, batch));
            }
        }
    }

    #[test]
    fn direct_emission_preserves_order_and_source_gaps() {
        let mut v = Vec::new();
        for i in 0..512u64 {
            v.push((
                (i / 128) as usize,
                (i / 32) as usize,
                i * 4,
                i * 4 + i / 7,
                4,
                (i / 9) as usize % 2,
            ));
        }
        assert!(linear(v.len(), &|i| v[i]));
        for batch in [false, true] {
            assert_eq!(sequence(&v, true, batch), sequence(&v, false, batch));
        }
        // A source change does not allow overlap in the same destination.
        v[32].2 = v[31].2;
        assert!(!linear(v.len(), &|i| v[i]));
    }

    #[test]
    fn compact_sort_keeps_full_lengths_ties_and_barriers_for_interleaved_writes() {
        let mut input: Vec<Info> = (0..1024u64)
            .map(|i| {
                let dst = match i % 32 {
                    1 => 0,
                    3 => usize::MAX,
                    _ => 42,
                };
                (dst, (i % 7) as usize, (i * 317 % 1024) * 256, i * 64, 128, 0)
            })
            .collect();
        input.extend_from_within(..61);
        input.extend([
            (42, 1, 32, 0, 129, 1),
            (42, 2, 32, 0, 100, 0),
            (42, 3, (1 << 48) - 1, 0, 131073, 1),
        ]);
        let mut scratch = Vec::new();
        for (at, compact) in [((1 << 48) - 1, true), (1 << 48, false), (u64::MAX - 1, false)] {
            input.last_mut().unwrap().2 = at;
            let get = |i: usize| (input[i].0, input[i].2, input[i].4);
            let before: Vec<_> = input.iter().enumerate()
                .map(|(i, &(d, _, a, _, len, _))| (d, a, a.saturating_add(len), i as u32))
                .collect();
            let mut items = before.clone();
            assert_eq!(sort_dominant(&mut items, &mut scratch, &get), compact);
            if compact {
                assert!(items.is_sorted_by_key(|x| (x.0, x.1)));
                items.sort_unstable_by_key(|x| x.3);
            }
            assert_eq!(items, before);
            assert_eq!(sequence(&input, true, true), sequence(&input, false, true));
        }
    }
}

#[test]
fn two_reversed_adjacent_copies_coalesce() {
    let mut copies = Vec::new();
    emit(&mut [1, 0], |i| (1, 2, i as u64 * 64, i as u64 * 64, 64, 0), true, |i, len| copies.push((i, len)));
    assert_eq!(copies, [(0, 128)]);
}
