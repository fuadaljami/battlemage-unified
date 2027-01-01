use super::*;

struct UnmadeGuard(Vec<usize>);

impl UnmadeGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn mark(&mut self, hosted: &Arc<Hosted>) {
        let ptr = Arc::as_ptr(hosted) as usize;
        TEST_UNMADE.with(|set| {
            set.borrow_mut().insert(ptr);
        });
        self.0.push(ptr);
    }
}

impl Drop for UnmadeGuard {
    fn drop(&mut self) {
        TEST_UNMADE.with(|set| {
            let mut s = set.borrow_mut();
            for ptr in &self.0 {
                s.remove(ptr);
            }
        });
    }
}

fn desc_2d(mips: u32, slices: u32, samples: u32) -> [u32; 14] {
    [3, 0, 0, 0, 64, 0, 64, (mips << 16) | slices, 28, samples, 0, 1, 0, 0]
}

fn desc_3d(mips: u32, depth: u32, layout: u32) -> [u32; 14] {
    [4, 0, 0, 0, 64, 0, 64, (mips << 16) | depth, 28, 1, 0, layout, 0, 0]
}

fn make_record(desc: [u32; 14], first: u32, content: Option<Content>) -> Record {
    let range = Range {
        kind: Kind::InPlace,
        texinfo: 0x1000,
        class: 1,
        desc,
        first,
        size: 1 << 20,
        cpu_read: false,
        shifted: false,
        content,
    };
    let key = crate::resource::placed_desc_key(&desc);
    Record {
        range,
        key,
        shown: None,
        shown_name: None,
        shown_whole: false,
        shown_hashes: None,
        target: first,
        changes: VecDeque::new(),
        next_change: 0,
        mutation_epoch: next_mutation_epoch(),
        short: 0,
        cpu_slices: BTreeMap::new(),
        cpu_image: None,
        loaded: None,
        demand_frame: 0,
        return_eligible_seq: 0,
    }
}

fn open_initial(store: &mut Store, r: &mut Record) {
    let mips = levels_of(r);
    let first = r.range.first;
    open_change(store, r, first, (first, mips.max(first)), false);
}

fn step_set_levels(store: &mut Store, r: &mut Record, first: u32) -> Option<u32> {
    let before = r.target;
    let repair = repair_end(r, first, before);
    let new_end = repair.unwrap_or_else(|| before.max(first));
    open_change(store, r, first, (first, new_end), repair.is_some());
    if let Some(c) = r.changes.back_mut() {
        if c.found || c.shape.is_none() || c.hosted.is_none() {
            c.new = (first, before.max(first));
            c.again = false;
            return None;
        }
        if repair.is_some() {
            return repair;
        }
    }
    None
}

fn finish_change(
    store: &mut Store,
    handle: u64,
    r: &mut Record,
    id: u64,
    pieces: &[(u32, u32)],
    lost: bool,
) -> (Vec<Weak<Hosted>>, Vec<Arc<Hosted>>) {
    if let Some(c) = r.changes.iter_mut().find(|c| c.id == id) {
        if lost {
            c.lost = true;
        }
        mark_pieces(&mut c.done, pieces.iter().copied());
        c.issued = true;
        c.open = 0;
    }
    let mut ahead = Vec::new();
    let mut evicted = Vec::new();
    advance(store, handle, r, &mut ahead, &mut evicted);
    (ahead, evicted)
}

fn pieces_range(levels: std::ops::Range<u32>, slices: u32) -> Vec<(u32, u32)> {
    levels
        .flat_map(|l| (0..slices).map(move |s| (l, s)))
        .collect()
}

#[test]
fn failed_growth_retains_coarse_chain_and_repairs_on_next_growth() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x101;
    let mut r = make_record(desc_2d(6, 1, 1), 3, Some(Content { path: 1, index: 1 }));
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(3..6, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    assert!(r.shown_whole);
    let coarse = r.shown.as_ref().unwrap().2.clone();

    // Growth 3 -> 2 fails (read lost). Coarse chain at 3 must be retained.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let id1 = r.changes.back().unwrap().id;
    let (ahead1, evicted1) = finish_change(&mut store, handle, &mut r, id1, &[], true);
    assert!(ahead1.is_empty(), "discarded growth must not emit Shows or Copy ops");
    assert_eq!(evicted1.len(), 1);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    assert!(Arc::ptr_eq(&r.shown.as_ref().unwrap().2, &coarse));
    assert!(r.shown_whole);
    assert_eq!(r.short, 0, "non-repair failed growth does not burn repair budget");

    // Next growth 2 -> 1 repairs [1, 3) and restores a whole chain at 1.
    assert_eq!(step_set_levels(&mut store, &mut r, 1), Some(3));
    assert!(r.changes.back().unwrap().again);
    assert_eq!(r.changes.back().unwrap().new, (1, 3));
    let id2 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id2, &pieces_range(1..3, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(1));
    assert!(r.shown_whole);
    assert_eq!(r.short, 0);
    crate::texevents::handle_released(handle);
}

#[test]
fn initial_partial_fallback_is_flagged_incomplete_and_repaired_on_growth() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x102;
    let mut r = make_record(desc_2d(6, 1, 1), 3, Some(Content { path: 2, index: 1 }));
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    // Level 3 is missing; levels 4..6 landed. First-partial fallback must still show.
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(4..6, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    assert!(!r.shown_whole);
    assert!(r.shown_name.is_none(), "incomplete fallback must not enter store");

    // Next growth 3 -> 2 must expand to full layout end (6) to repair the initial gap.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), Some(6));
    let id1 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id1, &pieces_range(2..6, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(2));
    assert!(r.shown_whole);
    assert!(r.shown_name.is_some());
    crate::texevents::handle_released(handle);
}

#[test]
fn same_level_retry_after_insufficient_drop_repairs_missing_levels() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x103;
    let mut r = make_record(desc_2d(6, 1, 1), 4, None);
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(4..6, 1), false);

    // Grow 4 -> 2 fails; coarse 4 retained.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let id1 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id1, &[], true);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(4));

    // Drop 2 -> 3 is STILL finer than shown (4): drop returns None and is discarded.
    assert_eq!(step_set_levels(&mut store, &mut r, 3), None);
    let id2 = r.changes.back().unwrap().id;
    let (ahead_drop, _) = finish_change(&mut store, handle, &mut r, id2, &[], false);
    assert!(ahead_drop.is_empty(), "drop still finer than shown must retain good coarse chain");
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(4));

    // Same-level retry 3 -> 2 now expands to 4 and repairs [2, 4).
    assert_eq!(step_set_levels(&mut store, &mut r, 2), Some(4));
    let id3 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id3, &pieces_range(2..4, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(2));
    assert!(r.shown_whole);
    crate::texevents::handle_released(handle);
}

#[test]
fn in_flight_failure_before_and_after_successor_opens() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x104;
    let mut r = make_record(desc_2d(6, 1, 1), 4, None);
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(4..6, 1), false);

    // Case A: c1 (4 -> 3) stays open, c2 (3 -> 2) fails while queued behind c1,
    // BEFORE successor c3 (2 -> 1) opens.
    assert_eq!(step_set_levels(&mut store, &mut r, 3), None);
    let c1 = r.changes.back().unwrap().id;
    r.changes.back_mut().unwrap().open = 1;
    r.changes.back_mut().unwrap().issued = true;

    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let c2 = r.changes.back().unwrap().id;
    {
        let ch = r.changes.back_mut().unwrap();
        ch.lost = true;
        ch.issued = true;
        ch.open = 0;
    }

    // c3 opens: folds c1 (expected whole at 3) and discounts lost c2 -> repairs to 3!
    assert_eq!(step_set_levels(&mut store, &mut r, 1), Some(3));
    let c3 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, c1, &pieces_range(3..4, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    // c2 already had issued=true, open=0 -> advance popped and discarded it behind c1.
    assert!(r.changes.iter().all(|c| c.id != c2));
    finish_change(&mut store, handle, &mut r, c3, &pieces_range(1..3, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(1));
    assert!(r.shown_whole);

    // Case B: failure AFTER successor opens.
    let mut r2 = make_record(desc_2d(6, 1, 1), 4, None);
    open_initial(&mut store, &mut r2);
    let init = r2.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r2, init, &pieces_range(4..6, 1), false);

    assert_eq!(step_set_levels(&mut store, &mut r2, 2), None);
    let first_growth = r2.changes.back().unwrap().id;
    r2.changes.back_mut().unwrap().open = 1;
    r2.changes.back_mut().unwrap().issued = true;

    // Successor opens while first_growth is still optimistically in flight -> no repair yet.
    assert_eq!(step_set_levels(&mut store, &mut r2, 1), None);
    let succ = r2.changes.back().unwrap().id;
    // Now first_growth fails, then succ lands only level 1 -> both discarded, coarse 4 kept.
    finish_change(&mut store, handle, &mut r2, first_growth, &[], true);
    finish_change(&mut store, handle, &mut r2, succ, &pieces_range(1..2, 1), false);
    assert_eq!(r2.shown.as_ref().map(|(f, ..)| *f), Some(4));
    assert!(r2.shown_whole);

    // Next growth to 0 repairs full gap [0, 4).
    assert_eq!(step_set_levels(&mut store, &mut r2, 0), Some(4));
    let fix = r2.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r2, fix, &pieces_range(0..4, 1), false);
    assert_eq!(r2.shown.as_ref().map(|(f, ..)| *f), Some(0));
    assert!(r2.shown_whole);
    crate::texevents::handle_released(handle);
}

#[test]
fn multi_slice_missing_one_slice_retains_coarse_and_repairs_all_slices() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x105;
    let mut r = make_record(desc_2d(6, 6, 1), 3, None);
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(3..6, 6), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    assert!(r.shown_whole);

    // Growth 3 -> 2 lands only 5 of 6 slices (slice 5 missing) -> discarded!
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let id1 = r.changes.back().unwrap().id;
    let partial_slices: Vec<(u32, u32)> = (0..5).map(|s| (2, s)).collect();
    finish_change(&mut store, handle, &mut r, id1, &partial_slices, false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));
    assert!(r.shown_whole);

    // Also test issued+closed missing slice while queued behind another change.
    assert_eq!(step_set_levels(&mut store, &mut r, 1), Some(3));
    let id2 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id2, &pieces_range(1..3, 6), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(1));
    assert!(r.shown_whole);
    crate::texevents::handle_released(handle);
}

#[test]
fn refused_found_and_unmade_hosts_never_count_as_whole_and_balance_users() {
    let mut store = Store::default();
    let mut unmade = UnmadeGuard::new();
    let handle = HANDLE | (1 << 24) | 0x106;
    let content = Content { path: 6, index: 1 };
    let mut r = make_record(desc_2d(6, 1, 1), 3, Some(content));
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(3..6, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3));

    // Seed store with a whole entry at first = 2 that later becomes unmade.
    let name2 = Name { path: 6, index: 1, first: 2 };
    let shape2 = crate::texevents::handle_shape(&r.key, 2).unwrap();
    let hosted2 = Hosted::for_handle(&shape2).unwrap();
    let mut evicted = Vec::new();
    assert!(store.enter(name2, r.key, &hosted2, None, &mut evicted));
    assert_eq!(store.by_name[&name2].users, 1);

    // Growth 3 -> 2 hits the store (users: 1 -> 2), skips repair.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    assert!(r.changes.back().unwrap().found);
    assert_eq!(store.by_name[&name2].users, 2);

    // Late GPU allocation refusal marks `hosted2` unmade before completion.
    unmade.mark(&hosted2);
    let id1 = r.changes.back().unwrap().id;
    let (ahead1, _) = finish_change(&mut store, handle, &mut r, id1, &[], false);
    assert!(ahead1.is_empty(), "refused store hit must not exchange");
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(3), "good coarse chain retained");
    assert_eq!(store.by_name[&name2].users, 1, "refused store hit must balance its user count");

    // Subsequent store lookup for unmade `name2` is refused at Store::find.
    assert!(store.find(name2, &r.key, r.range.texinfo).is_none());

    // Mark `r.shown` itself unmade -> next growth must not treat it as whole (expands to 6).
    let shown_hosted = r.shown.as_ref().unwrap().2.clone();
    unmade.mark(&shown_hosted);
    assert_eq!(step_set_levels(&mut store, &mut r, 1), Some(6));
    let id2 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id2, &pieces_range(1..6, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(1));
    assert!(r.shown_whole);
    crate::texevents::handle_released(handle);
}

#[test]
fn thick_3d_and_msaa_only_repair_at_first_zero() {
    // 1. Thick 3D (`0x100 | SW_64KB_S(9)`) and thin 3D (`LINEAR` = 1).
    for (desc, expect_thick) in [(desc_3d(4, 4, 0x109), true), (desc_3d(4, 4, 1), false)] {
        let mut store = Store::default();
        let handle = HANDLE | (1 << 24) | 0x107;
        let mut r = make_record(desc, 2, None);
        let shape0 = crate::texevents::handle_shape(&r.key, 0).unwrap();
        assert_eq!(shape0.layout().thick, expect_thick);
        assert!(whole_only_layout(shape0.layout()));

        open_initial(&mut store, &mut r);
        let id0 = r.changes.back().unwrap().id;
        // Initial read fails -> nothing shown.
        finish_change(&mut store, handle, &mut r, id0, &[], true);

        // Growth to first = 1 (!= 0) must NOT attempt repair on thick/3D.
        assert_eq!(step_set_levels(&mut store, &mut r, 1), None);
        assert!(!r.changes.back().unwrap().again);
        let id1 = r.changes.back().unwrap().id;
        finish_change(&mut store, handle, &mut r, id1, &[], true);

        // Growth to first = 0 expands to full layout (4) so the read is whole from offset 0.
        assert_eq!(step_set_levels(&mut store, &mut r, 0), Some(4));
        assert!(r.changes.back().unwrap().again);
        let id2 = r.changes.back().unwrap().id;
        finish_change(&mut store, handle, &mut r, id2, &pieces_range(0..4, 1), false);
        assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(0));
        assert!(r.shown_whole);
        crate::texevents::handle_released(handle);
    }

    // 2. MSAA 2D (`samples = 4`, `mips = 1`): `whole_only_layout` is true; only `first == 0`
    //    can be whole, and repair never expands past the 1-mip layout.
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x117;
    let mut r = make_record(desc_2d(1, 1, 4), 1, None);
    let shape0 = crate::texevents::handle_shape(&r.key, 0).unwrap();
    assert_eq!(shape0.layout().desc.samples, 4);
    assert!(whole_only_layout(shape0.layout()));
    assert_eq!(expected_whole_first(&r, 1, true), 1);
    assert_eq!(step_set_levels(&mut store, &mut r, 0), None);
    let id_msaa = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_msaa, &pieces_range(0..1, 1), false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(0));
    assert!(r.shown_whole);
    assert_eq!(expected_whole_first(&r, 1, true), 0);
    crate::texevents::handle_released(handle);
}

#[test]
fn repair_cap_allows_at_most_two_failed_plus_outstanding_and_resets_only_on_sufficient_drop() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x108;
    let mut r = make_record(desc_2d(6, 1, 1), 5, None);
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(5..6, 1), false);

    // Initial failure 5 -> 4 creates gap (does not count as repair).
    assert_eq!(step_set_levels(&mut store, &mut r, 4), None);
    let id_fail = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_fail, &[], true);

    // Two concurrent pending repair attempts: 4 -> 3 (lost in flight), 3 -> 2 (pending).
    assert_eq!(step_set_levels(&mut store, &mut r, 3), Some(5));
    {
        let c = r.changes.back_mut().unwrap();
        c.open = 1;
        c.issued = true;
        c.lost = true;
    }
    assert_eq!(step_set_levels(&mut store, &mut r, 2), Some(5));
    {
        let c = r.changes.back_mut().unwrap();
        c.open = 1;
        c.issued = true;
        c.lost = true;
    }
    // 3rd repair while 2 are outstanding is capped!
    assert_eq!(step_set_levels(&mut store, &mut r, 1), None);
    assert!(!r.changes.back().unwrap().again);

    // Complete all three as failed: r.short becomes 2.
    let ids: Vec<u64> = r.changes.iter().map(|c| c.id).collect();
    for id in ids {
        finish_change(&mut store, handle, &mut r, id, &[], true);
    }
    assert_eq!(r.short, 2);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(5));

    // Insufficient drop (1 -> 3, still finer than shown 5) must NOT reset r.short.
    assert_eq!(step_set_levels(&mut store, &mut r, 3), None);
    let id_insuff = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_insuff, &[], false);
    assert_eq!(r.short, 2);
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let id_capped = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_capped, &[], true);
    assert_eq!(r.short, 2);

    // Sufficient drop (2 -> 5, matching whole shown 5) resets r.short = 0!
    assert_eq!(step_set_levels(&mut store, &mut r, 5), None);
    let id_suff = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_suff, &[], false);
    assert_eq!(r.short, 0);

    // Now a fresh gap can be repaired again.
    assert_eq!(step_set_levels(&mut store, &mut r, 4), None);
    let id_gap = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id_gap, &[], true);
    assert_eq!(step_set_levels(&mut store, &mut r, 3), Some(5));
    crate::texevents::handle_released(handle);
}

#[test]
fn store_hit_skips_repair_and_preserves_kept_check_range() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x109;
    let content = Content { path: 9, index: 1 };
    let mut r = make_record(desc_2d(6, 1, 1), 4, Some(content));
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(4..6, 1), false);

    // Failed growth 4 -> 2 creates a gap.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let id1 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id1, &[], true);

    // Put a complete texture for first = 1 into the store (with hashes for kept_check).
    let name1 = Name { path: 9, index: 1, first: 1 };
    let shape1 = crate::texevents::handle_shape(&r.key, 1).unwrap();
    let hosted1 = Hosted::for_handle(&shape1).unwrap();
    let mut hashes = Hashes::new();
    hashes.insert((1, 0), (0xdead_beef, Kind::InPlace, false));
    let mut evicted = Vec::new();
    assert!(store.enter(name1, r.key, &hosted1, Some(Arc::new(hashes)), &mut evicted));

    // Growth 2 -> 1 hits the store: must skip repair (returns None, again=false, new=(1,2) for kept_check).
    assert_eq!(step_set_levels(&mut store, &mut r, 1), None);
    let c = r.changes.back().unwrap();
    assert!(c.found);
    assert!(!c.again);
    assert_eq!(c.new, (1, 2));
    assert!(c.found_hashes.is_some());
    let id2 = c.id;
    finish_change(&mut store, handle, &mut r, id2, &[], false);
    assert_eq!(r.shown.as_ref().map(|(f, ..)| *f), Some(1));
    assert!(r.shown_whole);
    assert_eq!(r.short, 0);
    crate::texevents::handle_released(handle);
}

#[test]
fn release_during_repair_cannot_revive_slot() {
    let range = Range {
        kind: Kind::InPlace,
        texinfo: 0x2000,
        class: 1,
        desc: desc_2d(6, 1, 1),
        first: 4,
        size: 1 << 20,
        cpu_read: false,
        shifted: false,
        content: Some(Content { path: 11, index: 1 }),
    };
    let h1 = hand_out(&range);
    // Complete initial change with a failed read so a repair will be triggered on next growth.
    let p0 = read_into(h1, 0, 64);
    let d0 = destination(p0 as usize, 64);
    issued(h1);
    landed(d0, false);

    // Open repair growth 4 -> 2 with an in-flight read.
    let end = set_levels(h1, 2);
    assert_eq!(end, Some(6));
    let p1 = read_into(h1, 0, 64);
    let d1 = destination(p1 as usize, 64);
    issued(h1);
    assert!(reads_pending(h1));

    // Grab Weak<Hosted> of the in-flight repair target before releasing.
    let repair_weak = with_mips(|m| {
        let r = record(m, h1).unwrap();
        Arc::downgrade(r.changes.back().unwrap().hosted.as_ref().unwrap())
    });

    // Release while the repair read is still pending.
    release(h1);
    assert!(!reads_pending(h1));
    assert!(repair_weak.upgrade().is_none(), "in-flight repair Hosted must drop on release");

    // Reallocate a new handle (likely reusing the freed slot index with a bumped generation).
    let h2 = hand_out(&range);
    assert_ne!(h1, h2);

    // Drain any queued ops before landing the stale buffer.
    let _ = take();
    landed(d1, true);
    let (ops_after_stale, _) = take();
    assert!(
        !ops_after_stale.iter().any(|op| matches!(op, Op::Shows { handle, .. } if *handle == h1)),
        "late landing after release must never emit phantom Shows for stale handle"
    );
    // Releasing h1 again is a stale no-op (single free); h2 stays intact.
    release(h1);
    with_mips(|m| {
        assert!(record(m, h1).is_err());
        assert!(record(m, h2).is_ok());
    });
    release(h2);
    let _ = take();
}

#[test]
fn discarded_growth_balances_holds() {
    let mut store = Store::default();
    let handle = HANDLE | (1 << 24) | 0x10a;
    let content = Content { path: 12, index: 1 };
    let mut r = make_record(desc_2d(6, 1, 1), 3, Some(content));
    open_initial(&mut store, &mut r);
    let id0 = r.changes.back().unwrap().id;
    finish_change(&mut store, handle, &mut r, id0, &pieces_range(3..6, 1), false);

    let name3 = Name { path: 12, index: 1, first: 3 };
    assert_eq!(store.by_name[&name3].users, 1);

    // Open growth 3 -> 2, grab Weak to its candidate Hosted, then fail it.
    assert_eq!(step_set_levels(&mut store, &mut r, 2), None);
    let cand_id = r.changes.back().unwrap().id;
    let cand_weak = Arc::downgrade(r.changes.back().unwrap().hosted.as_ref().unwrap());
    let (ahead, mut evicted) = finish_change(&mut store, handle, &mut r, cand_id, &[], true);
    assert!(ahead.is_empty());
    assert_eq!(evicted.len(), 1);
    assert!(cand_weak.upgrade().is_some(), "discarded Hosted stays alive until dropped outside MIPS");
    evicted.clear();
    assert!(cand_weak.upgrade().is_none(), "discarded Hosted drops cleanly off-lock");

    // Store still holds exactly 1 user for name3, and 0 entries for name2.
    let name2 = Name { path: 12, index: 1, first: 2 };
    assert_eq!(store.by_name[&name3].users, 1);
    assert!(!store.by_name.contains_key(&name2));

    // Releasing the record balances the store hold back to 0 (and removes unmade test entry).
    let mut rel_evicted = Vec::new();
    let_go(&mut store, &r, &mut rel_evicted);
    assert!(!store.by_name.contains_key(&name3));
    assert_eq!(store.kept_bytes, 0);
    crate::texevents::handle_released(handle);
}
