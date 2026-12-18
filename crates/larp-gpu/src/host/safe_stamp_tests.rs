//! Regression tests for early-feed registration checks and copy-queue ordering
//! ahead of frame-generation / present-copy graphics submissions (`#275`).

use std::sync::Mutex;
use std::sync::atomic::Ordering;

use super::execute_own_retirement_tests::StateGuard;
use super::*;

#[test]
fn early_feed_skips_while_a_submitter_is_registered() {
    let _state = StateGuard::enter(55, 55);
    let submitted = Mutex::new([0u64; 2]);
    let _ = take_early_skips();
    let guard = enter_submit_guard();
    let mut taken = false;

    try_feed_early_with(
        &submitted,
        |_| {
            taken = true;
            None::<()>
        },
        |_, _, _| unreachable!("early feed must not send while a submitter is registered"),
    );

    assert!(!taken, "early feed must not run while a submitter is registered");
    assert_eq!(take_early_skips(), [0, 1]);
    drop(guard);
    assert_eq!(registering_count(), 0);

    let mut observed_number = None;
    let mut sent = false;
    try_feed_early_with(
        &submitted,
        |number| {
            observed_number = Some(number);
            Some(())
        },
        |_, number, ()| {
            assert_eq!(number, 56);
            sent = true;
        },
    );
    assert_eq!(observed_number, Some(56));
    assert!(sent, "early feed should proceed once no submitter is registered");
    assert_eq!(take_early_skips(), [0, 0]);
}

#[test]
fn early_feed_skips_live_flight_without_contending_on_submitted_lock() {
    let _state = StateGuard::enter(56, 55);
    let submitted = Mutex::new([0u64; 2]);
    let _ = take_early_skips();
    let _busy = submitted.lock().unwrap();
    let mut taken = false;

    try_feed_early_with(
        &submitted,
        |_| {
            taken = true;
            None::<()>
        },
        |_, _, _| unreachable!("early feed must not send while a flight is live"),
    );

    assert!(!taken);
    // Live-flight precheck avoids touching `submitted.try_lock()`, so it records
    // a `live` skip rather than a `busy` lock-contention skip.
    assert_eq!(take_early_skips(), [0, 1]);
}

#[test]
fn early_feed_reports_busy_when_idle_and_submitted_is_locked() {
    let _state = StateGuard::enter(55, 55);
    let submitted = Mutex::new([0u64; 2]);
    let _ = take_early_skips();
    let _busy = submitted.lock().unwrap();
    let mut taken = false;

    try_feed_early_with(
        &submitted,
        |_| {
            taken = true;
            None::<()>
        },
        |_, _, _| unreachable!("early feed must not send while submitted is locked"),
    );

    assert!(!taken);
    assert_eq!(take_early_skips(), [1, 0]);
}

#[test]
#[ignore = "requires a D3D12 adapter with graphics and copy queues"]
fn run_own_waits_for_pending_early_heap_copies_when_requested() {
    use std::time::Duration;
    use super::wait_test_support::{QueueGate, adapter_name};

    let host = host().expect("a D3D12 device with enhanced barriers");
    println!("D3D12 adapter: {}", adapter_name(host));

    // SAFETY: plain D3D12 allocator/list/fence creation and submission.
    unsafe {
        let allocator: ID3D12CommandAllocator =
            host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let caller: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();

        let gate = QueueGate::new_copy(host, Duration::from_secs(5));
        COPIES_UNSIGNALLED.store(true, Ordering::Relaxed);
        host.signal_copies();
        let pending = host.copy_sent.load(Ordering::Acquire);

        host.run_own(&list, &caller, 1, true).unwrap();
        assert!(
            host.copy_waited.lock().unwrap()[crate::queues::GRAPHICS] >= pending,
            "run_own(wait_copies=true) must order graphics behind pending copy-queue work"
        );
        assert!(host.copy_fence.GetCompletedValue() < pending);
        assert_eq!(caller.GetCompletedValue(), 0);

        drop(gate);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while caller.GetCompletedValue() < 1 {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for run_own");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.copy_fence.GetCompletedValue() >= pending);
    }
}
