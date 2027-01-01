use std::cell::RefCell;
use std::fs;

use windows::Win32::Foundation::{E_ABORT, E_INVALIDARG};

use super::*;

const PSO: &str = "0123456789abcdef0123456789abcdef";
const A: WindowsIdentity = WindowsIdentity {
    adapter: [0xA1; 32],
    driver: 10,
    pix: false,
};
const BLOB_A: &[u8] = b"driver blob made by A";
const BLOB_B: &[u8] = b"driver blob made by B";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // The clock alone is not enough: tests that start on other threads
        // in the same tick got one folder, and the first to end deleted it
        // under the others (a blob read back as compiled). The count makes
        // each name this process's own.
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("larp-pso-test-{}-{nonce}-{seq}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Tests run on many threads, and each `Scratch` has to be its own: two
/// tests that start in the same clock tick must not share (and then delete)
/// one folder.
#[test]
fn scratch_folders_made_at_once_on_many_threads_are_all_different() {
    const THREADS: usize = 16;
    for _ in 0..50 {
        let start = std::sync::Barrier::new(THREADS);
        let paths: Vec<PathBuf> = std::thread::scope(|s| {
            let made: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        let scratch = Scratch::new();
                        let path = scratch.0.clone();
                        std::mem::forget(scratch);
                        path
                    })
                })
                .collect();
            made.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        for path in &unique {
            let _ = fs::remove_dir_all(path);
        }
        assert_eq!(unique.len(), paths.len(), "two scratch folders got one name");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call<T> {
    Accepted(T),
    Rejected(T),
    Compiled,
}

#[derive(Default)]
struct Driver(RefCell<Vec<Call<Vec<u8>>>>);

impl Driver {
    fn request(&self, store: &Store, own: &[u8], warmup: bool) -> bool {
        let (result, skipped) = unless_on_disk(warmup, || {
            pipeline_in(
                Some(store),
                PSO,
                "graphics",
                |cached| {
                    let mut calls = self.0.borrow_mut();
                    match cached {
                        Some(cached) if cached == own => {
                            calls.push(Call::Accepted(cached.to_vec()))
                        }
                        Some(cached) => {
                            calls.push(Call::Rejected(cached.to_vec()));
                            return Err(E_INVALIDARG.into());
                        }
                        None => calls.push(Call::Compiled),
                    }
                    Ok(Arc::<[u8]>::from(own))
                },
                |pso| Ok(pso.clone()),
            )
        });
        if skipped {
            assert_eq!(result.unwrap_err().code(), E_ABORT);
        } else {
            assert_eq!(&*result.unwrap(), own);
        }
        skipped
    }

    fn assert_calls(&self, expected: &[Call<&[u8]>]) {
        let calls = self.0.take();
        let actual: Vec<_> = calls
            .iter()
            .map(|call| match call {
                Call::Accepted(blob) => Call::Accepted(blob.as_slice()),
                Call::Rejected(blob) => Call::Rejected(blob.as_slice()),
                Call::Compiled => Call::Compiled,
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

/// The in-process retention cap tests give their stores: the default's,
/// whatever `LARP_PIPELINE_BLOBS_MEMORY_MB` says in the environment.
const CAP: u64 = RETAINED_MB_DEFAULT << 20;

fn disk(root: &Path, identity: WindowsIdentity) -> Store {
    Store::new(root, Scope::NativeWindows(Some(identity)), CAP)
}

fn entry(store: &Store) -> PathBuf {
    path_of(store.entries.as_deref().unwrap(), PSO)
}

/// How long the writer may take to finish a store's entries before the
/// test calls it hung. Only a guard against a hang: the writer is one
/// thread below normal priority behind every test's entries, which a
/// loaded runner has taken more than 5 s to reach, so no test asserts how
/// soon an entry is written.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Waits until the writer has finished with every entry `store` gave it
/// (it takes each off `store.pending` once written, or once its write
/// failed), then asserts that the entry on disk is `blob`.
fn await_persistence(store: &Store, blob: &[u8]) {
    let path = entry(store);
    let began = Instant::now();
    while !store.pending.is_empty() {
        assert!(
            began.elapsed() < HANG_GUARD,
            "the writer still had {path:?} after {HANG_GUARD:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let bytes = [header(blob).as_slice(), blob].concat();
    assert!(
        fs::read(&path).is_ok_and(|actual| actual == bytes),
        "entry did not reach disk: {path:?}"
    );
}

#[test]
fn resident_warmup_materializes_a_graphics_blob_that_default_warmup_skips() {
    use super::super::make::Pending;

    let scratch = Scratch::new();
    let driver = Driver::default();
    let first_run = disk(&scratch.0, A);
    assert!(!driver.request(&first_run, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&first_run, BLOB_A);
    drop(first_run);

    let store = disk(&scratch.0, A);
    let default = Pending::new(Vec::new(), None);
    assert!(driver.request(&store, BLOB_A, default.needs_blob_only(false)));
    driver.assert_calls(&[]);
    assert!(default.release_if_unasked(false));

    let resident = Pending::new(Vec::new(), None);
    assert!(!driver.request(&store, BLOB_A, resident.needs_blob_only(true)));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert!(!resident.release_if_unasked(true));
}

fn a_b_a(identity_b: WindowsIdentity) {
    let scratch = Scratch::new();
    let driver = Driver::default();

    let a = disk(&scratch.0, A);
    assert!(
        !driver.request(&a, BLOB_A, true),
        "A's initial warmup must miss"
    );
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let b = disk(&scratch.0, identity_b);
    assert!(
        !b.on_disk(PSO),
        "A's on-disk blob must not be a warmup hit for B"
    );
    assert!(!driver.request(&b, BLOB_B, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&b, BLOB_B);
    drop(b);

    // Reopen with empty in-memory queues. Both entries must survive on disk.
    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    for (store, blob) in [(&a, BLOB_A), (&b, BLOB_B)] {
        assert!(
            driver.request(store, blob, true),
            "warmup must find this configuration's file"
        );
        driver.assert_calls(&[]);
        assert!(!driver.request(store, blob, false));
        driver.assert_calls(&[Call::Accepted(blob)]);
    }
}

#[test]
fn adapter_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity {
        adapter: [0xB2; 32],
        ..A
    });
}

#[test]
fn driver_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { driver: 20, ..A });
}

#[test]
fn pix_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { pix: true, ..A });
}

#[test]
fn legacy_windows_blobs_are_ignored_and_incomplete_identity_reuses_only_memory() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let legacy_blobs = [
        ("blobs", b"legacy default blob".as_slice()),
        ("blobs-pix", b"legacy PIX blob".as_slice()),
    ];
    for (folder, blob) in legacy_blobs {
        write(&scratch.0.join(folder), PSO, blob, false);
    }

    let memory = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(memory.entries.is_none());
    assert!(!driver.request(&memory, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(driver.request(&memory, BLOB_A, true));
    assert!(!driver.request(&memory, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    drop(memory);

    let next_process = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(!next_process.on_disk(PSO));
    assert_eq!(
        fs::read_dir(&scratch.0).unwrap().count(),
        legacy_blobs.len()
    );
    assert!(!driver.request(&next_process, BLOB_B, false));
    driver.assert_calls(&[Call::Compiled]);

    for pix in [false, true] {
        let store = disk(&scratch.0, WindowsIdentity { pix, ..A });
        assert!(!driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, BLOB_A);
    }
    for (folder, blob) in legacy_blobs {
        assert_eq!(
            fs::read(path_of(&scratch.0.join(folder), PSO)).unwrap(),
            [header(blob).as_slice(), blob].concat()
        );
    }
}

#[test]
fn corrupt_or_refused_blob_is_repaired_once_and_other_scope_stays_warm() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let identity_b = WindowsIdentity { driver: 20, ..A };
    for (identity, blob) in [(A, BLOB_A), (identity_b, BLOB_B)] {
        let store = disk(&scratch.0, identity);
        driver.request(&store, blob, false);
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, blob);
    }

    let a = disk(&scratch.0, A);
    let path = entry(&a);
    let mut broken = fs::read(&path).unwrap();
    broken[HEADER] ^= 1;
    fs::write(&path, broken).unwrap();
    assert!(
        a.on_disk(PSO),
        "prewarm stat still sees a file of the expected size"
    );
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Compiled]); // The failed checksum stopped the driver call.
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);

    let incompatible = b"intact blob the test driver will reject";
    write(a.entries.as_deref().unwrap(), PSO, incompatible, true);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Rejected(incompatible), Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    driver.request(&a, BLOB_A, false);
    driver.request(&b, BLOB_B, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A), Call::Accepted(BLOB_B)]);
}

#[test]
fn wine_preserves_existing_blob_paths_and_reads() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let build = "0123456789abcdef";
    for (pix, vkd3d, folder) in [
        (false, None, "blobs"),
        (false, Some(build), "blobs-0123456789abcdef"),
        (true, Some(build), "blobs-pix"),
    ] {
        let legacy = scratch.0.join(folder);
        write(&legacy, PSO, BLOB_A, false);
        let store = Store::new(&scratch.0, Scope::Wine { pix, vkd3d }, CAP);
        assert_eq!(store.entries.as_deref(), Some(legacy.as_path()));
        assert!(driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[]);
        driver.request(&store, BLOB_A, false);
        driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    }
}

fn retained_names(retained: &Retained) -> Vec<&str> {
    retained.order.iter().map(|(name, _)| name.as_str()).collect()
}

/// The ledger matches the map: the same names, and bytes the sum of both.
fn assert_ledger(map: &HashMap<String, Arc<[u8]>>, retained: &Retained) {
    let mut names = retained_names(retained);
    names.sort_unstable();
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(names, keys);
    let ledger: u64 = retained.order.iter().map(|(_, len)| *len as u64).sum();
    let held: u64 = map.values().map(|blob| blob.len() as u64).sum();
    assert_eq!(retained.bytes, ledger);
    assert_eq!(retained.bytes, held);
}

fn blob(len: usize) -> Arc<[u8]> {
    vec![0xAB; len].into()
}

#[test]
fn retained_blobs_evict_oldest_first_within_the_cap() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "b"]);
    assert_eq!(retained.bytes, 8);
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["b", "c"]);
    assert!(!map.contains_key("a"));
    assert_ledger(&map, &retained);
    // Exactly at the cap stays.
    retain(&mut map, &mut retained, "d", blob(2), 10);
    assert_eq!(retained_names(&retained), ["b", "c", "d"]);
    assert_eq!(retained.bytes, 10);
    // One that needs two evicted.
    retain(&mut map, &mut retained, "e", blob(7), 10);
    assert_eq!(retained_names(&retained), ["d", "e"]);
    assert_eq!(retained.bytes, 9);
    assert_ledger(&map, &retained);
}

#[test]
fn a_retained_blob_replaced_is_counted_once_and_as_the_newest() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    let replacement = blob(3);
    retain(&mut map, &mut retained, "a", replacement.clone(), 10);
    assert_eq!(retained_names(&retained), ["b", "a"]);
    assert_eq!(retained.bytes, 7);
    assert!(Arc::ptr_eq(&map["a"], &replacement));
    assert_ledger(&map, &retained);
    // The oldest is now "b", not the replaced "a".
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_ledger(&map, &retained);
    // The same name again and again never drifts.
    for len in [1, 5, 2, 6] {
        retain(&mut map, &mut retained, "c", blob(len), 10);
        assert_ledger(&map, &retained);
    }
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_eq!(retained.bytes, 9);
}

#[test]
fn a_blob_over_the_cap_is_not_retained_and_drops_the_one_it_replaces() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "big", blob(11), 10);
    assert_eq!(retained_names(&retained), ["a"]);
    assert!(!map.contains_key("big"));
    // A refused blob's replacement too large: the refused one goes as well.
    retain(&mut map, &mut retained, "a", blob(11), 10);
    assert!(map.is_empty());
    assert_eq!(retained.bytes, 0);
    assert_ledger(&map, &retained);
}

#[test]
fn a_cap_of_zero_retains_nothing() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 0);
    retain(&mut map, &mut retained, "empty", blob(0), 0);
    assert!(map.is_empty());
    assert!(retained.order.is_empty());
    assert_eq!(retained.bytes, 0);
}

/// The cap a store is given is the one it keeps to, whatever the
/// environment says (`retained_cap_now` is read only for the run's store):
/// with 0, a store without a folder reuses nothing, and with room, the same
/// store reuses its blob.
#[test]
fn a_process_store_keeps_to_the_cap_it_is_given() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let none = Store::new(&scratch.0, Scope::NativeWindows(None), 0);
    assert!(none.entries.is_none());
    for _ in 0..2 {
        assert!(!driver.request(&none, BLOB_A, true), "nothing retained to pass over for");
        driver.assert_calls(&[Call::Compiled]);
        assert!(!none.on_disk(PSO));
    }
    assert!(none.pending.is_empty());

    let room = Store::new(&scratch.0, Scope::NativeWindows(None), BLOB_A.len() as u64);
    assert!(!driver.request(&room, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(room.on_disk(PSO));
    assert!(driver.request(&room, BLOB_A, true), "retained: passed over");
    assert!(!driver.request(&room, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
}

#[test]
fn retained_cap_reads_megabytes_with_a_default() {
    assert_eq!(retained_cap(None), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some("not a number")), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some(" 16 ")), 16 << 20);
    assert_eq!(retained_cap(Some("0")), 0);
    assert_eq!(retained_cap(Some(&u64::MAX.to_string())), u64::MAX);
}

#[test]
fn pipeline_blobs_switch_turns_off_only_on_zero_or_off() {
    assert!(blobs_switch(None));
    assert!(blobs_switch(Some("1")));
    assert!(blobs_switch(Some("")));
    assert!(!blobs_switch(Some("0")));
    assert!(!blobs_switch(Some(" 0 ")));
    assert!(!blobs_switch(Some("OFF")));
}

#[test]
fn pipeline_blobs_mode_parses_all_compute_only_and_off() {
    assert_eq!(blobs_mode_for(None), BlobMode::All);
    assert_eq!(blobs_mode_for(Some("1")), BlobMode::All);
    assert_eq!(blobs_mode_for(Some("")), BlobMode::All);
    assert_eq!(blobs_mode_for(Some("all")), BlobMode::All);
    assert_eq!(blobs_mode_for(Some("compute")), BlobMode::ComputeOnly);
    assert_eq!(blobs_mode_for(Some(" COMPUTE ")), BlobMode::ComputeOnly);
    assert_eq!(blobs_mode_for(Some("Compute")), BlobMode::ComputeOnly);
    assert_eq!(blobs_mode_for(Some("0")), BlobMode::Off);
    assert_eq!(blobs_mode_for(Some(" 0 ")), BlobMode::Off);
    assert_eq!(blobs_mode_for(Some("off")), BlobMode::Off);
    assert_eq!(blobs_mode_for(Some("OFF")), BlobMode::Off);

    assert!(blobs_switch(Some("compute")));
    assert!(blobs_switch(Some(" COMPUTE ")));

    assert!(BlobMode::All.enabled_for(true));
    assert!(BlobMode::All.enabled_for(false));
    assert!(BlobMode::ComputeOnly.enabled_for(true));
    assert!(!BlobMode::ComputeOnly.enabled_for(false));
    assert!(!BlobMode::Off.enabled_for(true));
    assert!(!BlobMode::Off.enabled_for(false));
}

#[test]
fn prepare_host_skips_vkd3d_app_cache_when_blobs_are_off() {
    assert_eq!(vkd3d_app_cache_config(true, true, false, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, false, "no_descriptor_heap"), None);
    assert_eq!(vkd3d_app_cache_config(false, true, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, false, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, true, ""), Some(APP_CACHE.to_owned()));
    assert_eq!(
        vkd3d_app_cache_config(true, true, true, "no_descriptor_heap"),
        Some(format!("no_descriptor_heap,{APP_CACHE}"))
    );
    assert_eq!(vkd3d_app_cache_config(true, true, true, "no_descriptor_heap,pipeline_library_app_cache"), None);
}

/// The only user of [`in_play`] among the tests, so no other test writes
/// these counters.
#[test]
fn in_play_splits_creations_from_their_blob_and_compiled() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let driver = Driver::default();
    let (before_from_blob, before_compiled) = in_play_counts();

    // No entry yet: compiled without one, its blob kept for the next.
    in_play(|| driver.request(&store, BLOB_A, false));
    // The kept blob: created from it.
    in_play(|| driver.request(&store, BLOB_A, false));
    driver.assert_calls(&[Call::Compiled, Call::Accepted(BLOB_A)]);

    let (from_blob, compiled) = in_play_counts();
    assert_eq!(compiled.n, before_compiled.n + 1);
    assert_eq!(from_blob.n, before_from_blob.n + 1);
    assert!(compiled.total_ms >= before_compiled.total_ms);
    assert!(from_blob.total_ms >= before_from_blob.total_ms);

    // Outside `in_play` a creation is not counted.
    driver.request(&store, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert_eq!(in_play_counts(), (from_blob, compiled));
}

#[test]
fn raw_blob_bytes_handles_null_zero_and_oversize_without_ub() {
    let sample = [1u8, 2, 3, 4];
    // SAFETY: null, zero-length, and oversize cases return `&[]` without dereferencing.
    unsafe {
        assert_eq!(raw_blob_bytes(std::ptr::null(), 0), &[]);
        assert_eq!(raw_blob_bytes(std::ptr::null(), 16), &[]);
        assert_eq!(raw_blob_bytes(sample.as_ptr(), 0), &[]);
        assert_eq!(raw_blob_bytes(sample.as_ptr(), (isize::MAX as usize).saturating_add(1)), &[]);
        assert_eq!(raw_blob_bytes(sample.as_ptr(), sample.len()), &sample);
    }
}

#[test]
fn unless_on_disk_resets_warming_on_panic_unwind() {
    let before = WARMING.get();
    let result = std::panic::catch_unwind(|| {
        unless_on_disk(true, || {
            WARMING.set((WarmScope::NonCompute, true));
            panic!("boom inside unless_on_disk");
        })
    });
    assert!(result.is_err());
    assert!(WARMING.get() == before);

    // Nested calls restore the outer scope and passed flag on unwind too.
    let (_, outer_passed) = unless_on_disk(true, || {
        WARMING.set((WarmScope::NonCompute, true));
        let inner = std::panic::catch_unwind(|| {
            unless_on_disk(false, || -> () {
                panic!("boom inside nested unless_on_disk");
            })
        });
        assert!(inner.is_err());
        assert!(WARMING.get() == (WarmScope::NonCompute, true));
    });
    assert!(outer_passed);
    assert!(WARMING.get() == before);
}

#[test]
fn intel_igc_limit_for_scales_3_4_6_by_ram() {
    assert_eq!(intel_igc_limit_for(Some(0)), 3);
    assert_eq!(intel_igc_limit_for(Some(8)), 3);
    assert_eq!(intel_igc_limit_for(Some(16)), 3);
    assert_eq!(intel_igc_limit_for(Some(17)), 4);
    assert_eq!(intel_igc_limit_for(Some(24)), 4);
    assert_eq!(intel_igc_limit_for(Some(25)), 6);
    assert_eq!(intel_igc_limit_for(Some(32)), 6);
    assert_eq!(intel_igc_limit_for(Some(64)), 6);
    assert_eq!(intel_igc_limit_for(None), 6);
}

#[test]
fn queue_gate_blocks_background_past_count_or_bytes_and_never_deadlocks_with_pending() {
    use std::sync::atomic::AtomicUsize;

    const MAX_COUNT: usize = 4;
    const MAX_BYTES: usize = 100;
    const BLOB_SIZE: usize = 40; // byte cap binds at 2 blobs (80 <= 100, 120 > 100)

    let gate = Arc::new((Mutex::new(QueueBudget { count: 0, bytes: 0 }), Condvar::new()));
    let queued = Arc::new(AtomicU64::new(0));
    let pending: Arc<Pending> = Arc::new(Pending::new());
    let peak_count = Arc::new(AtomicUsize::new(0));
    let peak_bytes = Arc::new(AtomicUsize::new(0));

    // Phase 1: 8 concurrent background producers + slow writer locking `pending`.
    let (tx, rx) = channel::<(String, Arc<[u8]>, usize)>();
    let writer = {
        let gate = gate.clone();
        let queued = queued.clone();
        let pending = pending.clone();
        std::thread::spawn(move || {
            for (name, blob, bytes) in rx {
                std::thread::sleep(Duration::from_millis(2));
                {
                    let mut map = pending.shard(&name).lock().unwrap_or_else(|e| e.into_inner());
                    if map.get(&name).is_some_and(|e| Arc::ptr_eq(e, &blob)) {
                        map.remove(&name);
                    }
                }
                release_queue_budget(&gate, &queued, bytes);
            }
        })
    };

    std::thread::scope(|scope| {
        for tid in 0..8 {
            let tx = tx.clone();
            let gate = &gate;
            let queued = &queued;
            let pending = &pending;
            let peak_count = &peak_count;
            let peak_bytes = &peak_bytes;
            scope.spawn(move || {
                for j in 0..6 {
                    let name = format!("t{tid}-{j}");
                    let blob: Arc<[u8]> = Arc::from(vec![tid as u8; BLOB_SIZE]);
                    reserve_queue_budget(gate, queued, BLOB_SIZE, false, MAX_COUNT, MAX_BYTES, || false);
                    {
                        let b = gate.0.lock().unwrap_or_else(|e| e.into_inner());
                        peak_count.fetch_max(b.count, Relaxed);
                        peak_bytes.fetch_max(b.bytes, Relaxed);
                    }
                    {
                        let mut map = pending.shard(&name).lock().unwrap_or_else(|e| e.into_inner());
                        map.insert(name.clone(), blob.clone());
                    }
                    tx.send((name, blob, BLOB_SIZE)).unwrap();
                }
            });
        }
    });
    drop(tx);
    writer.join().unwrap();

    assert!(peak_count.load(Relaxed) <= MAX_COUNT);
    assert!(peak_bytes.load(Relaxed) <= MAX_BYTES, "byte cap should bound queued bytes");
    assert!(pending.is_empty());
    assert_eq!(queued.load(Relaxed), 0);

    // Phase 2: foreground `in_play` bypasses both count and byte caps immediately.
    reserve_queue_budget(&gate, &queued, 1, false, 2, 10, || false);
    reserve_queue_budget(&gate, &queued, 1, false, 2, 10, || false);
    in_play(|| {
        reserve_queue_budget(&gate, &queued, 50, true, 2, 10, || false);
    });
    {
        let b = gate.0.lock().unwrap();
        assert_eq!(b.count, 3);
        assert_eq!(b.bytes, 52);
    }
    release_queue_budget(&gate, &queued, 50);
    release_queue_budget(&gate, &queued, 1);
    release_queue_budget(&gate, &queued, 1);
    assert_eq!(queued.load(Relaxed), 0);
}

#[test]
fn writer_exit_wakes_full_queue() {
    let gate = (Mutex::new(QueueBudget { count: 1, bytes: 1 }), Condvar::new());
    let alive = AtomicBool::new(true);
    let queued = AtomicU64::new(1);
    let (tx, rx) = channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            reserve_queue_budget(&gate, &queued, 1, false, 1, 1, || {
                let dead = !alive.load(Acquire);
                if !dead {
                    tx.send(false).unwrap();
                }
                dead
            });
            release_queue_budget(&gate, &queued, 1);
            tx.send(true).unwrap();
        });
        assert!(!rx.recv().unwrap());
        writer_stopped(&gate, &alive);
        while !rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() {}
    });
    assert_eq!(queued.load(Relaxed), 1);
}

#[test]
fn golden_key_and_pr376_scope_stability() {
    // Golden key stability: `name()` framing and blake3 digest must never drift.
    let key = name("mesh triangles", b"root-sig-v1", &[b"ms-dxil", b"ps-dxil"], "state-v1");
    let expected = {
        let mut h = blake3::Hasher::new();
        for part in [
            b"mesh triangles".as_slice(),
            b"root-sig-v1".as_slice(),
            b"ms-dxil".as_slice(),
            b"ps-dxil".as_slice(),
            b"state-v1".as_slice(),
        ] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part);
        }
        h.finalize().to_hex()[..32].to_owned()
    };
    assert_eq!(key, expected);
    assert_eq!(key.len(), 32);
    // Changing any component changes the key; PR #376 scoping isolates adapter/driver/PIX.
    assert_ne!(
        key,
        name("mesh triangles", b"root-sig-v1", &[b"ms-dxil", b"ps-dxil"], "state-v2")
    );
    let scratch = Scratch::new();
    let base = disk(&scratch.0, A);
    let other_adapter = disk(&scratch.0, WindowsIdentity { adapter: [0xB2; 32], ..A });
    let other_driver = disk(&scratch.0, WindowsIdentity { driver: 20, ..A });
    let with_pix = disk(&scratch.0, WindowsIdentity { pix: true, ..A });
    assert_ne!(base.entries, other_adapter.entries);
    assert_ne!(base.entries, other_driver.entries);
    assert_ne!(base.entries, with_pix.entries);
}

#[test]
fn transient_oom_reclaims_once_retries_and_preserves_disk_blob() {
    use std::cell::Cell;

    for oom_hr in [E_OUTOFMEMORY, ERROR_COMMITMENT_LIMIT_HR] {
        let scratch = Scratch::new();
        let store = disk(&scratch.0, A);
        write(store.entries.as_deref().unwrap(), PSO, BLOB_A, true);
        let blob_path = entry(&store);
        let original_bytes = fs::read(&blob_path).unwrap();

        let calls = Cell::new(0usize);
        let reclaims = Cell::new(0usize);
        let mut reclaimed = false;
        let outcome = pipeline_in_outcome(
            Some(&store),
            PSO,
            "mesh",
            &mut reclaimed,
            |cached| {
                let n = calls.get() + 1;
                calls.set(n);
                assert_eq!(cached, Some(BLOB_A), "retry must reuse the valid cached disk blob");
                if n == 1 {
                    Err(oom_hr.into())
                } else {
                    Ok(Arc::<[u8]>::from(BLOB_A))
                }
            },
            |pso| Ok(pso.clone()),
            || Ok(()),
            || reclaims.set(reclaims.get() + 1),
        );

        assert!(matches!(outcome, CreateOutcome::Ok(ref b) if &**b == BLOB_A));
        assert_eq!(calls.get(), 2, "exact call count must be 2 on transient OOM ({oom_hr:?})");
        assert_eq!(reclaims.get(), 1, "reclaim must run exactly once ({oom_hr:?})");
        assert!(reclaimed);
        assert_eq!(
            fs::read(&blob_path).unwrap(),
            original_bytes,
            "valid disk blob must remain untouched on OOM"
        );
    }

    // Absent blob: transient OOM -> 1x reclaim -> retry succeeds (2 calls total) and persists blob.
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let calls = Cell::new(0usize);
    let reclaims = Cell::new(0usize);
    let mut reclaimed = false;
    let outcome = pipeline_in_outcome(
        Some(&store),
        PSO,
        "mesh",
        &mut reclaimed,
        |cached| {
            let n = calls.get() + 1;
            calls.set(n);
            assert!(cached.is_none());
            if n == 1 {
                Err(E_OUTOFMEMORY.into())
            } else {
                Ok(Arc::<[u8]>::from(BLOB_A))
            }
        },
        |pso| Ok(pso.clone()),
        || Ok(()),
        || reclaims.set(reclaims.get() + 1),
    );
    assert!(matches!(outcome, CreateOutcome::Ok(ref b) if &**b == BLOB_A));
    assert_eq!(calls.get(), 2);
    assert_eq!(reclaims.get(), 1);
    await_persistence(&store, BLOB_A);

    // Non-reentrant TLS reclaim guard suppresses nested reclaim calls on the same thread.
    let nested = Cell::new(0usize);
    let outer = run_non_reentrant_reclaim(|| {
        let inner = run_non_reentrant_reclaim(|| {
            nested.set(nested.get() + 1);
            99
        });
        assert_eq!(inner, None, "nested reclaim on same thread must be skipped");
        7
    });
    assert_eq!(outer, Some(7));
    assert_eq!(nested.get(), 0);
}

#[test]
fn permanent_oom_reclaims_once_fails_after_two_calls_and_preserves_disk_blob() {
    use std::cell::Cell;

    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    write(store.entries.as_deref().unwrap(), PSO, BLOB_A, true);
    let blob_path = entry(&store);
    let original_bytes = fs::read(&blob_path).unwrap();

    let calls = Cell::new(0usize);
    let reclaims = Cell::new(0usize);
    let mut reclaimed = false;
    let outcome: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome(
        Some(&store),
        PSO,
        "mesh",
        &mut reclaimed,
        |cached| {
            calls.set(calls.get() + 1);
            assert_eq!(cached, Some(BLOB_A));
            Err(E_OUTOFMEMORY.into())
        },
        |pso: &Arc<[u8]>| Ok(pso.clone()),
        || Ok(()),
        || reclaims.set(reclaims.get() + 1),
    );

    assert!(
        matches!(outcome, CreateOutcome::OutOfMemory(ref e) if e.code() == E_OUTOFMEMORY),
        "{outcome:?}"
    );
    assert_eq!(calls.get(), 2, "permanent OOM must attempt initial + 1 retry only");
    assert_eq!(reclaims.get(), 1, "reclaim must run at most once");
    assert_eq!(
        fs::read(&blob_path).unwrap(),
        original_bytes,
        "valid disk blob must remain preserved after permanent OOM"
    );

    // If a shared request already spent its reclaim budget, a second call gets 0 reclaims and 1 attempt.
    let second_calls = Cell::new(0usize);
    let second_reclaims = Cell::new(0usize);
    let second: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome(
        Some(&store),
        PSO,
        "mesh",
        &mut reclaimed,
        |_| {
            second_calls.set(second_calls.get() + 1);
            Err(E_OUTOFMEMORY.into())
        },
        |pso: &Arc<[u8]>| Ok(pso.clone()),
        || Ok(()),
        || second_reclaims.set(second_reclaims.get() + 1),
    );
    assert!(matches!(second, CreateOutcome::OutOfMemory(_)));
    assert_eq!(second_calls.get(), 1);
    assert_eq!(second_reclaims.get(), 0);
}

#[test]
fn device_removed_oom_does_not_reclaim_or_retry_and_preserves_disk_blob() {
    use std::cell::Cell;

    for (err_hr, removed_hr) in [
        (E_OUTOFMEMORY, DXGI_ERROR_DEVICE_REMOVED),
        (E_OUTOFMEMORY, DXGI_ERROR_DEVICE_RESET),
        (DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_REMOVED),
        (DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_RESET),
    ] {
        let scratch = Scratch::new();
        let store = disk(&scratch.0, A);
        write(store.entries.as_deref().unwrap(), PSO, BLOB_A, true);
        let blob_path = entry(&store);
        let original_bytes = fs::read(&blob_path).unwrap();

        let calls = Cell::new(0usize);
        let reclaims = Cell::new(0usize);
        let mut reclaimed = false;
        let outcome: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome(
            Some(&store),
            PSO,
            "mesh",
            &mut reclaimed,
            |cached| {
                calls.set(calls.get() + 1);
                assert_eq!(cached, Some(BLOB_A));
                Err(err_hr.into())
            },
            |pso: &Arc<[u8]>| Ok(pso.clone()),
            || Err(removed_hr.into()),
            || reclaims.set(reclaims.get() + 1),
        );

        assert!(
            matches!(outcome, CreateOutcome::DeviceRemoved(ref e) if e.code() == removed_hr),
            "expected DeviceRemoved({removed_hr:?}), got {outcome:?}"
        );
        assert_eq!(calls.get(), 1, "device-removed error must NEVER retry ({err_hr:?})");
        assert_eq!(reclaims.get(), 0, "device-removed error must NEVER reclaim ({err_hr:?})");
        assert!(!reclaimed);
        assert_eq!(
            fs::read(&blob_path).unwrap(),
            original_bytes,
            "valid disk blob must remain preserved on device removal"
        );
    }
}

#[test]
fn disk_load_borrows_the_validated_payload_in_place() {
    let payload = b"cached state";
    let bytes = [header(payload).as_slice(), payload].concat();
    let start = bytes[HEADER..].as_ptr();
    let Found::Blob(blob) = Found::from_disk(bytes) else {
        panic!("valid blob rejected");
    };
    assert_eq!(blob.payload(), payload);
    assert_eq!(blob.payload().as_ptr(), start);

    let mut damaged = [header(payload).as_slice(), payload].concat();
    damaged[HEADER] ^= 1;
    assert!(matches!(Found::from_disk(damaged), Found::Damaged));
    assert!(matches!(Found::from_disk(vec![0; HEADER]), Found::Damaged));
}

#[test]
fn pending_blob_locks_follow_the_name_prefix() {
    let pending = Pending::new();
    let a = "01000000000000000000000000000000";
    let b = "02000000000000000000000000000000";
    let same_bucket = "41000000000000000000000000000000"; // 0x41 % 64 == 0x01
    assert!(!std::ptr::eq(pending.shard(a), pending.shard(b)));
    assert!(std::ptr::eq(pending.shard(a), pending.shard(&a.to_owned())));
    assert!(std::ptr::eq(pending.shard(a), pending.shard(same_bucket)));
    assert!(std::ptr::eq(pending.shard(""), pending.shard("zz")));
}

#[test]
fn on_disk_index_matches_filesystem_and_evicts_damaged_entries() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let dir = store.entries.as_deref().unwrap();

    let present_a = "01abcdef0123456789abcdef01234567";
    let present_b = "fe00112233445566778899aabbccddee";
    let absent = "aa00112233445566778899aabbccddee";
    let short_file = "02abcdef0123456789abcdef01234567";
    let non_hex_name = "custom-test-blob";

    // Write valid files, a short <=HEADER file, a .tmp file, and a non-hex file.
    assert!(write(dir, present_a, BLOB_A, false));
    assert!(write(dir, present_b, BLOB_B, false));
    assert!(write(dir, non_hex_name, BLOB_A, false));
    let short_path = path_of(dir, short_file);
    fs::create_dir_all(short_path.parent().unwrap()).unwrap();
    fs::write(&short_path, vec![0u8; HEADER]).unwrap();
    fs::write(dir.join("01").join("deadbeef.tmp"), vec![1u8; HEADER + 16]).unwrap();
    fs::write(dir.join("warm-manifest-v1.bin"), vec![2u8; 128]).unwrap();

    // First on_disk populates the read_dir index.
    assert!(store.on_disk(present_a));
    assert!(store.on_disk(present_b));
    assert!(!store.on_disk(absent));
    assert!(!store.on_disk(short_file), "short <=HEADER file must not be indexed");
    assert!(store.on_disk(non_hex_name), "non-32-hex test names fall back to metadata");

    // Corrupt present_a in place: read_dir index still has it until read() detects damage.
    let path_a = path_of(dir, present_a);
    let mut corrupted = fs::read(&path_a).unwrap();
    corrupted[HEADER] ^= 0xff;
    fs::write(&path_a, corrupted).unwrap();
    assert!(store.on_disk(present_a));
    assert!(matches!(read(&store, present_a), Found::Damaged));
    assert!(!store.on_disk(present_a), "damaged entry must be evicted from on_disk index");

    // Delete present_b externally: read() detects NotFound and evicts it from the index.
    fs::remove_file(path_of(dir, present_b)).unwrap();
    assert!(store.on_disk(present_b));
    assert!(matches!(read(&store, present_b), Found::Absent));
    assert!(!store.on_disk(present_b), "deleted entry must be evicted from on_disk index");

    // Writing through keep() + writer thread populates the index again.
    let driver = Driver::default();
    let (res, skipped) = unless_on_disk(false, || {
        pipeline_in(
            Some(&store),
            absent,
            "graphics",
            |cached| {
                assert!(cached.is_none());
                Ok(Arc::<[u8]>::from(BLOB_A))
            },
            |pso| Ok(pso.clone()),
        )
    });
    assert!(!skipped && &*res.unwrap() == BLOB_A);
    let began = Instant::now();
    while !store.pending.is_empty() {
        assert!(began.elapsed() < HANG_GUARD);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(store.on_disk(absent), "writer must update on_disk index on persist");
    drop(driver);
}

#[test]
fn requested_worker_publishes_before_waiting_for_blob_space() {
    use std::cell::Cell;

    let gate = (Mutex::new(QueueBudget { count: 0, bytes: 0 }), Condvar::new());
    let queued = AtomicU64::new(0);
    let blob: Arc<[u8]> = Arc::from([3u8; 8]);
    let published = Cell::new(false);
    let saved = Cell::new(false);
    let pending = Arc::new(Pending::new());
    let on_disk = Arc::new(OnDiskIndex::new());

    // Fill the queue budget so a background worker would otherwise block.
    assert!(admit_queue_budget(&gate, &queued, 10, false, false, 4, 12, || false));
    publish_with(
        WriterWait::AfterDraw,
        || {
            assert!(draw_waiting());
            let admitted = admit_queue_budget(&gate, &queued, blob.len(), false, draw_waiting(), 4, 12, || false);
            assert!(!admitted, "requested worker must defer instead of blocking before publication");
            WRITER_WAIT.replace(WriterWait::Held(DeferredWrite {
                dir: PathBuf::from("test-dir"),
                pending: Arc::clone(&pending),
                on_disk: Arc::clone(&on_disk),
                name: "a".to_owned(),
                blob: Arc::clone(&blob),
                replace: true,
            }));
            assert_eq!(queued.load(Relaxed), 10);
            published.set(true);
        },
        |held| {
            assert!(published.get(), "deferred write must only run after publication");
            assert!(!draw_waiting(), "WRITER_WAIT must be reset before retry");
            assert_eq!(held.name, "a");
            assert!(held.replace && Arc::ptr_eq(&held.blob, &blob));
            release_queue_budget(&gate, &queued, 10);
            assert!(admit_queue_budget(&gate, &queued, held.blob.len(), false, false, 4, 12, || false));
            assert_eq!(queued.load(Relaxed), 8);
            release_queue_budget(&gate, &queued, 8);
            saved.set(true);
        },
    );
    assert!(saved.get());
    assert_eq!(queued.load(Relaxed), 0);
}

#[test]
fn an_admitted_blob_and_a_title_thread_never_defer() {
    let gate = (Mutex::new(QueueBudget { count: 0, bytes: 0 }), Condvar::new());
    let queued = AtomicU64::new(0);
    let blob: Arc<[u8]> = Arc::from([0u8; 8]);

    publish_with(
        WriterWait::AfterDraw,
        || {
            // Empty queue admits even an oversized single blob immediately (count == 0).
            assert!(admit_queue_budget(&gate, &queued, blob.len(), false, draw_waiting(), 4, 4, || false));
            // Foreground title thread bypasses the full queue immediately and never defers.
            in_play(|| {
                assert!(admit_queue_budget(&gate, &queued, blob.len(), in_play_now(), false, 4, 4, || false));
            });
        },
        |_| panic!("unexpected deferred write"),
    );
    assert_eq!(queued.load(Relaxed), 16);
    release_queue_budget(&gate, &queued, 8);
    release_queue_budget(&gate, &queued, 8);
    assert_eq!(queued.load(Relaxed), 0);
}

#[test]
fn an_interrupted_request_cannot_leak_to_the_next_job() {
    let gate = (Mutex::new(QueueBudget { count: 0, bytes: 0 }), Condvar::new());
    let queued = AtomicU64::new(0);
    let blob: Arc<[u8]> = Arc::from([0u8; 8]);
    let pending = Arc::new(Pending::new());
    let on_disk = Arc::new(OnDiskIndex::new());

    assert!(admit_queue_budget(&gate, &queued, 8, false, false, 4, 8, || false));
    let deferred = AtomicBool::new(false);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        publish_with(
            WriterWait::AfterDraw,
            || {
                let admitted = admit_queue_budget(&gate, &queued, blob.len(), false, draw_waiting(), 4, 8, || false);
                deferred.store(!admitted, Relaxed);
                if !admitted {
                    WRITER_WAIT.replace(WriterWait::Held(DeferredWrite {
                        dir: PathBuf::from("test-dir"),
                        pending: Arc::clone(&pending),
                        on_disk: Arc::clone(&on_disk),
                        name: "a".to_owned(),
                        blob: Arc::clone(&blob),
                        replace: false,
                    }));
                }
                panic!("interrupted creation");
            },
            |_| unreachable!("panicking make must not invoke save callback"),
        );
    }));
    assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"interrupted creation"));
    assert!(deferred.load(Relaxed));
    assert!(!draw_waiting(), "WRITER_WAIT must be restored to Normal after panic unwind");
    assert_eq!(Arc::strong_count(&blob), 1, "held blob must be dropped on unwind");
    // A subsequent job on the same thread starts with clean WRITER_WAIT state.
    publish_with(
        WriterWait::Watching(Arc::new(super::super::make::Pending::new(Vec::new(), None))),
        || {
            assert!(!draw_waiting());
        },
        |_| panic!("previous interrupted job leaked into next job"),
    );
    release_queue_budget(&gate, &queued, 8);
}

#[test]
fn igc_permit_forward_progress_16gib_unknown_pressure_and_eight_contenders() {
    assert_eq!(intel_igc_limit_for(Some(16)), 3);
    assert_eq!(intel_igc_limit_for(None), 6);
    assert_eq!(igc_policy(3, false), (3, 2560 << 20));
    assert_eq!(igc_policy(3, true), (usize::MAX, 1536 << 20));
    assert_eq!(igc_policy(0, true).0, 0);

    // Zero active under memory pressure still makes forward progress immediately.
    let gate = (Mutex::new(0usize), Condvar::new());
    let waiters = AtomicUsize::new(0);
    let seq = AtomicU64::new(0);
    assert!(acquire_gate(&gate, &waiters, &seq, 3, false, || true, || false));
    assert_eq!(*gate.0.lock().unwrap(), 1);
    release_gate(&gate, &seq);
    assert_eq!(*gate.0.lock().unwrap(), 0);
    assert_eq!(waiters.load(Acquire), 0);

    // Eight contenders on 16 GiB (limit 3) and unknown RAM (limit 6) all complete without deadlock or leak.
    for limit in [3usize, 6usize] {
        let gate = (Mutex::new(0usize), Condvar::new());
        let waiters = AtomicUsize::new(0);
        let seq = AtomicU64::new(0);
        let in_flight = AtomicUsize::new(0);
        let max_in_flight = AtomicUsize::new(0);
        let completed = AtomicUsize::new(0);
        let start = std::sync::Barrier::new(8);

        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    assert!(acquire_gate(&gate, &waiters, &seq, limit, false, || false, || false));
                    let cur = in_flight.fetch_add(1, Relaxed) + 1;
                    max_in_flight.fetch_max(cur, Relaxed);
                    std::thread::sleep(Duration::from_millis(2));
                    in_flight.fetch_sub(1, Relaxed);
                    release_gate(&gate, &seq);
                    completed.fetch_add(1, Relaxed);
                });
            }
        });
        assert_eq!(completed.load(Acquire), 8);
        assert!(max_in_flight.load(Acquire) <= limit);
        assert_eq!(*gate.0.lock().unwrap(), 0);
        assert_eq!(waiters.load(Acquire), 0);
    }
}

#[test]
fn igc_permit_cancel_before_limit_zero_and_wakes_waiter() {
    // Ungated limit == 0 fast path must check cancellation BEFORE returning Some.
    assert!(IgcPermit::acquire_with(0, true, || false, || true).is_none());
    let fast = IgcPermit::acquire_with(0, true, || false, || false);
    assert!(fast.is_some());
    drop(fast);

    // Blocked waiter on an isolated gate must not increment active or seq when cancelled.
    let gate = (Mutex::new(1usize), Condvar::new());
    let waiters = AtomicUsize::new(0);
    let seq = AtomicU64::new(0);
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            acquire_gate(
                &gate,
                &waiters,
                &seq,
                usize::MAX,
                false,
                || true,
                || cancel.load(Acquire),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while waiters.load(Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(waiters.load(Acquire), 1);
        cancel.store(true, Release);
        {
            let _active = gate.0.lock().unwrap();
            gate.1.notify_all();
        }
        assert!(!waiter.join().unwrap());
    });
    assert_eq!(*gate.0.lock().unwrap(), 1);
    assert_eq!(waiters.load(Acquire), 0);
    assert_eq!(seq.load(Acquire), 0);

    // Real global IGC_GATE: wake_igc_waiters() wakes a blocked waiter and returns None with no permit leak.
    let live_cancel = AtomicBool::new(false);
    let held = IgcPermit::acquire_with(usize::MAX, false, || false, || false)
        .expect("uncancelled permit acquisition must succeed");
    let before = igc_waiters();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            IgcPermit::acquire_with(
                usize::MAX,
                false,
                || true,
                || live_cancel.load(Acquire),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while igc_waiters() <= before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(igc_waiters() > before, "waiter must block on IGC_GATE");
        live_cancel.store(true, Release);
        wake_igc_waiters();
        assert!(waiter.join().unwrap().is_none());
    });
    drop(held);
}

#[test]
fn cancelled_pipeline_skips_driver_refusal_reclaim_and_preserves_blob() {
    use std::cell::Cell;

    const UNIQUE_HR: HRESULT = HRESULT(0x8004_1919u32 as i32);
    let refused_for = |hr: HRESULT| -> u64 {
        REFUSED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&hr.0)
            .copied()
            .unwrap_or(0)
    };

    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    write(store.entries.as_deref().unwrap(), PSO, BLOB_A, true);
    let blob_path = entry(&store);
    let original_bytes = fs::read(&blob_path).unwrap();

    // 1. Cancelled on entry (including limit == 0 fast path): zero driver calls, zero reclaims, untouched blob.
    let refused_abort_before = refused_for(E_ABORT);
    let refused_unique_before = refused_for(UNIQUE_HR);
    let calls = Cell::new(0usize);
    let reclaims = Cell::new(0usize);
    let mut reclaimed = false;
    let out: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome_with(
        Some(&store),
        PSO,
        "graphics",
        &mut reclaimed,
        || true,
        || IgcPermit::acquire_with(0, true, || false, || true),
        |_| {
            calls.set(calls.get() + 1);
            Ok(Arc::<[u8]>::from(BLOB_B))
        },
        |pso: &Arc<[u8]>| Ok(pso.clone()),
        || Ok(()),
        || reclaims.set(reclaims.get() + 1),
    );
    assert!(matches!(out, CreateOutcome::Cancelled));
    assert_eq!((calls.get(), reclaims.get()), (0, 0));
    assert!(!reclaimed);
    assert_eq!(refused_for(E_ABORT), refused_abort_before);
    assert_eq!(refused_for(UNIQUE_HR), refused_unique_before);
    assert_eq!(fs::read(&blob_path).unwrap(), original_bytes);

    // 2. Cancelled while acquiring permit (simulating wake_igc_waiters return None): zero driver calls.
    let calls = Cell::new(0usize);
    let reclaims = Cell::new(0usize);
    let cancel = Cell::new(false);
    let mut reclaimed = false;
    let out: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome_with(
        Some(&store),
        PSO,
        "graphics",
        &mut reclaimed,
        || cancel.get(),
        || {
            cancel.set(true);
            None::<()>
        },
        |_| {
            calls.set(calls.get() + 1);
            Ok(Arc::<[u8]>::from(BLOB_B))
        },
        |pso: &Arc<[u8]>| Ok(pso.clone()),
        || Ok(()),
        || reclaims.set(reclaims.get() + 1),
    );
    assert!(matches!(out, CreateOutcome::Cancelled));
    assert_eq!((calls.get(), reclaims.get()), (0, 0));
    assert_eq!(refused_for(E_ABORT), refused_abort_before);
    assert_eq!(fs::read(&blob_path).unwrap(), original_bytes);

    // 3. Cancelled between cached-blob failure and cold retry (E_ABORT, generic error, and OOM):
    // zero cold retry, zero reclaim, unchanged refusal counters, preserved disk blob.
    for hr in [E_ABORT, UNIQUE_HR, E_OUTOFMEMORY] {
        let calls = Cell::new(0usize);
        let reclaims = Cell::new(0usize);
        let cancel = Cell::new(false);
        let mut reclaimed = false;
        let out: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome_with(
            Some(&store),
            PSO,
            "graphics",
            &mut reclaimed,
            || cancel.get(),
            || (!cancel.get()).then_some(()),
            |cached| {
                calls.set(calls.get() + 1);
                assert_eq!(cached, Some(BLOB_A), "cold retry must never run after cancel ({hr:?})");
                cancel.set(true);
                Err(hr.into())
            },
            |pso: &Arc<[u8]>| Ok(pso.clone()),
            || Ok(()),
            || reclaims.set(reclaims.get() + 1),
        );
        assert!(matches!(out, CreateOutcome::Cancelled), "expected Cancelled for {hr:?}, got {out:?}");
        assert_eq!((calls.get(), reclaims.get()), (1, 0), "hr={hr:?}");
        assert!(!reclaimed);
        assert_eq!(refused_for(E_ABORT), refused_abort_before);
        assert_eq!(refused_for(UNIQUE_HR), refused_unique_before);
        assert_eq!(fs::read(&blob_path).unwrap(), original_bytes);
    }

    // 4. Cancelled during OOM reclaim: retry must never run and disk blob remains untouched.
    let calls = Cell::new(0usize);
    let reclaims = Cell::new(0usize);
    let cancel = Cell::new(false);
    let mut reclaimed = false;
    let out: CreateOutcome<Arc<[u8]>> = pipeline_in_outcome_with(
        Some(&store),
        PSO,
        "graphics",
        &mut reclaimed,
        || cancel.get(),
        || (!cancel.get()).then_some(()),
        |cached| {
            calls.set(calls.get() + 1);
            assert_eq!(cached, Some(BLOB_A));
            Err(E_OUTOFMEMORY.into())
        },
        |pso: &Arc<[u8]>| Ok(pso.clone()),
        || Ok(()),
        || {
            reclaims.set(reclaims.get() + 1);
            cancel.set(true);
        },
    );
    assert!(matches!(out, CreateOutcome::Cancelled));
    assert_eq!((calls.get(), reclaims.get()), (1, 1));
    assert_eq!(refused_for(E_ABORT), refused_abort_before);
    assert_eq!(refused_for(UNIQUE_HR), refused_unique_before);
    assert_eq!(fs::read(&blob_path).unwrap(), original_bytes);
}
