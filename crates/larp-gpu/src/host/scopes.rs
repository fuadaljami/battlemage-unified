//! The ExecuteCommandLists calls inside a submission's existing fence groups.

#[derive(Default)]
pub(super) struct Scopes {
    named: super::FastMap<usize, bool>,
    cuts: Vec<usize>,
    unsorted: bool,
}

impl Scopes {
    fn push_cut(&mut self, cut: usize) {
        if self.cuts.last().is_some_and(|&prev| cut < prev) {
            self.unsorted = true;
        }
        self.cuts.push(cut);
    }

    pub(super) fn end(&mut self) {
        self.named.clear();
    }

    pub(super) fn title(
        &mut self,
        first: usize,
        named: impl IntoIterator<Item = (usize, [bool; 2]), IntoIter: Clone>,
    ) {
        let uses = named
            .into_iter()
            .map(|(copy, [before, after])| (copy, before, after));
        if crate::barriers::scope_cut(&mut self.named, uses) {
            self.push_cut(first);
        }
    }

    pub(super) fn copyback<T>(
        &mut self,
        lists: &mut Vec<T>,
        list: T,
        sources: &[(usize, bool, bool)],
    ) {
        if crate::barriers::scope_cut(&mut self.named, sources.iter().copied()) {
            self.push_cut(lists.len());
        }
        lists.push(list);
    }

    pub(super) fn execute<T>(&self, lists: &[T], base: usize, mut call: impl FnMut(&[T])) {
        let mut from = 0;
        let cuts = if !self.unsorted && self.cuts.len() > 16 {
            let start = self.cuts.partition_point(|&cut| cut <= base);
            &self.cuts[start..]
        } else {
            &self.cuts[..]
        };
        for &cut in cuts {
            let at = cut.saturating_sub(base).min(lists.len());
            if at > from {
                call(&lists[from..at]);
                from = at;
                if from == lists.len() {
                    break;
                }
            }
        }
        if from < lists.len() {
            call(&lists[from..]);
        }
    }
}

pub(super) fn fence_groups<T, E>(
    lists: &[T],
    ends: &[usize],
    mut send: impl FnMut(&[T], usize, bool) -> Result<u64, E>,
) -> Result<(Vec<u64>, u64), E> {
    let mut marks = Vec::with_capacity(ends.len());
    let mut start = 0;
    for &end in ends {
        marks.push(send(&lists[start..end], start, false)?);
        start = end;
    }
    Ok((marks, send(&lists[start..], start, true)?))
}

/// Executes a single fence group's `lists` (starting at submission index `base`),
/// inserting `on_wait` right before `split` when `wait_at` falls in `[base, base + lists.len())`.
pub(super) fn execute_group_with_wait<T>(
    group: &[T],
    base: usize,
    wait_at: &mut Option<usize>,
    mut on_wait: impl FnMut(),
    mut exec: impl FnMut(&[T], usize),
) {
    if let Some(split) = *wait_at
        && split >= base
        && split < base + group.len()
    {
        *wait_at = None;
        let rel = split - base;
        if rel > 0 {
            exec(&group[..rel], base);
        }
        on_wait();
        exec(&group[rel..], base + rel);
        return;
    }
    exec(group, base);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Event {
        Execute(Vec<&'static str>),
        Signal(u64),
    }

    fn submit(
        scopes: &Scopes,
        lists: &[&'static str],
        ends: &[usize],
    ) -> (Vec<Event>, Vec<u64>, u64) {
        let mut events = Vec::new();
        let mut fence = 40;
        let (marks, last) = fence_groups(lists, ends, |group, base, _last| {
            scopes.execute(group, base, |call| {
                events.push(Event::Execute(call.to_vec()))
            });
            fence += 1;
            events.push(Event::Signal(fence));
            Ok::<_, std::convert::Infallible>(fence)
        })
        .unwrap();
        (events, marks, last)
    }

    #[test]
    fn barriers_cut_a_shader_read_without_a_barrier_before_sync_none() {
        use Event::*;
        let mut scopes = Scopes::default();
        // Only the keys from HostList::uses; no title barrier in the first list.
        scopes.title(0, [(7, [false; 2])]);
        scopes.title(1, [(7, [true, false])]);
        assert_eq!(
            submit(&scopes, &["shader read", "from undefined"], &[]),
            (
                vec![
                    Execute(vec!["shader read"]),
                    Execute(vec!["from undefined"]),
                    Signal(41)
                ],
                vec![],
                41,
            )
        );
    }

    #[test]
    fn barriers_do_not_split_work_for_an_access_before_a_group_fence() {
        use Event::*;
        let mut scopes = Scopes::default();
        scopes.title(0, [(7, [false; 2])]);
        scopes.end();
        scopes.title(1, [(8, [false; 2])]);
        scopes.title(2, [(7, [true, false])]);
        assert_eq!(
            submit(&scopes, &["read", "unrelated", "from undefined"], &[1]),
            (
                vec![
                    Execute(vec!["read"]),
                    Signal(41),
                    Execute(vec!["unrelated", "from undefined"]),
                    Signal(42)
                ],
                vec![41],
                42,
            )
        );
    }

    #[test]
    fn barriers_cut_generated_copyback_after_discard_without_moving_fence_marks() {
        use Event::*;
        let mut lists = vec!["value write", "prelude", "discard"];
        let mut scopes = Scopes::default();
        scopes.title(1, [(7, [false, true])]);
        scopes.copyback(&mut lists, "readback", &[(7, true, true)]);
        // The late value write is marked immediately. Neither the cut before
        // the copy nor its return to UNDEFINED adds a signal of its own.
        assert_eq!(
            submit(&scopes, &lists, &[1]),
            (
                vec![
                    Execute(vec!["value write"]),
                    Signal(41),
                    Execute(vec!["prelude", "discard"]),
                    Execute(vec!["readback"]),
                    Signal(42)
                ],
                vec![41],
                42,
            )
        );
        // Synchronous, untimed: only the fence at the end of the submission.
        assert_eq!(
            submit(&scopes, &lists, &[]),
            (
                vec![
                    Execute(vec!["value write", "prelude", "discard"]),
                    Execute(vec!["readback"]),
                    Signal(41)
                ],
                vec![],
                41,
            )
        );
    }

    #[test]
    fn deferred_wait_splits_fence_group_and_preserves_scope_cuts_and_marks() {
        #[derive(Debug, PartialEq)]
        enum Ev {
            Exec(Vec<&'static str>),
            Wait,
            Signal(u64),
        }
        let run = |scopes: &Scopes, lists: &[&'static str], ends: &[usize], split: Option<usize>| {
            let events = std::cell::RefCell::new(Vec::new());
            let mut fence = 10u64;
            let mut wait_at = split;
            let (marks, last) = fence_groups(lists, ends, |group, base, _last| {
                execute_group_with_wait(
                    group,
                    base,
                    &mut wait_at,
                    || events.borrow_mut().push(Ev::Wait),
                    |chunk, chunk_base| {
                        scopes.execute(chunk, chunk_base, |call| events.borrow_mut().push(Ev::Exec(call.to_vec())));
                    },
                );
                fence += 1;
                events.borrow_mut().push(Ev::Signal(fence));
                Ok::<_, std::convert::Infallible>(fence)
            })
            .unwrap();
            assert_eq!(wait_at, None);
            (events.into_inner(), marks, last)
        };

        // Split inside a single group with a scope cut in the suffix.
        let mut scopes = Scopes::default();
        scopes.title(0, [(1, [false, false])]);
        scopes.title(1, [(2, [false, false])]);
        scopes.title(2, [(2, [true, false])]);
        assert_eq!(
            run(&scopes, &["a", "b", "c"], &[], Some(1)),
            (vec![Ev::Exec(vec!["a"]), Ev::Wait, Ev::Exec(vec!["b"]), Ev::Exec(vec!["c"]), Ev::Signal(11)], vec![], 11),
        );

        // Split on a fence-group boundary places the wait right after the earlier signal.
        let scopes = Scopes::default();
        assert_eq!(
            run(&scopes, &["a", "b", "c"], &[1], Some(1)),
            (
                vec![Ev::Exec(vec!["a"]), Ev::Signal(11), Ev::Wait, Ev::Exec(vec!["b", "c"]), Ev::Signal(12)],
                vec![11],
                12,
            ),
        );

        // Split inside the second fence group preserves both signals.
        assert_eq!(
            run(&scopes, &["a", "b", "c"], &[1], Some(2)),
            (
                vec![
                    Ev::Exec(vec!["a"]),
                    Ev::Signal(11),
                    Ev::Exec(vec!["b"]),
                    Ev::Wait,
                    Ev::Exec(vec!["c"]),
                    Ev::Signal(12),
                ],
                vec![11],
                12,
            ),
        );
    }

    #[test]
    fn cut_walk_matches_original_for_sorted_and_unsorted_groups() {
        fn reference_execute<T: Copy>(cuts: &[usize], lists: &[T], base: usize) -> Vec<Vec<T>> {
            let mut out = Vec::new();
            let mut from = 0;
            for &cut in cuts {
                let at = cut.saturating_sub(base).min(lists.len());
                if at > from {
                    out.push(lists[from..at].to_vec());
                    from = at;
                }
            }
            if from < lists.len() {
                out.push(lists[from..].to_vec());
            }
            out
        }

        let lists: Vec<usize> = (0..64).collect();
        let cases: &[(&str, Vec<usize>, bool)] = &[
            ("sorted_small", vec![0, 3, 7, 7, 15, 40], false),
            (
                "sorted_over_16",
                vec![0, 1, 2, 4, 4, 7, 9, 12, 16, 17, 18, 22, 25, 29, 31, 32, 35, 39, 44, 48, 55, 63, 70],
                false,
            ),
            ("unsorted_small", vec![12, 5, 20, 10, 30], true),
            (
                "unsorted_over_16",
                vec![2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32, 15, 40, 25, 50],
                true,
            ),
        ];

        for (label, cuts, expect_unsorted) in cases {
            let mut scopes = Scopes::default();
            for &cut in cuts {
                scopes.push_cut(cut);
            }
            assert_eq!(scopes.unsorted, *expect_unsorted, "{label}: unsorted flag mismatch");

            for &(base, len) in &[
                (0, 0),
                (0, 10),
                (0, 64),
                (15, 20),
                (16, 16),
                (30, 18),
                (50, 14),
                (64, 0),
            ] {
                let slice = &lists[base..base + len];
                let mut actual = Vec::new();
                scopes.execute(slice, base, |call| actual.push(call.to_vec()));
                let expected = reference_execute(cuts, slice, base);
                assert_eq!(
                    actual, expected,
                    "{label}: execute mismatch for base={base} len={len}"
                );
            }
        }
    }
}
