//! XTaskQueue and XAsync: the runtime's callback queues and async-call
//! blocks, served as the task-queue provider's object from `QueryApiImpl`.
//!
//! As documented for the public API: a queue has a work port and a
//! completion port, each dispatched manually (the title calls dispatch),
//! on a thread pool, serialised on one thread, or immediately on the
//! submitting thread. A null queue handle means the process queue. An
//! async block's system area holds its status and result size, so both
//! stay readable after our state for the call is gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::{RefCell, UnsafeCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::xgameruntime::{Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing};

/// The task-queue provider; it is also the interface id titles ask for.
pub const PROVIDER: Guid = Guid {
    data1: 0x073b_7dcb,
    data2: 0x1fcf,
    data3: 0x4030,
    data4: [0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28],
};

pub const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
pub const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
pub const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
pub const E_ILLEGAL_METHOD_CALL: HRESULT = 0x8000_000E_u32 as i32;

const WORK: u32 = 0;
const COMPLETION: u32 = 1;
const INFINITE: u32 = u32::MAX;

type Callback = extern "system" fn(*mut c_void, bool);
type MonitorCallback = extern "system" fn(*mut c_void, *const Queue, u32);
type TerminatedCallback = extern "system" fn(*mut c_void);
type CompletionRoutine = extern "system" fn(*mut AsyncBlock);
type Provider = extern "system" fn(u32, *const ProviderData) -> HRESULT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manual,
    ThreadPool,
    Serialized,
    Immediate,
}

impl Mode {
    fn from_raw(mode: u32) -> Option<Mode> {
        [
            Mode::Manual,
            Mode::ThreadPool,
            Mode::Serialized,
            Mode::Immediate,
        ]
        .get(mode as usize)
        .copied()
    }
}

/// A queued callback or provider work tied to the call that scheduled it.
enum TaskCallback {
    Queue(Callback),
    Completion(CompletionRoutine),
    AsyncWork(Arc<Call>),
    Background(Background),
}

/// A callback and its context (addresses, so tasks can cross threads).
struct Task {
    context: usize,
    callback: TaskCallback,
}

impl Task {
    fn new(context: *mut c_void, callback: Callback) -> Task {
        Task {
            context: context as usize,
            callback: TaskCallback::Queue(callback),
        }
    }

    fn completion(block: *mut AsyncBlock, routine: CompletionRoutine) -> Task {
        Task {
            context: block as usize,
            callback: TaskCallback::Completion(routine),
        }
    }
}

/// A termination callback and its context.
struct TermCallback {
    context: usize,
    callback: usize,
}

impl TermCallback {
    fn new(context: *mut c_void, callback: TerminatedCallback) -> Self {
        Self {
            context: context as usize,
            callback: callback as usize,
        }
    }

    fn run(self, accounting: &QueueAccounting) {
        // SAFETY: built from a `TerminatedCallback` in `new`.
        let callback: TerminatedCallback = unsafe { std::mem::transmute(self.callback) };
        in_callback(accounting, std::ptr::null(), || {
            callback(self.context as *mut c_void)
        });
    }
}

/// Per-queue termination and outstanding-work state owned independently of
/// [`Queue`] and [`Port`] so queued [`ScheduledTask`]s never form a strong
/// reference cycle back to their `Queue`.
struct QueueAccounting {
    terminated: AtomicBool,
    term: Mutex<TermState>,
    term_cv: Condvar,
}

impl QueueAccounting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            terminated: AtomicBool::new(false),
            term: Mutex::default(),
            term_cv: Condvar::new(),
        })
    }

    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    fn try_acquire_work(self: &Arc<Self>) -> Option<WorkGuard> {
        let mut term = lock(&self.term);
        if term.terminated {
            return None;
        }
        term.outstanding += 1;
        Some(WorkGuard(Some(Arc::clone(self))))
    }

    fn wait_delay(&self, deadline: Instant) -> bool {
        let mut term = lock(&self.term);
        while !term.terminated {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = self
                .term_cv
                .wait_timeout(term, remaining)
                .unwrap_or_else(|e| e.into_inner());
            term = guard;
            if result.timed_out() {
                return term.terminated;
            }
        }
        true
    }

    fn take_ready_termination_callbacks(
        self: &Arc<Self>,
        term: &mut TermState,
    ) -> Option<Background> {
        if !term.terminated || term.outstanding != 0 || term.pending_callbacks.is_empty() {
            return None;
        }
        let callbacks = std::mem::take(&mut term.pending_callbacks);
        term.running_callbacks += 1;
        let guard = RunningCallbackGuard(Arc::clone(self));
        Some(Box::new(move || {
            for callback in callbacks {
                callback.run(&guard.0);
            }
        }))
    }

    fn dispatch_pending_termination_callbacks(self: &Arc<Self>) {
        let dispatch = {
            let mut term = lock(&self.term);
            self.take_ready_termination_callbacks(&mut term)
        };
        if let Some(dispatch) = dispatch {
            background_or_inline(dispatch);
        }
    }
}

/// Tracks one outstanding piece of work belonging to a [`Queue`].
///
/// Created atomically while checking `!terminated`, and dropped only after
/// the callback has returned (or been rejected before `submit` succeeded).
struct WorkGuard(Option<Arc<QueueAccounting>>);

impl WorkGuard {
    fn accounting(&self) -> &Arc<QueueAccounting> {
        self.0.as_ref().expect("live work guard")
    }

    // A disk worker must be able to release the reservation without running
    // title code, even when it makes termination callbacks runnable.
    fn release(&mut self) -> Option<Background> {
        let accounting = self.0.take()?;
        let mut term = lock(&accounting.term);
        term.outstanding -= 1;
        if term.outstanding == 0 {
            accounting.term_cv.notify_all();
            accounting.take_ready_termination_callbacks(&mut term)
        } else {
            None
        }
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if let Some(dispatch) = self.release() {
            background_or_inline(dispatch);
        }
    }
}

/// Tracks one executing termination callback so `XTaskQueueTerminate(wait=true)`
/// returns only after termination callbacks have finished.
struct RunningCallbackGuard(Arc<QueueAccounting>);

impl Drop for RunningCallbackGuard {
    fn drop(&mut self) {
        let mut term = lock(&self.0.term);
        term.running_callbacks -= 1;
        if term.running_callbacks == 0 {
            self.0.term_cv.notify_all();
        }
    }
}

/// A task bound to the [`Queue`] it was submitted through via its independent
/// [`QueueAccounting`] token.
struct ScheduledTask {
    task: Task,
    work: WorkGuard,
}

impl ScheduledTask {
    fn belongs_to(&self, accounting: &Arc<QueueAccounting>) -> bool {
        Arc::ptr_eq(self.work.accounting(), accounting)
    }

    fn is_canceled(&self) -> bool {
        self.work.accounting().is_terminated()
    }

    fn run(self, canceled: bool) {
        let Self { task, work } = self;
        let accounting = Arc::as_ptr(work.accounting());
        in_callback(accounting, std::ptr::null(), || match task.callback {
            TaskCallback::Queue(callback) => callback(task.context as *mut c_void, canceled),
            TaskCallback::Completion(routine) => routine(task.context as *mut AsyncBlock),
            TaskCallback::Background(run) => run(),
            TaskCallback::AsyncWork(call) => call.run_work(canceled, work),
        });
    }
}

fn drain_queue_tasks(
    deque: &mut VecDeque<ScheduledTask>,
    accounting: &Arc<QueueAccounting>,
) -> Vec<ScheduledTask> {
    let mut removed = Vec::new();
    let len = deque.len();
    for _ in 0..len {
        if let Some(task) = deque.pop_front() {
            if task.belongs_to(accounting) {
                removed.push(task);
            } else {
                deque.push_back(task);
            }
        }
    }
    removed
}

struct Port {
    mode: Mode,
    tasks: Mutex<VecDeque<ScheduledTask>>,
    ready: Condvar,
}

impl Port {
    fn new(mode: Mode) -> Arc<Port> {
        let port = Arc::new(Port {
            mode,
            tasks: Mutex::default(),
            ready: Condvar::new(),
        });
        if mode == Mode::Serialized {
            // The worker ends once it holds the last reference (every queue
            // using the port is closed) and nothing is left to run.
            let worker = port.clone();
            std::thread::spawn(move || {
                larp_tracy::thread_name("xasync: serialized port");
                super::placement::title_thread();
                loop {
                    match worker.take(1000, || false) {
                        Some(task) => {
                            let canceled = task.is_canceled();
                            task.run(canceled);
                        }
                        None if Arc::strong_count(&worker) == 1 => break,
                        None => {}
                    }
                }
            });
        }
        port
    }

    fn submit(&self, task: ScheduledTask) -> Result<(), ScheduledTask> {
        match self.mode {
            Mode::Immediate => {
                if task.is_canceled() {
                    return Err(task);
                }
                task.run(false);
                Ok(())
            }
            Mode::ThreadPool => POOL.submit(task),
            Mode::Manual | Mode::Serialized => {
                let mut tasks = lock(&self.tasks);
                if task.is_canceled() {
                    return Err(task);
                }
                tasks.push_back(task);
                drop(tasks);
                self.ready.notify_one();
                Ok(())
            }
        }
    }

    fn drain_for(&self, accounting: &Arc<QueueAccounting>) -> Vec<ScheduledTask> {
        let mut tasks = lock(&self.tasks);
        let removed = drain_queue_tasks(&mut tasks, accounting);
        drop(tasks);
        // Dispatches waiting on this queue end: nothing more will come.
        // (Those of other queues on the port see theirs is open and wait
        // on.) After the lock above, so none misses both flag and wake.
        self.ready.notify_all();
        removed
    }

    /// The next queued task, waiting up to `timeout_ms`, or until `ended`
    /// (checked whenever the port is woken) says no task will come.
    fn take(&self, timeout_ms: u32, ended: impl Fn() -> bool) -> Option<ScheduledTask> {
        let waiting = |t: &mut VecDeque<ScheduledTask>| t.is_empty() && !ended();
        let tasks = lock(&self.tasks);
        let mut tasks = if timeout_ms == INFINITE {
            self.ready
                .wait_while(tasks, waiting)
                .unwrap_or_else(|e| e.into_inner())
        } else {
            let timeout = Duration::from_millis(timeout_ms.into());
            self.ready
                .wait_timeout_while(tasks, timeout, waiting)
                .unwrap_or_else(|e| e.into_inner())
                .0
        };
        if ended() {
            return None;
        }
        tasks.pop_front()
    }
}

/// Baseline idle workers kept warm; excess idle workers exit after [`POOL_IDLE_TIMEOUT`].
const POOL_IDLE_FLOOR: usize = 4;
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// The thread pool behind thread-pool ports: idle workers are reused, and a
/// new one starts whenever more tasks wait than workers idle, so a callback
/// that blocks on another never starves it (never capped). Excess idle workers
/// above [`POOL_IDLE_FLOOR`] exit cleanly after [`POOL_IDLE_TIMEOUT`].
struct Pool {
    /// Queued tasks and the number of idle workers.
    state: Mutex<(VecDeque<ScheduledTask>, usize)>,
    ready: Condvar,
}

static POOL: Pool = Pool {
    state: Mutex::new((VecDeque::new(), 0)),
    ready: Condvar::new(),
};

impl Pool {
    #[cfg(test)]
    const fn new() -> Self {
        Self {
            state: Mutex::new((VecDeque::new(), 0)),
            ready: Condvar::new(),
        }
    }

    fn submit(&'static self, task: ScheduledTask) -> Result<(), ScheduledTask> {
        let mut state = lock(&self.state);
        if task.is_canceled() {
            return Err(task);
        }
        if state.0.len() >= state.1 {
            let worker = std::thread::Builder::new().spawn(move || {
                larp_tracy::thread_name("xasync: worker");
                super::placement::title_thread();
                self.work_with(POOL_IDLE_FLOOR, POOL_IDLE_TIMEOUT)
            });
            if worker.is_err() {
                return Err(task);
            }
        } else {
            self.ready.notify_one();
        }
        state.0.push_back(task);
        Ok(())
    }

    fn drain_for(&self, accounting: &Arc<QueueAccounting>) -> Vec<ScheduledTask> {
        let mut state = lock(&self.state);
        drain_queue_tasks(&mut state.0, accounting)
    }

    fn next_task(&self, idle_floor: usize, idle_timeout: Duration) -> Option<ScheduledTask> {
        let mut state = lock(&self.state);
        let mut deadline: Option<Instant> = None;
        while state.0.is_empty() {
            let now = Instant::now();
            let end = *deadline.get_or_insert(now + idle_timeout);
            let wait = end.checked_duration_since(now).unwrap_or(Duration::ZERO);
            if wait.is_zero() {
                if state.1 >= idle_floor {
                    return None;
                }
                deadline = Some(now + idle_timeout);
                continue;
            }
            state.1 += 1;
            let (next, timed_out) = self
                .ready
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            state.1 -= 1;
            if timed_out.timed_out() && state.0.is_empty() {
                if state.1 >= idle_floor {
                    return None;
                }
                deadline = Some(Instant::now() + idle_timeout);
            }
        }
        state.0.pop_front()
    }

    fn work_with(&self, idle_floor: usize, idle_timeout: Duration) {
        while let Some(task) = self.next_task(idle_floor, idle_timeout) {
            let canceled = task.is_canceled();
            task.run(canceled);
        }
    }
}

#[derive(Default)]
struct TermState {
    terminated: bool,
    outstanding: usize,
    pending_callbacks: Vec<TermCallback>,
    running_callbacks: usize,
}

#[derive(Default)]
struct MonitorState {
    active: usize,
}

struct MonitorRegistration {
    token: u64,
    context: usize,
    callback: usize,
    revoked: AtomicBool,
    state: Mutex<MonitorState>,
    idle: Condvar,
}

struct MonitorLease<'a> {
    reg: &'a MonitorRegistration,
}

thread_local! {
    static ACTIVE_MONITORS: RefCell<Vec<*const MonitorRegistration>> = const { RefCell::new(Vec::new()) };
}

impl MonitorRegistration {
    fn new(token: u64, context: usize, callback: usize) -> Arc<Self> {
        Arc::new(Self {
            token,
            context,
            callback,
            revoked: AtomicBool::new(false),
            state: Mutex::new(MonitorState::default()),
            idle: Condvar::new(),
        })
    }

    fn try_enter(&self) -> Option<MonitorLease<'_>> {
        let mut state = lock(&self.state);
        if self.revoked.load(Ordering::Acquire) {
            return None;
        }
        state.active += 1;
        ACTIVE_MONITORS.with_borrow_mut(|stack| stack.push(std::ptr::from_ref(self)));
        Some(MonitorLease { reg: self })
    }

    fn revoke_and_wait(&self) {
        let mut state = lock(&self.state);
        self.revoked.store(true, Ordering::Release);
        let self_call = ACTIVE_MONITORS
            .with_borrow(|stack| stack.contains(&std::ptr::from_ref(self)));
        if self_call {
            return;
        }
        while state.active > 0 {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for MonitorLease<'_> {
    fn drop(&mut self) {
        ACTIVE_MONITORS.with_borrow_mut(|stack| {
            if let Some(pos) = stack.iter().rposition(|&p| p == std::ptr::from_ref(self.reg)) {
                stack.remove(pos);
            }
        });
        let mut state = lock(&self.reg.state);
        state.active -= 1;
        if state.active == 0 {
            self.reg.idle.notify_all();
        }
    }
}

/// A queue handle is `Arc::into_raw` of this; duplicating and closing a
/// handle add and drop a reference.
pub struct Queue {
    ports: [Arc<Port>; 2],
    monitors: Mutex<Vec<Arc<MonitorRegistration>>>,
    accounting: Arc<QueueAccounting>,
}

// A nested callback can reenter any of its ancestors. Match the queue's
// accounting token (ports can be shared) and the call's private generation.
struct CallbackFrame {
    queue: *const QueueAccounting,
    call: *const Call,
}

thread_local! {
    static CALLBACK_STACK: RefCell<Vec<CallbackFrame>> = const { RefCell::new(Vec::new()) };
}

fn in_callback<T>(queue: *const QueueAccounting, call: *const Call, run: impl FnOnce() -> T) -> T {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            CALLBACK_STACK.with_borrow_mut(|stack| stack.pop());
        }
    }
    CALLBACK_STACK.with_borrow_mut(|stack| stack.push(CallbackFrame { queue, call }));
    let _pop = Pop;
    run()
}

impl Queue {
    fn new(ports: [Arc<Port>; 2]) -> Arc<Queue> {
        Arc::new(Queue {
            ports,
            monitors: Mutex::default(),
            accounting: QueueAccounting::new(),
        })
    }

    fn is_terminated(&self) -> bool {
        self.accounting.is_terminated()
    }

    fn submit(self: &Arc<Self>, port: u32, delay_ms: u32, task: Task) -> HRESULT {
        if port > COMPLETION {
            return E_INVALIDARG;
        }
        let Some(work) = self.accounting.try_acquire_work() else {
            return E_ABORT;
        };
        let scheduled = ScheduledTask { task, work };
        if delay_ms == 0 {
            if let Err(scheduled) = self.deliver(port, scheduled) {
                drop(scheduled);
                return E_ABORT;
            }
        } else {
            let queue = self.clone();
            let deadline = Instant::now() + Duration::from_millis(delay_ms.into());
            std::thread::spawn(move || {
                // (It delivers: the title's monitor callbacks, and an immediate port's task.)
                super::placement::title_thread();
                if queue.accounting.wait_delay(deadline) {
                    scheduled.run(true);
                } else if let Err(scheduled) = queue.deliver(port, scheduled) {
                    scheduled.run(true);
                }
            });
        }
        S_OK
    }

    /// Delivers `task` unless the queue was terminated; returns `Err(task)` if terminated.
    fn deliver(self: &Arc<Self>, port: u32, task: ScheduledTask) -> Result<(), ScheduledTask> {
        let Some(_monitor_work) = self.accounting.try_acquire_work() else {
            return Err(task);
        };
        self.ports[port as usize].submit(task)?;
        // Snapshot shared registrations; each entry rechecks `revoked` under
        // lock and holds an in-flight lease across its callback (H1).
        let monitors = lock(&self.monitors).clone();
        if monitors.is_empty() {
            return Ok(());
        }
        in_callback(Arc::as_ptr(&self.accounting), std::ptr::null(), || {
            for monitor in monitors {
                let Some(_lease) = monitor.try_enter() else {
                    continue;
                };
                // SAFETY: stored from a `MonitorCallback` in `register_monitor`.
                let callback: MonitorCallback = unsafe { std::mem::transmute(monitor.callback) };
                callback(monitor.context as *mut c_void, Arc::as_ptr(self), port);
            }
        });
        Ok(())
    }

    fn drain_pending_tasks(&self) -> Vec<ScheduledTask> {
        let mut pending = Vec::new();
        let mut uses_pool = false;
        for port in &self.ports {
            if port.mode == Mode::ThreadPool {
                uses_pool = true;
            }
            pending.extend(port.drain_for(&self.accounting));
        }
        if uses_pool {
            pending.extend(POOL.drain_for(&self.accounting));
        }
        pending
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) type Background = Box<dyn FnOnce() + Send>;

/// Host work bypasses the title's ports. Return the task intact on refusal
/// so the caller can choose a safe point for reentrant inline delivery.
pub(super) fn background(work: Background) -> Result<(), Background> {
    static HOST: LazyLock<Arc<QueueAccounting>> = LazyLock::new(QueueAccounting::new);
    let task = Task {
        context: 0,
        callback: TaskCallback::Background(work),
    };
    let work = HOST.try_acquire_work().expect("host pool never terminates");
    POOL.submit(ScheduledTask { task, work })
        .map_err(|rejected| match rejected.task.callback {
            TaskCallback::Background(work) => work,
            _ => unreachable!("submitted host work"),
        })
}

fn background_or_inline(work: Background) {
    if let Err(work) = background(work) {
        work();
    }
}

/// The process queue: `None` until first used (then a thread-pool queue),
/// `Some(None)` once the title clears it.
static PROCESS_QUEUE: Mutex<Option<Option<Arc<Queue>>>> = Mutex::new(None);

fn process_queue() -> Option<Arc<Queue>> {
    lock(&PROCESS_QUEUE)
        .get_or_insert_with(|| {
            Some(Queue::new([
                Port::new(Mode::ThreadPool),
                Port::new(Mode::ThreadPool),
            ]))
        })
        .clone()
}

/// A new reference to the queue behind `handle` (null: the process queue).
fn queue(handle: *const Queue) -> Option<Arc<Queue>> {
    if handle.is_null() {
        return process_queue();
    }
    // SAFETY: a handle we returned, which the title has not closed.
    unsafe {
        Arc::increment_strong_count(handle);
        Some(Arc::from_raw(handle))
    }
}

pub fn XTaskQueueCreate(work: u32, completion: u32, out: *mut *const Queue) -> HRESULT {
    let (Some(work), Some(completion)) = (Mode::from_raw(work), Mode::from_raw(completion)) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let queue = Queue::new([Port::new(work), Port::new(completion)]);
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

/// A port handle points at the port, which its queue keeps alive.
pub fn XTaskQueueGetPort(handle: *const Queue, port: u32, out: *mut *const c_void) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    if port > COMPLETION || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::as_ptr(&queue.ports[port as usize]).cast()) };
    S_OK
}

pub fn XTaskQueueCreateComposite(
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    if work.is_null() || completion.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let port = |p: *const c_void| {
        // SAFETY: a port handle from `XTaskQueueGetPort`, whose queue is open.
        unsafe {
            Arc::increment_strong_count(p.cast::<Port>());
            Arc::from_raw(p.cast::<Port>())
        }
    };
    let queue = Queue::new([port(work), port(completion)]);
    // SAFETY: checked non-null.
    unsafe { out.write(Arc::into_raw(queue)) };
    S_OK
}

pub fn XTaskQueueDuplicateHandle(handle: *const Queue, out: *mut *const Queue) -> HRESULT {
    match queue(handle) {
        Some(queue) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(Arc::into_raw(queue)) };
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

pub fn XTaskQueueCloseHandle(handle: *const Queue) {
    if !handle.is_null() {
        // SAFETY: a handle we returned; this drops its reference.
        unsafe { Arc::decrement_strong_count(handle) };
    }
}

/// Runs one queued callback of a manual port; false if none came in time,
/// or none can come: the queue was terminated (which ends a wait under way,
/// as a dispatcher thread's loop expects).
pub fn XTaskQueueDispatch(handle: *const Queue, port: u32, timeout_ms: u32) -> bool {
    let Some(queue) = queue(handle) else {
        return false;
    };
    let Some(port) = queue.ports.get(port as usize) else {
        return false;
    };
    if port.mode != Mode::Manual || queue.is_terminated() {
        return false;
    }
    match port.take(timeout_ms, || queue.is_terminated()) {
        Some(task) => {
            let canceled = task.is_canceled();
            task.run(canceled);
            true
        }
        None => false,
    }
}

pub fn XTaskQueueSubmitDelayedCallback(
    handle: *const Queue,
    port: u32,
    delay_ms: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    match (queue(handle), callback) {
        (Some(queue), Some(callback)) => queue.submit(port, delay_ms, Task::new(context, callback)),
        _ => E_INVALIDARG,
    }
}

/// Cancels what is still queued for this queue (callbacks see `canceled`),
/// refuses new work, and invokes `callback` after all outstanding work for
/// this queue has finished.
///
/// With `wait == true`, blocks until all outstanding work is canceled or
/// completed and `callback` (plus any previously registered termination
/// callbacks) has returned. With `wait == false`, returns promptly and runs
/// cancellation/termination callbacks asynchronously.
pub fn XTaskQueueTerminate(
    handle: *const Queue,
    wait: bool,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    let Some(queue) = queue(handle) else {
        return E_INVALIDARG;
    };
    let accounting = Arc::clone(&queue.accounting);
    if wait
        && CALLBACK_STACK.with_borrow(|stack| {
            stack
                .iter()
                .any(|frame| frame.queue == Arc::as_ptr(&accounting))
        })
    {
        return E_ILLEGAL_METHOD_CALL;
    }
    let mut term_cb = callback.map(|cb| TermCallback::new(context, cb));
    {
        let mut term = lock(&accounting.term);
        term.terminated = true;
        accounting.terminated.store(true, Ordering::Release);
        if !wait
            && let Some(cb) = term_cb.take()
        {
            term.pending_callbacks.push(cb);
        }
        accounting.term_cv.notify_all();
    }
    let pending = queue.drain_pending_tasks();
    if !wait {
        if !pending.is_empty() {
            background_or_inline(Box::new(move || {
                for task in pending {
                    task.run(true);
                }
            }));
        }
        accounting.dispatch_pending_termination_callbacks();
        return S_OK;
    }

    for task in pending {
        task.run(true);
    }
    accounting.dispatch_pending_termination_callbacks();
    let sync_cb = {
        let term = lock(&accounting.term);
        let mut term = accounting
            .term_cv
            .wait_while(term, |t| {
                t.outstanding > 0 || t.running_callbacks > 0 || !t.pending_callbacks.is_empty()
            })
            .unwrap_or_else(|e| e.into_inner());
        term_cb.map(|cb| {
            term.running_callbacks += 1;
            (cb, RunningCallbackGuard(Arc::clone(&accounting)))
        })
    };
    if let Some((cb, guard)) = sync_cb {
        cb.run(&accounting);
        drop(guard);
    }
    S_OK
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn XTaskQueueRegisterMonitor(
    handle: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    let (Some(queue), Some(callback)) = (queue(handle), callback) else {
        return E_INVALIDARG;
    };
    if token.is_null() {
        return E_INVALIDARG;
    }
    let id = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    lock(&queue.monitors).push(MonitorRegistration::new(
        id,
        context as usize,
        callback as usize,
    ));
    // SAFETY: checked non-null.
    unsafe { token.write(id) };
    S_OK
}

pub fn XTaskQueueUnregisterMonitor(handle: *const Queue, token: u64) {
    if let Some(queue) = queue(handle) {
        let removed = {
            let mut monitors = lock(&queue.monitors);
            monitors
                .iter()
                .position(|m| m.token == token)
                .map(|idx| monitors.remove(idx))
        };
        if let Some(reg) = removed {
            reg.revoke_and_wait();
        }
    }
}

/// A new handle to the process queue, if there is one.
pub fn XTaskQueueGetCurrentProcessTaskQueue(out: *mut *const Queue) -> bool {
    let found = process_queue();
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(found.clone().map_or(std::ptr::null(), Arc::into_raw)) };
    }
    found.is_some()
}

pub fn XTaskQueueSetCurrentProcessTaskQueue(handle: *const Queue) {
    let new = if handle.is_null() {
        None
    } else {
        queue(handle)
    };
    *lock(&PROCESS_QUEUE) = Some(new);
}

/// An async block: what the title fills in, then the system area.
#[repr(C)]
pub struct AsyncBlock {
    pub queue: *const Queue,
    pub context: *mut c_void,
    pub callback: Option<CompletionRoutine>,
    /// Ours: [unused, status, result size, unused].
    pub internal: [usize; 4],
}

#[repr(C)]
pub struct ProviderData {
    pub block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

const OP_BEGIN: u32 = 0;
const OP_DO_WORK: u32 = 1;
const OP_GET_RESULT: u32 = 2;
const OP_CANCEL: u32 = 3;
const OP_CLEANUP: u32 = 4;

/// Stable private copy passed to providers while the caller may recycle its block.
struct ProviderBlock(UnsafeCell<AsyncBlock>);

// SAFETY: Arc<Call> pins the block. Its header is immutable after registration,
// the queue is retained through cleanup and the context is opaque to us.
unsafe impl Send for ProviderBlock {}
// SAFETY: concurrent status/size accesses use only the atomic words below.
unsafe impl Sync for ProviderBlock {}

#[derive(Default)]
struct CallState {
    active: usize,
    canceling: bool,
    claimed: Option<(HRESULT, usize)>,
    deferred: bool,
    result: Option<HRESULT>,
    consumed: bool,
    cleaned_up: bool,
    queue: Option<Arc<Queue>>,
    work: Option<WorkGuard>,
}

static NEXT_CALL_GENERATION: AtomicU64 = AtomicU64::new(1);

/// One call in flight, until its result is taken or it fails.
struct Call {
    generation: u64,
    caller: usize,
    block: ProviderBlock,
    routine: Option<CompletionRoutine>,
    provider: Provider,
    context: usize,
    identity: usize,
    state: Mutex<CallState>,
    finished: Condvar,
}

impl Call {
    fn in_provider(&self) -> bool {
        CALLBACK_STACK.with_borrow(|stack| stack.iter().any(|frame| std::ptr::eq(frame.call, self)))
    }

    fn provider(&self, op: u32, size: usize, buffer: *mut c_void) -> HRESULT {
        let data = ProviderData {
            block: self.block.0.get(),
            buffer_size: size,
            buffer,
            context: self.context as *mut c_void,
        };
        let accounting = lock(&self.state)
            .queue
            .as_ref()
            .map_or(std::ptr::null(), |q| Arc::as_ptr(&q.accounting));
        in_callback(accounting, self, || (self.provider)(op, &data))
    }

    fn run_work(self: &Arc<Self>, canceled: bool, work: WorkGuard) {
        let admitted = {
            let mut state = lock(&self.state);
            let admitted = state.claimed.is_none() && !state.canceling;
            if admitted {
                state.active += 1;
            }
            admitted
        };
        if admitted {
            let hr = if canceled {
                E_ABORT
            } else {
                self.provider(OP_DO_WORK, 0, std::ptr::null_mut())
            };
            complete_call(self, hr, 0);
        }
        {
            let mut state = lock(&self.state);
            if (state.claimed.is_some() || state.canceling)
                && (state.result.is_none() || (state.consumed && state.queue.is_some()))
                && state.work.is_none()
            {
                state.work = Some(work);
            }
        }
        if admitted {
            self.exit_provider();
        }
    }

    fn exit_provider(self: &Arc<Self>) {
        let mut state = lock(&self.state);
        state.active -= 1;
        if state.active != 0 {
            return;
        }
        if state.consumed {
            drop(state);
            drop(self.cleanup());
            let work = lock(&self.state).work.take();
            drop(work);
        } else if state.deferred {
            let (hr, size) = state.claimed.expect("deferred completion has a result");
            drop(state);
            self.publish(hr, size, true).deliver();
        }
    }

    fn cleanup(self: &Arc<Self>) -> Option<Arc<Queue>> {
        let _pin = Arc::clone(self);
        {
            let mut state = lock(&self.state);
            if state.cleaned_up {
                return state.queue.take();
            }
            state.cleaned_up = true;
        }
        self.provider(OP_CLEANUP, 0, std::ptr::null_mut());
        remove_if_generation(
            &mut lock(&CALLS),
            self.block.0.get() as usize,
            self.generation,
        );
        lock(&self.state).queue.take()
    }
}

/// Both addresses identify the same call until consumption. The private
/// address remains registered through the last provider's cleanup.
/// Lock order is strictly `CALLS -> Call::state` everywhere.
static CALLS: LazyLock<Mutex<HashMap<usize, Arc<Call>>>> = LazyLock::new(Default::default);

fn remove_if_generation(
    calls: &mut HashMap<usize, Arc<Call>>,
    key: usize,
    generation: u64,
) -> Option<Arc<Call>> {
    if calls.get(&key).is_some_and(|c| c.generation == generation) {
        calls.remove(&key)
    } else {
        None
    }
}

fn call(block: *mut AsyncBlock) -> Option<Arc<Call>> {
    lock(&CALLS).get(&(block as usize)).cloned()
}

/// The block's status and result-size words.
fn words(block: *mut AsyncBlock) -> (&'static AtomicUsize, &'static AtomicUsize) {
    // SAFETY: the title's block outlives the call; its system area is ours.
    unsafe {
        let internal = std::ptr::addr_of_mut!((*block).internal).cast::<AtomicUsize>();
        (&*internal.add(1), &*internal.add(2))
    }
}

fn status(block: *mut AsyncBlock) -> HRESULT {
    words(block).0.load(Ordering::Acquire) as u32 as i32
}

pub fn XAsyncBegin(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    _identity_name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    let Some(provider) = provider else {
        return E_INVALIDARG;
    };
    let call = match register(block, context, identity, Registration::Provider(provider)) {
        Ok(call) => call,
        Err(hr) => return hr,
    };
    // A failed begin fails the call, so the completion routine still runs.
    let hr = call.provider(OP_BEGIN, 0, std::ptr::null_mut());
    if hr < 0 {
        complete_call(&call, hr, 0);
    }
    call.exit_provider();
    S_OK
}

enum Registration {
    Provider(Provider),
    Background(Provider),
    HostStatus,
}

fn register(
    block: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    registration: Registration,
) -> Result<Arc<Call>, HRESULT> {
    if block.is_null() {
        return Err(E_INVALIDARG);
    }
    let (call, retired) = {
        let mut calls = lock(&CALLS);
        // Zeroed AsyncBlock fields are never an ownership token: only a call
        // that has already published a terminal result and has not been
        // consumed (`XAsyncGetResult`) may be retired when its address is reused.
        let existing = calls.get(&(block as usize)).cloned();
        if let Some(ref old) = existing {
            let old_state = lock(&old.state);
            if old_state.result.is_none() || old_state.consumed {
                return Err(E_INVALIDARG);
            }
        }
        // SAFETY: the caller supplies a live block and handle at registration.
        let (handle, user_context, routine) =
            unsafe { ((*block).queue, (*block).context, (*block).callback) };
        let mut state = CallState {
            queue: queue(handle),
            ..CallState::default()
        };
        let provider = match registration {
            Registration::Provider(provider) => {
                state.active = 1;
                provider
            }
            Registration::Background(provider) => provider,
            Registration::HostStatus => {
                extern "system" fn noop(_: u32, _: *const ProviderData) -> HRESULT {
                    S_OK
                }
                let queue = state.queue.as_ref().ok_or(E_INVALIDARG)?;
                state.work = Some(queue.accounting.try_acquire_work().ok_or(E_ABORT)?);
                noop
            }
        };
        let retired = if let Some(old) = existing {
            let mut old_state = lock(&old.state);
            old_state.consumed = true;
            let cleanup_now = old_state.active == 0;
            drop(old_state);
            cleanup_now.then_some(old)
        } else {
            None
        };
        let call = Arc::new(Call {
            generation: NEXT_CALL_GENERATION.fetch_add(1, Ordering::Relaxed),
            caller: block as usize,
            block: ProviderBlock(UnsafeCell::new(AsyncBlock {
                queue: state.queue.as_ref().map_or(std::ptr::null(), Arc::as_ptr),
                context: user_context,
                callback: routine,
                internal: [0, E_PENDING as u32 as usize, 0, 0],
            })),
            routine,
            provider,
            context: context as usize,
            identity: identity as usize,
            state: Mutex::new(state),
            finished: Condvar::new(),
        });
        let (status, size) = words(block);
        size.store(0, Ordering::Release);
        status.store(E_PENDING as u32 as usize, Ordering::Release);
        calls.insert(block as usize, call.clone());
        calls.insert(call.block.0.get() as usize, call.clone());
        (call, retired)
    };
    if let Some(old) = retired {
        // Pin `old` through `OP_CLEANUP` outside `CALLS` and `Call::state`.
        drop(old.cleanup());
        let work = lock(&old.state).work.take();
        drop(work);
    }
    Ok(call)
}

/// Capture the exact call at registration for a status-only host operation.
pub(super) fn pending_status(
    block: *mut AsyncBlock,
    identity: *const c_void,
) -> Result<impl FnOnce(HRESULT) -> Option<Background> + Send + 'static, HRESULT> {
    let call = register(
        block,
        std::ptr::null_mut(),
        identity,
        Registration::HostStatus,
    )?;
    Ok(move |hr| -> Option<Background> {
        let mut completion = publish_call(&call, hr, 0)?;
        if completion.routine.is_none() {
            return completion.work.as_mut()?.release();
        }
        Some(Box::new(move || completion.deliver()))
    })
}

/// Queues the provider's `DoWork` on the block's work port.
pub fn XAsyncSchedule(block: *mut AsyncBlock, delay_ms: u32) -> HRESULT {
    let Some(call) = call(block) else {
        return E_INVALIDARG;
    };
    let state = lock(&call.state);
    if state.claimed.is_some() || state.canceling {
        return E_ABORT;
    }
    let Some(queue) = state.queue.clone() else {
        return E_INVALIDARG;
    };
    drop(state);
    let task = Task {
        context: 0,
        callback: TaskCallback::AsyncWork(call),
    };
    queue.submit(WORK, delay_ms, task)
}

/// Records the result (the first one wins), wakes waiters and queues the
/// completion routine on the block's completion port.
pub fn XAsyncComplete(block: *mut AsyncBlock, result: HRESULT, required_size: usize) {
    if let Some(call) = call(block) {
        complete_call(&call, result, required_size);
    }
}

fn complete_call(call: &Arc<Call>, result: HRESULT, required_size: usize) {
    if let Some(completion) = publish_call(call, result, required_size) {
        completion.deliver();
    }
}

struct Completion {
    address: usize,
    queue: Option<Arc<Queue>>,
    routine: Option<CompletionRoutine>,
    work: Option<WorkGuard>,
}

impl Completion {
    fn deliver(self) {
        if let Some(routine) = self.routine {
            let block = self.address as *mut AsyncBlock;
            let task = Task::completion(block, routine);
            if let Some(queue) = &self.queue {
                if queue.submit(COMPLETION, 0, task) != S_OK {
                    in_callback(Arc::as_ptr(&queue.accounting), std::ptr::null(), || {
                        routine(block)
                    });
                }
            } else {
                routine(block);
            }
        }
        drop(self.work);
    }
}

fn publish_call(call: &Arc<Call>, result: HRESULT, required_size: usize) -> Option<Completion> {
    if result == E_PENDING {
        return None;
    }
    let mut state = lock(&call.state);
    if state.claimed.is_some() {
        return None;
    }
    state.claimed = Some((result, required_size));
    let status_only = result < 0 || required_size == 0;
    if status_only && state.active != 0 {
        if !state.canceling && call.in_provider() {
            state.consumed = true;
        } else {
            state.deferred = true;
            return None;
        }
    }
    let cleanup_now = status_only && !state.consumed;
    drop(state);
    Some(call.publish(result, required_size, cleanup_now))
}

impl Call {
    /// Only the winning completion (or its last provider exit) gets here.
    fn publish(self: &Arc<Self>, result: HRESULT, required_size: usize, cleanup_now: bool) -> Completion {
        let release_now = result < 0 || required_size == 0;
        let queue = if cleanup_now {
            self.cleanup()
        } else {
            lock(&self.state).queue.clone()
        };
        let mut calls = lock(&CALLS);
        let mut state = lock(&self.state);
        let still_owner = calls
            .get(&self.caller)
            .is_some_and(|c| c.generation == self.generation);
        if release_now && still_owner {
            calls.remove(&self.caller);
        }
        let (p_status, p_size) = words(self.block.0.get());
        p_size.store(required_size, Ordering::Release);
        p_status.store(result as u32 as usize, Ordering::Release);
        if still_owner {
            let (c_status, c_size) = words(self.caller as *mut AsyncBlock);
            c_size.store(required_size, Ordering::Release);
            c_status.store(result as u32 as usize, Ordering::Release);
        }
        state.result = Some(result);
        self.finished.notify_all();
        Completion {
            address: self.caller,
            queue,
            routine: self.routine,
            work: if state.consumed { None } else { state.work.take() },
        }
    }
}

pub fn XAsyncGetStatus(block: *mut AsyncBlock, wait: bool) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    if wait && let Some(call) = call(block) {
        let state = lock(&call.state);
        if call.in_provider() {
            return if block == call.block.0.get() {
                state.claimed.map_or(E_ILLEGAL_METHOD_CALL, |(hr, _)| hr)
            } else {
                state.result.unwrap_or(E_ILLEGAL_METHOD_CALL)
            };
        }
        let state = call
            .finished
            .wait_while(state, |s| s.result.is_none())
            .unwrap_or_else(|e| e.into_inner());
        return state.result.expect("finished async call has a result");
    }
    status(block)
}

pub fn XAsyncGetResultSize(block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    if block.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let hr = status(block);
    // Any nonnegative completion carries a result, not just S_OK: S_FALSE
    // is a success code too and a provider may return data with it.
    if hr >= 0 {
        // SAFETY: checked non-null.
        unsafe { out.write(words(block).1.load(Ordering::Acquire)) };
    }
    hr
}

/// Asks the provider to cancel; the call fails with `E_ABORT` unless the
/// provider completed it first.
pub fn XAsyncCancel(block: *mut AsyncBlock) {
    if let Some(call) = call(block) {
        {
            let mut state = lock(&call.state);
            if state.claimed.is_some() || state.canceling {
                return;
            }
            state.canceling = true;
            state.active += 1;
        }
        call.provider(OP_CANCEL, 0, std::ptr::null_mut());
        complete_call(&call, E_ABORT, 0);
        call.exit_provider();
    }
}

/// Has the provider write the result into `buffer`, then ends the call.
pub fn XAsyncGetResult(
    block: *mut AsyncBlock,
    identity: *const c_void,
    buffer_size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let calls = lock(&CALLS);
    let hr = status(block);
    let size = words(block).1.load(Ordering::Acquire);
    if hr < 0 || size == 0 {
        if hr >= 0 && !used.is_null() {
            // SAFETY: checked non-null.
            unsafe { used.write(0) };
        }
        return hr;
    }
    let Some(call) = calls.get(&(block as usize)).cloned() else {
        return E_ILLEGAL_METHOD_CALL;
    };
    if call.identity != identity as usize {
        return E_INVALIDARG;
    }
    if buffer_size < size || buffer.is_null() {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    {
        let mut state = lock(&call.state);
        if state.consumed {
            return E_ILLEGAL_METHOD_CALL;
        }
        state.consumed = true;
        state.active += 1;
    }
    drop(calls);
    let hr = call.provider(OP_GET_RESULT, buffer_size, buffer);
    if !used.is_null() {
        // SAFETY: checked non-null.
        unsafe { used.write(size) };
    }
    remove_if_generation(&mut lock(&CALLS), call.caller, call.generation);
    call.exit_provider();
    hr
}

/// Starts a call on `block` that is already over: it completes with `hr`
/// and no result data, through the block's completion port as usual.
pub fn finished(block: *mut AsyncBlock, identity: *const c_void, hr: HRESULT) -> HRESULT {
    finished_with(
        block,
        identity,
        if hr < 0 { Err(hr) } else { Ok(Vec::new()) },
    )
}

/// Like [`finished`], with the bytes `XAsyncGetResult` hands out for
/// `identity` (an error has none).
pub fn finished_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    result: Result<Vec<u8>, HRESULT>,
) -> HRESULT {
    type Data = Result<Vec<u8>, HRESULT>;
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data; the context is the
        // boxed result until cleanup frees it.
        let data = unsafe { &*data };
        let result = data.context.cast::<Data>();
        match op {
            // SAFETY: boxed in `finished_with`; nothing runs after cleanup.
            OP_CLEANUP => drop(unsafe { Box::from_raw(result) }),
            OP_BEGIN => {
                // SAFETY: as above. Copied out: completing may clean up.
                let (hr, len) = match unsafe { &*result } {
                    Ok(bytes) => (S_OK, bytes.len()),
                    Err(hr) => (*hr, 0),
                };
                XAsyncComplete(data.block, hr, len);
            }
            // SAFETY: as above; the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                if let Ok(bytes) = &*result {
                    data.buffer
                        .cast::<u8>()
                        .copy_from(bytes.as_ptr(), bytes.len());
                }
            },
            _ => {}
        }
        S_OK
    }
    let context = Box::into_raw(Box::new(result));
    let hr = XAsyncBegin(
        block,
        context.cast(),
        identity,
        std::ptr::null(),
        Some(provider),
    );
    if hr < 0 {
        // Refused before the call existed, so no cleanup will come.
        // SAFETY: still ours.
        drop(unsafe { Box::from_raw(context) });
    }
    hr
}

/// Like [`finished_with`], but the result comes from `work`, run on a
/// thread of ours; the call stays pending until it returns (a dialog, say).
pub fn pending_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    work: impl FnOnce() -> Result<Vec<u8>, HRESULT> + Send + 'static,
) -> HRESULT {
    spawn_pending_with(block, identity, Arc::default(), work, |task| {
        std::thread::Builder::new().spawn(task).map(drop)
    })
}

fn spawn_pending_with(
    block: *mut AsyncBlock,
    identity: *const c_void,
    bytes: Arc<Mutex<Vec<u8>>>,
    work: impl FnOnce() -> Result<Vec<u8>, HRESULT> + Send + 'static,
    spawn: impl FnOnce(Background) -> std::io::Result<()>,
) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data for this operation.
        let data = unsafe { &*data };
        let state = data.context.cast::<Mutex<Vec<u8>>>();
        match op {
            // SAFETY: cleanup consumes the provider's Arc::into_raw reference once.
            OP_CLEANUP => drop(unsafe { Arc::from_raw(state) }),
            // SAFETY: the provider owns its reference until result retrieval
            // finishes, and the runtime checked the buffer's size.
            OP_GET_RESULT => unsafe {
                let bytes = lock(&*state);
                data.buffer
                    .cast::<u8>()
                    .copy_from(bytes.as_ptr(), bytes.len());
            },
            _ => {}
        }
        S_OK
    }
    let context = Arc::into_raw(Arc::clone(&bytes));
    let call = match register(
        block,
        context.cast_mut().cast(),
        identity,
        Registration::Background(provider),
    ) {
        Ok(call) => call,
        Err(hr) => {
            // SAFETY: registration failed, so no provider cleanup will run.
            drop(unsafe { Arc::from_raw(context) });
            return hr;
        }
    };
    let worker_call = Arc::clone(&call);
    let launched = spawn(Box::new(move || {
        larp_tracy::thread_name("xasync: asynchronous work");
        // Its completion can run the title's callback on this thread.
        super::placement::title_thread();
        let (hr, len) = match work() {
            Ok(result) => {
                let len = result.len();
                *lock(&bytes) = result;
                (S_OK, len)
            }
            Err(hr) => (hr, 0),
        };
        complete_call(&worker_call, hr, len);
    }));
    if let Err(error) = launched {
        tracing::warn!(%error, "could not start async worker");
        complete_call(&call, E_FAIL, 0);
    }
    S_OK
}

/// The result of a call begun with [`finished_with`] for `identity`, as a
/// `T` written through `out`.
pub fn result<T>(block: *mut AsyncBlock, identity: *const c_void, out: *mut T) -> HRESULT {
    XAsyncGetResult(
        block,
        identity,
        size_of::<T>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}

/// The bytes of a value, for [`finished_with`].
pub fn bytes<T: Copy>(value: T) -> Vec<u8> {
    // SAFETY: a `Copy` value is plain data; padding bytes are never read.
    unsafe { std::slice::from_raw_parts((&raw const value).cast::<u8>(), size_of::<T>()) }.to_vec()
}

type Work = extern "system" fn(*mut AsyncBlock) -> HRESULT;

/// Runs `work` on the block's work port as an async call of its own; its
/// return value is the call's result.
pub fn XAsyncRun(block: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
        // SAFETY: the runtime passes valid provider data.
        let data = unsafe { &*data };
        match op {
            OP_BEGIN => XAsyncSchedule(data.block, 0),
            OP_DO_WORK => {
                // SAFETY: the context is the `Work` given to `XAsyncRun`.
                let work = unsafe { std::mem::transmute::<*mut c_void, Work>(data.context) };
                work(data.block)
            }
            _ => S_OK,
        }
    }
    let Some(work) = work else {
        return E_INVALIDARG;
    };
    let identity = XAsyncRun as *const c_void;
    XAsyncBegin(
        block,
        work as *mut c_void,
        identity,
        std::ptr::null(),
        Some(provider),
    )
}

// The object `QueryApiImpl` returns. Each method takes the object first,
// then the API's arguments; slot offsets as titles call them.

pub static OBJECT: Object = Object::new("task queue", &VTABLE);

/// Its interface id is the provider's.
pub const INTERFACES: &[Interface] = &[(PROVIDER, PROVIDER, &OBJECT)];

type This = *const Object;
extern "system" fn m_get_status(_: This, b: *mut AsyncBlock, wait: u8) -> HRESULT {
    XAsyncGetStatus(b, wait != 0)
}
extern "system" fn m_get_result_size(_: This, b: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    XAsyncGetResultSize(b, out)
}
extern "system" fn m_cancel(_: This, b: *mut AsyncBlock) {
    XAsyncCancel(b)
}
extern "system" fn m_run(_: This, b: *mut AsyncBlock, work: Option<Work>) -> HRESULT {
    XAsyncRun(b, work)
}
extern "system" fn m_begin(
    _: This,
    b: *mut AsyncBlock,
    context: *mut c_void,
    identity: *const c_void,
    name: *const u8,
    provider: Option<Provider>,
) -> HRESULT {
    XAsyncBegin(b, context, identity, name, provider)
}
extern "system" fn m_schedule(_: This, b: *mut AsyncBlock, delay: u32) -> HRESULT {
    XAsyncSchedule(b, delay)
}
extern "system" fn m_complete(_: This, b: *mut AsyncBlock, hr: HRESULT, size: usize) {
    XAsyncComplete(b, hr, size)
}
extern "system" fn m_get_result(
    _: This,
    b: *mut AsyncBlock,
    identity: *const c_void,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    XAsyncGetResult(b, identity, size, buffer, used)
}
extern "system" fn m_create(
    _: This,
    work: u32,
    completion: u32,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreate(work, completion, out)
}
extern "system" fn m_create_composite(
    _: This,
    work: *const c_void,
    completion: *const c_void,
    out: *mut *const Queue,
) -> HRESULT {
    XTaskQueueCreateComposite(work, completion, out)
}
extern "system" fn m_get_port(
    _: This,
    q: *const Queue,
    port: u32,
    out: *mut *const c_void,
) -> HRESULT {
    XTaskQueueGetPort(q, port, out)
}
extern "system" fn m_duplicate(_: This, q: *const Queue, out: *mut *const Queue) -> HRESULT {
    XTaskQueueDuplicateHandle(q, out)
}
extern "system" fn m_dispatch(_: This, q: *const Queue, port: u32, timeout: u32) -> bool {
    XTaskQueueDispatch(q, port, timeout)
}
extern "system" fn m_close(_: This, q: *const Queue) {
    XTaskQueueCloseHandle(q)
}
extern "system" fn m_submit(
    _: This,
    q: *const Queue,
    port: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, 0, context, callback)
}
extern "system" fn m_submit_delayed(
    _: This,
    q: *const Queue,
    port: u32,
    delay: u32,
    context: *mut c_void,
    callback: Option<Callback>,
) -> HRESULT {
    XTaskQueueSubmitDelayedCallback(q, port, delay, context, callback)
}
extern "system" fn m_terminate(
    _: This,
    q: *const Queue,
    wait: u8,
    context: *mut c_void,
    callback: Option<TerminatedCallback>,
) -> HRESULT {
    XTaskQueueTerminate(q, wait != 0, context, callback)
}
extern "system" fn m_register_monitor(
    _: This,
    q: *const Queue,
    context: *mut c_void,
    callback: Option<MonitorCallback>,
    token: *mut u64,
) -> HRESULT {
    XTaskQueueRegisterMonitor(q, context, callback, token)
}
extern "system" fn m_unregister_monitor(_: This, q: *const Queue, token: u64) {
    XTaskQueueUnregisterMonitor(q, token)
}
extern "system" fn m_get_process_queue(_: This, out: *mut *const Queue) -> bool {
    XTaskQueueGetCurrentProcessTaskQueue(out)
}
extern "system" fn m_set_process_queue(_: This, q: *const Queue) {
    XTaskQueueSetCurrentProcessTaskQueue(q)
}
/// The runtime's debug check that the caller is not a time-critical thread,
/// which every runtime call in a title makes first.
extern "system" fn m_check_thread(_: This) {}

static VTABLE: Methods<31> = Methods([
    missing::<0> as *const (),         // 0x00 QueryInterface
    add_ref as *const (),              // 0x08 AddRef
    add_ref as *const (),              // 0x10 Release: the object is static
    m_get_status as *const (),         // 0x18
    m_get_result_size as *const (),    // 0x20
    m_cancel as *const (),             // 0x28
    m_run as *const (),                // 0x30
    m_begin as *const (),              // 0x38
    missing::<8> as *const (),         // 0x40
    m_schedule as *const (),           // 0x48
    m_complete as *const (),           // 0x50
    m_get_result as *const (),         // 0x58
    m_create as *const (),             // 0x60
    m_create_composite as *const (),   // 0x68
    m_get_port as *const (),           // 0x70
    m_duplicate as *const (),          // 0x78
    m_dispatch as *const (),           // 0x80
    m_close as *const (),              // 0x88
    m_submit as *const (),             // 0x90
    m_submit_delayed as *const (),     // 0x98
    missing::<20> as *const (),        // 0xa0 register a wait handle
    missing::<21> as *const (),        // 0xa8 unregister it
    m_terminate as *const (),          // 0xb0
    m_register_monitor as *const (),   // 0xb8
    m_unregister_monitor as *const (), // 0xc0
    m_get_process_queue as *const (),  // 0xc8
    m_set_process_queue as *const (),  // 0xd0
    missing::<27> as *const (),        // 0xd8 thread time-sensitivity
    missing::<28> as *const (),        // 0xe0
    m_check_thread as *const (),       // 0xe8
    missing::<30> as *const (),        // 0xf0
]);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn manual_queue() -> *const Queue {
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(0, 0, &mut q), S_OK);
        assert!(!q.is_null());
        q
    }

    #[test]
    fn pending_with_cancel_before_worker_finishes_does_not_uaf_or_corrupt_reused_block() {
        let q = manual_queue();
        let mut block = Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });
        let identity = 0x1111usize as *const c_void;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        assert_eq!(
            pending_with(&mut *block, identity, move || {
                let _ = rx.recv();
                let _ = done_tx.send(());
                Ok(vec![1, 2, 3, 4])
            }),
            S_OK
        );
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

        // Cancel while the worker is still blocked: triggers OP_CLEANUP immediately.
        XAsyncCancel(&mut *block);
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_ABORT);

        // Immediately reuse the exact same AsyncBlock for a new pending call.
        let (tx2, rx2) = std::sync::mpsc::channel::<()>();
        let identity2 = 0x2222usize as *const c_void;
        assert_eq!(
            pending_with(&mut *block, identity2, move || {
                let _ = rx2.recv();
                Ok(vec![9, 8])
            }),
            S_OK
        );

        // Let the first (canceled) worker complete; it must not UAF or complete call #2.
        tx.send(()).unwrap();
        done_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

        // Now complete call #2 and verify its exact result.
        tx2.send(()).unwrap();
        assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);
        let mut out = [0u8; 2];
        let mut used = 0usize;
        assert_eq!(XAsyncGetResult(&mut *block, identity2, out.len(), out.as_mut_ptr().cast(), &mut used), S_OK);
        assert_eq!(used, 2);
        assert_eq!(out, [9, 8]);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn get_result_claims_call_exclusively_under_concurrent_callers() {
        let q = manual_queue();
        let identity = 0x3333usize as *const c_void;
        for _ in 0..32 {
            let mut block = Box::new(AsyncBlock {
                queue: q,
                context: std::ptr::null_mut(),
                callback: None,
                internal: [0; 4],
            });
            assert_eq!(finished_with(&mut *block, identity, Ok(vec![0xDE, 0xAD, 0xBE, 0xEF])), S_OK);
            assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);

            // A too-small buffer must fail without consuming the call.
            let mut tiny = [0u8; 2];
            assert_eq!(
                XAsyncGetResult(&mut *block, identity, tiny.len(), tiny.as_mut_ptr().cast(), std::ptr::null_mut()),
                E_NOT_SUFFICIENT_BUFFER
            );

            let block_addr = (&mut *block as *mut AsyncBlock) as usize;
            let id_addr = identity as usize;
            let barrier = Arc::new(Barrier::new(2));
            let b1 = barrier.clone();
            let t1 = std::thread::spawn(move || {
                let mut buf = [0u8; 4];
                b1.wait();
                let hr = XAsyncGetResult(
                    block_addr as *mut AsyncBlock,
                    id_addr as *const c_void,
                    buf.len(),
                    buf.as_mut_ptr().cast(),
                    std::ptr::null_mut(),
                );
                (hr, buf)
            });
            let mut buf2 = [0u8; 4];
            barrier.wait();
            let hr2 = XAsyncGetResult(&mut *block, identity, buf2.len(), buf2.as_mut_ptr().cast(), std::ptr::null_mut());
            let (hr1, buf1) = t1.join().unwrap();

            assert!(
                (hr1 == S_OK && buf1 == [0xDE, 0xAD, 0xBE, 0xEF] && hr2 == E_ILLEGAL_METHOD_CALL)
                    || (hr2 == S_OK && buf2 == [0xDE, 0xAD, 0xBE, 0xEF] && hr1 == E_ILLEGAL_METHOD_CALL),
                "unexpected results: hr1={hr1:#x} hr2={hr2:#x}"
            );
        }
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn delayed_callback_on_terminated_queue_runs_canceled_and_is_not_enqueued() {
        extern "system" fn cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: points to an `AtomicUsize` kept alive until after terminate returns.
            let flag = unsafe { &*ctx.cast::<AtomicUsize>() };
            flag.store(if canceled { 2 } else { 1 }, Ordering::Release);
        }

        let q = manual_queue();
        let state = Box::new(AtomicUsize::new(0));
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(
                q,
                WORK,
                25,
                (&*state as *const AtomicUsize).cast_mut().cast(),
                Some(cb),
            ),
            S_OK
        );
        assert_eq!(XTaskQueueTerminate(q, true, std::ptr::null_mut(), None), S_OK);

        // With `wait = true`, the delayed callback must ALREADY have run canceled
        // before `XTaskQueueTerminate` returns.
        assert_eq!(
            state.load(Ordering::Acquire),
            2,
            "delayed callback must complete with canceled=true before wait=true returns"
        );
        assert!(!XTaskQueueDispatch(q, WORK, 0), "terminated queue must not enqueue delayed task");
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_wait_true_cancels_long_delayed_callback_before_termination_callback() {
        struct Ctx {
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn delayed_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `Ctx` outlives `XTaskQueueTerminate(wait=true)`.
            let ctx = unsafe { &*ctx.cast::<Ctx>() };
            lock(&ctx.events).push(if canceled { "delayed_canceled" } else { "delayed_ran" });
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            // SAFETY: `Ctx` outlives `XTaskQueueTerminate(wait=true)`.
            let ctx = unsafe { &*ctx.cast::<Ctx>() };
            lock(&ctx.events).push("terminated");
        }

        let q = manual_queue();
        let ctx = Box::new(Ctx {
            events: Mutex::new(Vec::new()),
        });
        let raw_ctx = (&*ctx as *const Ctx).cast_mut().cast();

        // A multi-second delay must be woken promptly on termination rather than
        // blocking for the full delay duration.
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 5_000, raw_ctx, Some(delayed_cb)),
            S_OK
        );
        let started = Instant::now();
        assert_eq!(XTaskQueueTerminate(q, true, raw_ctx, Some(term_cb)), S_OK);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "termination should wake delayed submissions promptly, took {:?}",
            started.elapsed()
        );
        assert_eq!(*lock(&ctx.events), vec!["delayed_canceled", "terminated"]);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q, WORK, 0, raw_ctx, Some(delayed_cb)),
            E_ABORT
        );
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn terminate_wait_true_blocks_until_in_flight_manual_and_immediate_callbacks_finish() {
        struct InFlightCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn work_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `InFlightCtx` outlives both worker and terminate threads.
            let ctx = unsafe { &*ctx.cast::<InFlightCtx>() };
            assert!(!canceled, "in-flight callback started before termination");
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
            lock(&ctx.events).push("in_flight_done");
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            // SAFETY: `InFlightCtx` outlives terminate.
            let ctx = unsafe { &*ctx.cast::<InFlightCtx>() };
            lock(&ctx.events).push("terminated");
        }

        // Exercise both Mode::Manual (0) and Mode::Immediate (3).
        for mode in [0u32, 3u32] {
            let mut q = std::ptr::null();
            assert_eq!(XTaskQueueCreate(mode, 0, &mut q), S_OK);

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let ctx = Arc::new(InFlightCtx {
                entered_tx: Mutex::new(Some(entered_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                events: Mutex::new(Vec::new()),
            });
            let ctx_ptr = Arc::as_ptr(&ctx) as usize;
            let q_addr = q as usize;

            let runner = if mode == 0 {
                assert_eq!(
                    XTaskQueueSubmitDelayedCallback(q, WORK, 0, ctx_ptr as *mut c_void, Some(work_cb)),
                    S_OK
                );
                std::thread::spawn(move || {
                    assert!(XTaskQueueDispatch(q_addr as *const Queue, WORK, INFINITE));
                })
            } else {
                std::thread::spawn(move || {
                    assert_eq!(
                        XTaskQueueSubmitDelayedCallback(
                            q_addr as *const Queue,
                            WORK,
                            0,
                            ctx_ptr as *mut c_void,
                            Some(work_cb),
                        ),
                        S_OK
                    );
                })
            };

            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            let (term_done_tx, term_done_rx) = std::sync::mpsc::channel();
            let terminator = std::thread::spawn(move || {
                let hr = XTaskQueueTerminate(
                    q_addr as *const Queue,
                    true,
                    ctx_ptr as *mut c_void,
                    Some(term_cb),
                );
                let _ = term_done_tx.send(hr);
            });

            assert!(
                term_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "wait=true must block while mode={mode} callback is in flight"
            );
            assert!(
                lock(&ctx.events).is_empty(),
                "termination callback must not run while mode={mode} callback is in flight"
            );

            release_tx.send(()).unwrap();
            assert_eq!(term_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), S_OK);
            terminator.join().unwrap();
            runner.join().unwrap();

            assert_eq!(*lock(&ctx.events), vec!["in_flight_done", "terminated"]);
            XTaskQueueCloseHandle(q);
        }
    }

    #[test]
    fn terminate_wait_true_tracks_thread_pool_and_serialized_ports() {
        struct PortCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn blocking_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `PortCtx` outlives termination.
            let ctx = unsafe { &*ctx.cast::<PortCtx>() };
            assert!(!canceled, "first callback started before termination");
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
            lock(&ctx.events).push("in_flight_done");
        }
        extern "system" fn queued_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `PortCtx` outlives termination.
            let ctx = unsafe { &*ctx.cast::<PortCtx>() };
            lock(&ctx.events).push(if canceled { "queued_canceled" } else { "queued_ran" });
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            // SAFETY: `PortCtx` outlives termination.
            let ctx = unsafe { &*ctx.cast::<PortCtx>() };
            lock(&ctx.events).push("terminated");
        }

        // 1 = Mode::ThreadPool, 2 = Mode::Serialized
        for mode in [1u32, 2u32] {
            let mut q = std::ptr::null();
            assert_eq!(XTaskQueueCreate(mode, mode, &mut q), S_OK);

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let ctx = Arc::new(PortCtx {
                entered_tx: Mutex::new(Some(entered_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                events: Mutex::new(Vec::new()),
            });
            let ctx_ptr = Arc::as_ptr(&ctx) as usize;
            let q_addr = q as usize;

            assert_eq!(
                XTaskQueueSubmitDelayedCallback(q, WORK, 0, ctx_ptr as *mut c_void, Some(blocking_cb)),
                S_OK
            );
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            if mode == 2 {
                // Serialized worker is blocked in `blocking_cb`, so this second task stays queued.
                assert_eq!(
                    XTaskQueueSubmitDelayedCallback(
                        q,
                        WORK,
                        0,
                        ctx_ptr as *mut c_void,
                        Some(queued_cb),
                    ),
                    S_OK
                );
            } else {
                // Delayed task on the thread-pool completion port must also cancel before termination ends.
                assert_eq!(
                    XTaskQueueSubmitDelayedCallback(
                        q,
                        COMPLETION,
                        5_000,
                        ctx_ptr as *mut c_void,
                        Some(queued_cb),
                    ),
                    S_OK
                );
            }

            let (term_done_tx, term_done_rx) = std::sync::mpsc::channel();
            let terminator = std::thread::spawn(move || {
                let hr = XTaskQueueTerminate(
                    q_addr as *const Queue,
                    true,
                    ctx_ptr as *mut c_void,
                    Some(term_cb),
                );
                let _ = term_done_tx.send(hr);
            });

            assert!(
                term_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "wait=true must wait for mode={mode} in-flight callback"
            );

            release_tx.send(()).unwrap();
            assert_eq!(term_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), S_OK);
            terminator.join().unwrap();

            let events = lock(&ctx.events).clone();
            assert_eq!(events.len(), 3, "unexpected events for mode={mode}: {events:?}");
            assert!(events.contains(&"queued_canceled"), "missing queued_canceled: {events:?}");
            assert!(events.contains(&"in_flight_done"), "missing in_flight_done: {events:?}");
            assert_eq!(events.last(), Some(&"terminated"), "terminated must run last: {events:?}");
            XTaskQueueCloseHandle(q);
        }
    }

    #[test]
    fn terminate_wait_false_returns_promptly_and_runs_callback_asynchronously() {
        // Case A: empty queue must NOT invoke the termination callback synchronously.
        struct AsyncOnlyCtx {
            caller_tid: std::thread::ThreadId,
            allow_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            done_tx: Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
        }
        extern "system" fn async_only_term_cb(ctx: *mut c_void) {
            // SAFETY: `AsyncOnlyCtx` lives until `done_rx` receives.
            let ctx = unsafe { &*ctx.cast::<AsyncOnlyCtx>() };
            if let Some(rx) = lock(&ctx.allow_rx).take() {
                let _ = rx.recv();
            }
            if let Some(tx) = lock(&ctx.done_tx).take() {
                let _ = tx.send(std::thread::current().id());
            }
        }

        let q = manual_queue();
        let (allow_tx, allow_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ctx = Box::new(AsyncOnlyCtx {
            caller_tid: std::thread::current().id(),
            allow_rx: Mutex::new(Some(allow_rx)),
            done_tx: Mutex::new(Some(done_tx)),
        });
        let raw_ctx = (&*ctx as *const AsyncOnlyCtx).cast_mut().cast();

        // If `async_only_term_cb` were invoked synchronously, it would block on
        // `allow_rx` and never reach `allow_tx.send(())`.
        assert_eq!(XTaskQueueTerminate(q, false, raw_ctx, Some(async_only_term_cb)), S_OK);
        allow_tx.send(()).unwrap();
        let cb_tid = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(cb_tid, ctx.caller_tid, "wait=false callback must run asynchronously");
        XTaskQueueCloseHandle(q);

        // Case B: with in-flight work, `wait=false` returns promptly and defers the
        // termination callback until after the in-flight callback completes.
        struct DeferredCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            term_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn in_flight_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `DeferredCtx` lives until after `term_rx` receives.
            let ctx = unsafe { &*ctx.cast::<DeferredCtx>() };
            assert!(!canceled);
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
            lock(&ctx.events).push("in_flight_done");
        }
        extern "system" fn deferred_term_cb(ctx: *mut c_void) {
            // SAFETY: `DeferredCtx` lives until after `term_rx` receives.
            let ctx = unsafe { &*ctx.cast::<DeferredCtx>() };
            lock(&ctx.events).push("terminated");
            if let Some(tx) = lock(&ctx.term_tx).take() {
                let _ = tx.send(());
            }
        }

        let mut q2 = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q2), S_OK);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (term_tx, term_rx) = std::sync::mpsc::channel();
        let ctx2 = Box::new(DeferredCtx {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            term_tx: Mutex::new(Some(term_tx)),
            events: Mutex::new(Vec::new()),
        });
        let raw_ctx2 = (&*ctx2 as *const DeferredCtx).cast_mut().cast();

        assert_eq!(XTaskQueueSubmitDelayedCallback(q2, WORK, 0, raw_ctx2, Some(in_flight_cb)), S_OK);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(XTaskQueueTerminate(q2, false, raw_ctx2, Some(deferred_term_cb)), S_OK);
        assert!(
            term_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "termination callback must wait for in-flight work even with wait=false"
        );

        release_tx.send(()).unwrap();
        term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(*lock(&ctx2.events), vec!["in_flight_done", "terminated"]);
        XTaskQueueCloseHandle(q2);
    }

    #[test]
    fn terminate_composite_queue_only_cancels_terminating_queues_tasks() {
        struct Record {
            events: Mutex<Vec<(&'static str, bool)>>,
        }
        extern "system" fn base_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `Record` outlives all callbacks and queues.
            let rec = unsafe { &*ctx.cast::<Record>() };
            lock(&rec.events).push(("base", canceled));
        }
        extern "system" fn comp_cb(ctx: *mut c_void, canceled: bool) {
            // SAFETY: `Record` outlives all callbacks and queues.
            let rec = unsafe { &*ctx.cast::<Record>() };
            lock(&rec.events).push(("comp", canceled));
        }

        // Manual shared ports: terminating the composite queue cancels only its own tasks
        // and leaves the base queue's tasks queued and runnable.
        let base = manual_queue();
        let mut work_port = std::ptr::null();
        let mut comp_port = std::ptr::null();
        assert_eq!(XTaskQueueGetPort(base, WORK, &mut work_port), S_OK);
        assert_eq!(XTaskQueueGetPort(base, COMPLETION, &mut comp_port), S_OK);
        let mut composite = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(work_port, comp_port, &mut composite), S_OK);

        let rec = Box::new(Record {
            events: Mutex::new(Vec::new()),
        });
        let raw_rec = (&*rec as *const Record).cast_mut().cast();

        assert_eq!(XTaskQueueSubmitDelayedCallback(base, WORK, 0, raw_rec, Some(base_cb)), S_OK);
        assert_eq!(XTaskQueueSubmitDelayedCallback(composite, WORK, 0, raw_rec, Some(comp_cb)), S_OK);
        assert_eq!(XTaskQueueSubmitDelayedCallback(base, WORK, 0, raw_rec, Some(base_cb)), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(composite, COMPLETION, 0, raw_rec, Some(comp_cb)),
            S_OK
        );

        assert_eq!(XTaskQueueTerminate(composite, true, std::ptr::null_mut(), None), S_OK);
        assert_eq!(
            *lock(&rec.events),
            vec![("comp", true), ("comp", true)],
            "only composite queue tasks should be canceled on terminate"
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(composite, WORK, 0, raw_rec, Some(comp_cb)),
            E_ABORT
        );
        assert!(!XTaskQueueDispatch(composite, WORK, 0));

        // Base queue's two tasks must still be intact and run uncanceled.
        assert!(XTaskQueueDispatch(base, WORK, 0));
        assert!(XTaskQueueDispatch(base, WORK, 0));
        assert!(!XTaskQueueDispatch(base, WORK, 0));
        assert_eq!(
            *lock(&rec.events),
            vec![("comp", true), ("comp", true), ("base", false), ("base", false)]
        );

        XTaskQueueCloseHandle(composite);
        XTaskQueueCloseHandle(base);

        // Serialized shared port: while a base task is running, terminating a composite
        // queue cancels only the composite task queued behind it and leaves a subsequent
        // base task intact to execute uncanceled.
        struct SerCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            done_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            events: Mutex<Vec<(&'static str, bool)>>,
        }
        extern "system" fn ser_blocker(ctx: *mut c_void, canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<SerCtx>() };
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
            lock(&ctx.events).push(("base_first", canceled));
        }
        extern "system" fn ser_comp(ctx: *mut c_void, canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<SerCtx>() };
            lock(&ctx.events).push(("comp_queued", canceled));
        }
        extern "system" fn ser_base_second(ctx: *mut c_void, canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<SerCtx>() };
            lock(&ctx.events).push(("base_second", canceled));
            if let Some(tx) = lock(&ctx.done_tx).take() {
                let _ = tx.send(());
            }
        }

        let mut ser_base = std::ptr::null();
        assert_eq!(XTaskQueueCreate(2, 2, &mut ser_base), S_OK);
        let mut ser_w = std::ptr::null();
        let mut ser_c = std::ptr::null();
        assert_eq!(XTaskQueueGetPort(ser_base, WORK, &mut ser_w), S_OK);
        assert_eq!(XTaskQueueGetPort(ser_base, COMPLETION, &mut ser_c), S_OK);
        let mut ser_comp_q = std::ptr::null();
        assert_eq!(XTaskQueueCreateComposite(ser_w, ser_c, &mut ser_comp_q), S_OK);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let ser_ctx = Box::new(SerCtx {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            done_tx: Mutex::new(Some(done_tx)),
            events: Mutex::new(Vec::new()),
        });
        let raw_ser = (&*ser_ctx as *const SerCtx).cast_mut().cast();

        assert_eq!(XTaskQueueSubmitDelayedCallback(ser_base, WORK, 0, raw_ser, Some(ser_blocker)), S_OK);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(XTaskQueueSubmitDelayedCallback(ser_comp_q, WORK, 0, raw_ser, Some(ser_comp)), S_OK);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(ser_base, WORK, 0, raw_ser, Some(ser_base_second)),
            S_OK
        );

        // Terminating `ser_comp_q` must NOT block on `ser_base`'s in-flight task, and must
        // cancel only `ser_comp_q`'s queued task.
        assert_eq!(XTaskQueueTerminate(ser_comp_q, true, std::ptr::null_mut(), None), S_OK);
        assert_eq!(*lock(&ser_ctx.events), vec![("comp_queued", true)]);

        // Now release `ser_base`'s first task; its second task must still run uncanceled.
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            *lock(&ser_ctx.events),
            vec![("comp_queued", true), ("base_first", false), ("base_second", false)]
        );

        XTaskQueueCloseHandle(ser_comp_q);
        XTaskQueueCloseHandle(ser_base);
    }

    #[test]
    fn closing_last_handle_with_queued_work_does_not_leak_queue() {
        extern "system" fn noop_cb(_ctx: *mut c_void, _canceled: bool) {}

        // 1. Manual queue closed without terminating or draining queued tasks:
        //    Queue, its Port, and QueueAccounting must all be freed immediately.
        let q = Queue::new([Port::new(Mode::Manual), Port::new(Mode::Manual)]);
        let weak_q = Arc::downgrade(&q);
        let weak_port = Arc::downgrade(&q.ports[WORK as usize]);
        let weak_acc = Arc::downgrade(&q.accounting);
        let handle = Arc::into_raw(q);

        assert_eq!(
            XTaskQueueSubmitDelayedCallback(handle, WORK, 0, std::ptr::null_mut(), Some(noop_cb)),
            S_OK
        );
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(handle, WORK, 0, std::ptr::null_mut(), Some(noop_cb)),
            S_OK
        );
        XTaskQueueCloseHandle(handle);

        assert!(
            weak_q.upgrade().is_none(),
            "closing the last handle with queued manual tasks must not leak Queue"
        );
        assert!(
            weak_port.upgrade().is_none(),
            "closing the last handle with queued manual tasks must not leak Port"
        );
        assert!(
            weak_acc.upgrade().is_none(),
            "closing the last handle with queued manual tasks must not leak QueueAccounting"
        );

        // 2. Serialized queue closed without terminating while a task is in flight
        //    and another is queued behind it: Queue drops immediately (no cycle),
        //    and QueueAccounting drops once the queued work completes.
        struct SerCloseCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            second_done_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        extern "system" fn ser_block(ctx: *mut c_void, _canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<SerCloseCtx>() };
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
        }
        extern "system" fn ser_second(ctx: *mut c_void, _canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<SerCloseCtx>() };
            if let Some(tx) = lock(&ctx.second_done_tx).take() {
                let _ = tx.send(());
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (second_done_tx, second_done_rx) = std::sync::mpsc::channel();
        let ser_ctx = Box::new(SerCloseCtx {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            second_done_tx: Mutex::new(Some(second_done_tx)),
        });
        let raw_ser = (&*ser_ctx as *const SerCloseCtx).cast_mut().cast();

        let ser_q = Queue::new([Port::new(Mode::Serialized), Port::new(Mode::Manual)]);
        let weak_ser_q = Arc::downgrade(&ser_q);
        let weak_ser_acc = Arc::downgrade(&ser_q.accounting);
        let ser_handle = Arc::into_raw(ser_q);

        assert_eq!(XTaskQueueSubmitDelayedCallback(ser_handle, WORK, 0, raw_ser, Some(ser_block)), S_OK);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(XTaskQueueSubmitDelayedCallback(ser_handle, WORK, 0, raw_ser, Some(ser_second)), S_OK);

        // Close the final handle while task 1 is in flight and task 2 is queued.
        XTaskQueueCloseHandle(ser_handle);
        assert!(
            weak_ser_q.upgrade().is_none(),
            "closing the last handle with queued serialized tasks must free Queue immediately"
        );

        release_tx.send(()).unwrap();
        second_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak_ser_acc.upgrade().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            weak_ser_acc.upgrade().is_none(),
            "QueueAccounting must drop once the serialized worker finishes queued tasks"
        );
    }

    #[test]
    fn terminate_wait_false_then_close_still_runs_callback_and_frees_state() {
        struct CloseAfterTermCtx {
            entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            term_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        extern "system" fn in_flight(ctx: *mut c_void, _canceled: bool) {
            let ctx = unsafe { &*ctx.cast::<CloseAfterTermCtx>() };
            if let Some(tx) = lock(&ctx.entered_tx).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&ctx.release_rx).take() {
                let _ = rx.recv();
            }
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            let ctx = unsafe { &*ctx.cast::<CloseAfterTermCtx>() };
            if let Some(tx) = lock(&ctx.term_tx).take() {
                let _ = tx.send(());
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (term_tx, term_rx) = std::sync::mpsc::channel();
        let ctx = Box::new(CloseAfterTermCtx {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            term_tx: Mutex::new(Some(term_tx)),
        });
        let raw_ctx = (&*ctx as *const CloseAfterTermCtx).cast_mut().cast();

        let q = Queue::new([Port::new(Mode::ThreadPool), Port::new(Mode::ThreadPool)]);
        let weak_q = Arc::downgrade(&q);
        let weak_acc = Arc::downgrade(&q.accounting);
        let handle = Arc::into_raw(q);

        assert_eq!(XTaskQueueSubmitDelayedCallback(handle, WORK, 0, raw_ctx, Some(in_flight)), S_OK);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        assert_eq!(XTaskQueueTerminate(handle, false, raw_ctx, Some(term_cb)), S_OK);
        XTaskQueueCloseHandle(handle);
        assert!(
            weak_q.upgrade().is_none(),
            "Queue must drop immediately when closed after wait=false terminate"
        );

        release_tx.send(()).unwrap();
        term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak_acc.upgrade().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            weak_acc.upgrade().is_none(),
            "QueueAccounting must drop once the async termination callback finishes"
        );
    }

    #[test]
    fn get_status_wait_never_returns_e_pending_during_cleanup_window_and_allows_reuse() {
        struct CleanupGate {
            in_cleanup_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            saw_status_in_cleanup: AtomicUsize,
        }
        extern "system" fn gated_provider(op: u32, data: *const ProviderData) -> HRESULT {
            // SAFETY: valid provider data; context points to `CleanupGate` kept alive for the test.
            let data = unsafe { &*data };
            if op == OP_CLEANUP {
                let gate = unsafe { &*data.context.cast::<CleanupGate>() };
                // Re-entrantly querying status and attempting completion inside OP_CLEANUP
                // must neither deadlock nor observe a prematurely published terminal status.
                let st = XAsyncGetStatus(data.block, false);
                gate.saw_status_in_cleanup.store(st as u32 as usize, Ordering::Release);
                XAsyncComplete(data.block, E_INVALIDARG, 0);
                if let Some(tx) = lock(&gate.in_cleanup_tx).take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = lock(&gate.release_rx).take() {
                    let _ = rx.recv();
                }
            }
            S_OK
        }
        extern "system" fn noop_provider(_op: u32, _data: *const ProviderData) -> HRESULT {
            S_OK
        }

        let q = manual_queue();
        // Exercise both zero-size success (`S_OK`, 0) and failure (`E_ABORT`, 0) paths.
        for terminal in [S_OK, E_ABORT] {
            let mut block = Box::new(AsyncBlock {
                queue: q,
                context: std::ptr::null_mut(),
                callback: None,
                internal: [0; 4],
            });
            let (in_cleanup_tx, in_cleanup_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let gate = Box::new(CleanupGate {
                in_cleanup_tx: Mutex::new(Some(in_cleanup_tx)),
                release_rx: Mutex::new(Some(release_rx)),
                saw_status_in_cleanup: AtomicUsize::new(0),
            });
            let raw_gate = (&*gate as *const CleanupGate).cast_mut().cast();

            assert_eq!(
                XAsyncBegin(&mut *block, raw_gate, std::ptr::null(), std::ptr::null(), Some(gated_provider)),
                S_OK
            );

            let block_addr = (&mut *block as *mut AsyncBlock) as usize;
            let completer = std::thread::spawn(move || {
                XAsyncComplete(block_addr as *mut AsyncBlock, terminal, 0);
            });
            in_cleanup_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                gate.saw_status_in_cleanup.load(Ordering::Acquire) as u32 as i32,
                E_PENDING,
                "status must stay E_PENDING while OP_CLEANUP runs"
            );
            assert_eq!(XAsyncGetStatus(&mut *block, false), E_PENDING);

            let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let hr = XAsyncGetStatus(block_addr as *mut AsyncBlock, true);
                let _ = waiter_tx.send(hr);
            });
            assert!(
                waiter_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "XAsyncGetStatus(wait=true) must block during OP_CLEANUP instead of returning E_PENDING"
            );

            release_tx.send(()).unwrap();
            let got = waiter_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(got, terminal, "wait=true must observe exact terminal status");
            waiter.join().unwrap();
            completer.join().unwrap();

            // Immediately reusing the same AsyncBlock address after wait=true returns must succeed.
            assert_eq!(
                XAsyncBegin(&mut *block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(noop_provider)),
                S_OK
            );
            XAsyncComplete(&mut *block, S_OK, 0);
            assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);
        }
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn get_status_wait_concurrent_stress_never_returns_e_pending() {
        extern "system" fn noop_provider(_op: u32, _data: *const ProviderData) -> HRESULT {
            S_OK
        }

        let q = manual_queue();
        for round in 0..128usize {
            let terminal = if round % 2 == 0 { S_OK } else { E_ABORT };
            let mut block = Box::new(AsyncBlock {
                queue: q,
                context: std::ptr::null_mut(),
                callback: None,
                internal: [0; 4],
            });
            assert_eq!(
                XAsyncBegin(&mut *block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(noop_provider)),
                S_OK
            );

            let block_addr = (&mut *block as *mut AsyncBlock) as usize;
            let barrier = Arc::new(Barrier::new(2));
            let b1 = Arc::clone(&barrier);
            let completer = std::thread::spawn(move || {
                b1.wait();
                XAsyncComplete(block_addr as *mut AsyncBlock, terminal, 0);
            });
            barrier.wait();
            let hr = XAsyncGetStatus(&mut *block, true);
            completer.join().unwrap();
            assert_eq!(hr, terminal, "round {round}: wait=true must never return E_PENDING");
        }
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn pool_idle_workers_expire_above_floor_and_nested_callbacks_never_deadlock() {
        let pool = Arc::new(Pool::new());
        let exited = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let p = Arc::clone(&pool);
            let e = Arc::clone(&exited);
            handles.push(std::thread::spawn(move || {
                p.work_with(2, Duration::from_millis(60));
                e.fetch_add(1, Ordering::SeqCst);
            }));
        }
        std::thread::sleep(Duration::from_millis(260));
        // 5 idle workers above floor 2 -> exactly 3 expire, 2 remain parked.
        assert_eq!(exited.load(Ordering::SeqCst), 3);
        assert_eq!(lock(&pool.state).1, 2);

        // Nested blocking callbacks on the global unbounded pool must never deadlock
        // even when more nested waiters run simultaneously than POOL_IDLE_FLOOR.
        const DEPTH: usize = POOL_IDLE_FLOOR + 4;
        struct NestedState {
            done: [AtomicBool; DEPTH],
        }
        extern "system" fn nested_cb(context: *mut c_void, _canceled: bool) {
            // SAFETY: context points to the live NestedState inside the test frame.
            let (state, idx) = unsafe { &*context.cast::<(&'static NestedState, usize)>() };
            let idx = *idx;
            if idx + 1 < DEPTH {
                while !state.done[idx + 1].load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
            state.done[idx].store(true, Ordering::Release);
        }
        let nested = Box::leak(Box::new(NestedState {
            done: std::array::from_fn(|_| AtomicBool::new(false)),
        }));
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(1, 1, &mut q), S_OK);
        assert!(!q.is_null());
        let mut args = Vec::with_capacity(DEPTH);
        for idx in 0..DEPTH {
            args.push(Box::new((&*nested, idx)));
        }
        for arg in &mut args {
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(
                    q,
                    WORK,
                    0,
                    arg.as_mut() as *mut _ as *mut c_void,
                    Some(nested_cb),
                ),
                S_OK
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !nested.done.iter().all(|d| d.load(Ordering::Acquire)) {
            assert!(Instant::now() < deadline, "nested blocking callbacks deadlocked");
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in handles {
            let _ = h;
        }
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn immediate_task_and_monitor_unregistration_and_reentrant_terminate() {
        extern "system" fn noop(_: *mut c_void, _: bool) {}
        extern "system" fn terminate(context: *mut c_void, _: bool) {
            XTaskQueueTerminate(context.cast(), false, std::ptr::null_mut(), None);
        }
        extern "system" fn observe(context: *mut c_void, handle: *const Queue, _: u32) {
            let observed = unsafe { &*context.cast::<AtomicUsize>() };
            let q = queue(handle).unwrap();
            observed.store(lock(&q.accounting.term).outstanding, Ordering::Relaxed);
        }

        let q = Queue::new([Port::new(Mode::Immediate), Port::new(Mode::Manual)]);
        let handle = Arc::as_ptr(&q);
        let observed = AtomicUsize::new(0);
        let mut token = 0;
        assert_eq!(
            XTaskQueueRegisterMonitor(
                handle,
                std::ptr::from_ref(&observed).cast_mut().cast(),
                Some(observe),
                &mut token
            ),
            S_OK
        );
        assert_eq!(
            q.submit(WORK, 0, Task::new(handle.cast_mut().cast(), terminate)),
            S_OK
        );
        assert!(q.is_terminated());
        assert_eq!(observed.load(Ordering::Relaxed), 1);
        assert_eq!(lock(&q.accounting.term).outstanding, 0);
        assert_eq!(
            XTaskQueueTerminate(handle, true, std::ptr::null_mut(), None),
            S_OK
        );
        XTaskQueueUnregisterMonitor(handle, token);

        #[derive(Default)]
        struct Probe {
            token: AtomicU64,
            results: Mutex<Vec<(bool, HRESULT, bool, HRESULT)>>,
        }
        extern "system" fn monitor(context: *mut c_void, q: *const Queue, port: u32) {
            let probe = unsafe { &*context.cast::<Probe>() };
            XTaskQueueUnregisterMonitor(q, probe.token.load(Ordering::Relaxed));
            let dispatched = XTaskQueueDispatch(q, port, 0);
            let wait = XTaskQueueTerminate(q, true, std::ptr::null_mut(), None);
            let terminated = queue(q).unwrap().is_terminated();
            let retry = XTaskQueueTerminate(q, false, std::ptr::null_mut(), None);
            lock(&probe.results).push((dispatched, wait, terminated, retry));
        }

        let q2 = manual_queue();
        let probe = Probe::default();
        let mut tok2 = 0;
        assert_eq!(
            XTaskQueueRegisterMonitor(
                q2,
                std::ptr::from_ref(&probe).cast_mut().cast(),
                Some(monitor),
                &mut tok2
            ),
            S_OK
        );
        probe.token.store(tok2, Ordering::Relaxed);
        assert_eq!(
            XTaskQueueSubmitDelayedCallback(q2, WORK, 0, std::ptr::null_mut(), Some(noop)),
            S_OK
        );
        assert_eq!(
            *lock(&probe.results),
            [(true, E_ILLEGAL_METHOD_CALL, false, S_OK)]
        );
        assert!(lock(&queue(q2).unwrap().monitors).is_empty());
        assert_eq!(
            XTaskQueueTerminate(q2, true, std::ptr::null_mut(), None),
            S_OK
        );
        XTaskQueueCloseHandle(q2);
    }

    #[test]
    fn provider_keeps_private_block_and_queue_through_result_or_cancel() {
        #[derive(Default)]
        struct Probe {
            operations: Mutex<Vec<(u32, usize, usize, HRESULT)>>,
            completions: Mutex<Vec<(usize, HRESULT)>>,
        }
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            let (data, probe) = unsafe { (&*data, &*(*data).context.cast::<Probe>()) };
            let handle = unsafe { (*data.block).queue };
            lock(&probe.operations).push((
                op,
                data.block as usize,
                handle as usize,
                XAsyncGetStatus(data.block, false),
            ));
            if op == OP_DO_WORK {
                XAsyncComplete(data.block, S_OK, 1);
                return E_PENDING;
            }
            if op == OP_GET_RESULT {
                unsafe { data.buffer.cast::<u8>().write(17) };
            }
            S_OK
        }
        extern "system" fn completed(block: *mut AsyncBlock) {
            let probe = unsafe { &*(*block).context.cast::<Probe>() };
            lock(&probe.completions).push((block as usize, XAsyncGetStatus(block, false)));
        }

        for cancel in [false, true] {
            let probe = Probe::default();
            let mut q = std::ptr::null();
            assert_eq!(XTaskQueueCreate(3, 3, &mut q), S_OK);
            let mut block = AsyncBlock {
                queue: q,
                context: std::ptr::from_ref(&probe).cast_mut().cast(),
                callback: Some(completed),
                internal: [0; 4],
            };
            let caller = &raw mut block;
            let handle = q as usize;
            let retained = Arc::downgrade(&queue(q).unwrap());
            assert_eq!(
                XAsyncBegin(
                    caller,
                    block.context,
                    std::ptr::null(),
                    std::ptr::null(),
                    Some(provider)
                ),
                S_OK
            );
            let private = lock(&probe.operations)[0].1;
            assert_ne!(private, caller as usize);
            let provider_block = private as *mut AsyncBlock;
            assert!(Arc::ptr_eq(
                &call(caller).unwrap(),
                &call(provider_block).unwrap()
            ));
            XTaskQueueCloseHandle(q);
            assert!(retained.upgrade().is_some());

            if cancel {
                XAsyncCancel(caller);
                assert_eq!(
                    *lock(&probe.operations),
                    [
                        (OP_BEGIN, private, handle, E_PENDING),
                        (OP_CANCEL, private, handle, E_PENDING),
                        (OP_CLEANUP, private, handle, E_PENDING),
                    ]
                );
            } else {
                assert_eq!(XAsyncSchedule(caller, 0), S_OK);
                assert!(retained.upgrade().is_some());
                let mut size = 0;
                assert_eq!(XAsyncGetResultSize(provider_block, &mut size), S_OK);
                assert_eq!(size, 1);
                let mut byte = 0u8;
                assert_eq!(result(caller, std::ptr::null(), &mut byte), S_OK);
                assert_eq!(byte, 17);
                assert_eq!(
                    *lock(&probe.operations),
                    [
                        (OP_BEGIN, private, handle, E_PENDING),
                        (OP_DO_WORK, private, handle, E_PENDING),
                        (OP_GET_RESULT, private, handle, S_OK),
                        (OP_CLEANUP, private, handle, S_OK),
                    ]
                );
            }
            let hr = if cancel { E_ABORT } else { S_OK };
            assert_eq!(*lock(&probe.completions), [(caller as usize, hr)]);
            assert!(call(caller).is_none());
            assert!(retained.upgrade().is_none());
        }
    }

    #[test]
    fn monitor_sibling_unregistration_during_notification_prevents_sibling_invocation() {
        struct SiblingCtx {
            sibling_token: AtomicU64,
            a_calls: AtomicUsize,
            b_calls: AtomicUsize,
        }
        extern "system" fn monitor_a(ctx: *mut c_void, queue: *const Queue, _port: u32) {
            let ctx = unsafe { &*ctx.cast::<SiblingCtx>() };
            ctx.a_calls.fetch_add(1, Ordering::SeqCst);
            let b_tok = ctx.sibling_token.load(Ordering::Acquire);
            if b_tok != 0 {
                XTaskQueueUnregisterMonitor(queue, b_tok);
            }
        }
        extern "system" fn monitor_b(ctx: *mut c_void, _queue: *const Queue, _port: u32) {
            let ctx = unsafe { &*ctx.cast::<SiblingCtx>() };
            ctx.b_calls.fetch_add(1, Ordering::SeqCst);
        }
        extern "system" fn noop(_ctx: *mut c_void, _canceled: bool) {}

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 3, &mut q), S_OK);
        let ctx = SiblingCtx {
            sibling_token: AtomicU64::new(0),
            a_calls: AtomicUsize::new(0),
            b_calls: AtomicUsize::new(0),
        };
        let mut tok_a = 0u64;
        let mut tok_b = 0u64;
        assert_eq!(
            XTaskQueueRegisterMonitor(q, std::ptr::from_ref(&ctx).cast_mut().cast(), Some(monitor_a), &mut tok_a),
            S_OK
        );
        assert_eq!(
            XTaskQueueRegisterMonitor(q, std::ptr::from_ref(&ctx).cast_mut().cast(), Some(monitor_b), &mut tok_b),
            S_OK
        );
        ctx.sibling_token.store(tok_b, Ordering::Release);

        assert_eq!(XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)), S_OK);
        assert_eq!(ctx.a_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            ctx.b_calls.load(Ordering::SeqCst),
            0,
            "monitor B revoked by monitor A during notification must not run"
        );
        XTaskQueueUnregisterMonitor(q, tok_a);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn monitor_self_unregister_does_not_deadlock_and_stops_future_calls() {
        struct SelfCtx {
            token: AtomicU64,
            calls: AtomicUsize,
        }
        extern "system" fn monitor_self(ctx: *mut c_void, queue: *const Queue, _port: u32) {
            let ctx = unsafe { &*ctx.cast::<SelfCtx>() };
            ctx.calls.fetch_add(1, Ordering::SeqCst);
            let tok = ctx.token.load(Ordering::Acquire);
            XTaskQueueUnregisterMonitor(queue, tok);
        }
        extern "system" fn noop(_ctx: *mut c_void, _canceled: bool) {}

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 3, &mut q), S_OK);
        let ctx = SelfCtx {
            token: AtomicU64::new(0),
            calls: AtomicUsize::new(0),
        };
        let mut tok = 0u64;
        assert_eq!(
            XTaskQueueRegisterMonitor(q, std::ptr::from_ref(&ctx).cast_mut().cast(), Some(monitor_self), &mut tok),
            S_OK
        );
        ctx.token.store(tok, Ordering::Release);

        assert_eq!(XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)), S_OK);
        assert_eq!(XTaskQueueSubmitDelayedCallback(q, WORK, 0, std::ptr::null_mut(), Some(noop)), S_OK);
        assert_eq!(ctx.calls.load(Ordering::SeqCst), 1);
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn monitor_unregister_waits_for_concurrent_in_flight_callback_before_returning() {
        struct ConcurrentCtx {
            entered: (Mutex<bool>, Condvar),
            release: (Mutex<bool>, Condvar),
            finished: AtomicBool,
        }
        extern "system" fn slow_monitor(ctx: *mut c_void, _queue: *const Queue, _port: u32) {
            let ctx = unsafe { &*ctx.cast::<ConcurrentCtx>() };
            {
                let (m, cv) = &ctx.entered;
                *lock(m) = true;
                cv.notify_all();
            }
            {
                let (m, cv) = &ctx.release;
                let mut go = lock(m);
                while !*go {
                    go = cv.wait(go).unwrap_or_else(|e| e.into_inner());
                }
            }
            ctx.finished.store(true, Ordering::Release);
        }
        extern "system" fn noop(_ctx: *mut c_void, _canceled: bool) {}

        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(3, 3, &mut q), S_OK);
        let ctx = Arc::new(ConcurrentCtx {
            entered: (Mutex::new(false), Condvar::new()),
            release: (Mutex::new(false), Condvar::new()),
            finished: AtomicBool::new(false),
        });
        let mut tok = 0u64;
        assert_eq!(
            XTaskQueueRegisterMonitor(
                q,
                Arc::as_ptr(&ctx).cast_mut().cast(),
                Some(slow_monitor),
                &mut tok
            ),
            S_OK
        );

        let q_addr = q as usize;
        let submitter = std::thread::spawn(move || {
            assert_eq!(
                XTaskQueueSubmitDelayedCallback(q_addr as *const Queue, WORK, 0, std::ptr::null_mut(), Some(noop)),
                S_OK
            );
        });

        // Wait until `slow_monitor` is active on `submitter`.
        {
            let (m, cv) = &ctx.entered;
            let mut entered = lock(m);
            while !*entered {
                entered = cv.wait(entered).unwrap_or_else(|e| e.into_inner());
            }
        }

        // Start unregistering on a second thread: it must wait until `slow_monitor` exits.
        let unreg_done = Arc::new(AtomicBool::new(false));
        let unreg_done_w = Arc::clone(&unreg_done);
        let ctx_w = Arc::clone(&ctx);
        let unregistrar = std::thread::spawn(move || {
            XTaskQueueUnregisterMonitor(q_addr as *const Queue, tok);
            assert!(
                ctx_w.finished.load(Ordering::Acquire),
                "unregister must not return while callback is still in flight"
            );
            unreg_done_w.store(true, Ordering::Release);
        });

        std::thread::sleep(Duration::from_millis(15));
        assert!(
            !unreg_done.load(Ordering::Acquire),
            "unregister must block until active monitor lease finishes"
        );

        {
            let (m, cv) = &ctx.release;
            *lock(m) = true;
            cv.notify_all();
        }
        submitter.join().unwrap();
        unregistrar.join().unwrap();
        assert!(unreg_done.load(Ordering::Acquire));
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn zeroed_block_never_steals_inflight_call_while_abandoned_completed_block_retires_cleanly() {
        struct CleanupProbe {
            cleanups: AtomicUsize,
            in_cleanup_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        extern "system" fn gated_result_provider(op: u32, data: *const ProviderData) -> HRESULT {
            let data = unsafe { &*data };
            let probe = unsafe { &*data.context.cast::<CleanupProbe>() };
            match op {
                OP_GET_RESULT => unsafe {
                    data.buffer.cast::<u8>().write(0x42);
                },
                OP_CLEANUP => {
                    probe.cleanups.fetch_add(1, Ordering::AcqRel);
                    if let Some(tx) = lock(&probe.in_cleanup_tx).take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = lock(&probe.release_rx).take() {
                        let _ = rx.recv();
                    }
                }
                _ => {}
            }
            S_OK
        }
        extern "system" fn noop_provider(_op: u32, _data: *const ProviderData) -> HRESULT {
            S_OK
        }

        let q = manual_queue();
        let mut block = Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });

        // 1. In-flight call: zeroing `block.internal` must NEVER act as an ownership token.
        let probe = Box::new(CleanupProbe {
            cleanups: AtomicUsize::new(0),
            in_cleanup_tx: Mutex::new(None),
            release_rx: Mutex::new(None),
        });
        let raw_probe = (&*probe as *const CleanupProbe).cast_mut().cast();
        assert_eq!(
            XAsyncBegin(&mut *block, raw_probe, std::ptr::null(), std::ptr::null(), Some(gated_result_provider)),
            S_OK
        );
        block.internal = [0; 4];
        assert_eq!(
            XAsyncBegin(&mut *block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(noop_provider)),
            E_INVALIDARG,
            "zeroed AsyncBlock fields must never steal an in-flight call"
        );

        // 2. Complete with non-zero result and abandon without calling XAsyncGetResult.
        // Reusing the same block address must retire the old call cleanly via OP_CLEANUP once.
        XAsyncComplete(&mut *block, S_OK, 1);
        assert_eq!(XAsyncGetStatus(&mut *block, false), S_OK);
        assert_eq!(probe.cleanups.load(Ordering::Acquire), 0);

        assert_eq!(
            XAsyncBegin(&mut *block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(noop_provider)),
            S_OK
        );
        assert_eq!(
            probe.cleanups.load(Ordering::Acquire),
            1,
            "abandoned completed call must run OP_CLEANUP exactly once on reuse"
        );
        XAsyncComplete(&mut *block, S_OK, 0);
        assert_eq!(XAsyncGetStatus(&mut *block, true), S_OK);

        // 3. Reuse and cancel on the same block address during a prior call's OP_CLEANUP window
        // (after XAsyncGetResult removed the old caller key): old Call stays pinned through
        // OP_CLEANUP and its cleanup must never remove the new generation from CALLS.
        let (in_cleanup_tx, in_cleanup_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let probe2 = Box::new(CleanupProbe {
            cleanups: AtomicUsize::new(0),
            in_cleanup_tx: Mutex::new(Some(in_cleanup_tx)),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let raw_probe2 = (&*probe2 as *const CleanupProbe).cast_mut().cast();
        assert_eq!(
            XAsyncBegin(&mut *block, raw_probe2, std::ptr::null(), std::ptr::null(), Some(gated_result_provider)),
            S_OK
        );
        XAsyncComplete(&mut *block, S_OK, 1);
        let block_addr = (&mut *block as *mut AsyncBlock) as usize;
        let getter = std::thread::spawn(move || {
            let mut out = 0u8;
            let mut used = 0usize;
            assert_eq!(
                XAsyncGetResult(
                    block_addr as *mut AsyncBlock,
                    std::ptr::null(),
                    1,
                    (&raw mut out).cast(),
                    &mut used,
                ),
                S_OK
            );
            assert_eq!(out, 0x42);
            assert_eq!(used, 1);
        });
        in_cleanup_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While generation #1 is blocked in OP_CLEANUP, register generation #2 at the same address.
        assert_eq!(
            XAsyncBegin(&mut *block, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), Some(noop_provider)),
            S_OK
        );
        let gen2 = call(&mut *block).expect("generation #2 must be registered");

        // Finish generation #1's OP_CLEANUP: generation #2 must remain installed in CALLS.
        release_tx.send(()).unwrap();
        getter.join().unwrap();
        assert_eq!(probe2.cleanups.load(Ordering::Acquire), 1);
        let still_gen2 = call(&mut *block).expect("old OP_CLEANUP must not remove newer generation");
        assert_eq!(still_gen2.generation, gen2.generation);

        // Cancel generation #2 cleanly.
        XAsyncCancel(&mut *block);
        assert_eq!(XAsyncGetStatus(&mut *block, true), E_ABORT);
        assert!(call(&mut *block).is_none());
        XTaskQueueCloseHandle(q);
    }

    #[test]
    fn serialized_port_termination_waits_for_cleanup_and_accounts_once() {
        struct SerialCtx {
            in_cleanup_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
            events: Mutex<Vec<&'static str>>,
        }
        extern "system" fn provider(op: u32, data: *const ProviderData) -> HRESULT {
            let data = unsafe { &*data };
            let ctx = unsafe { &*data.context.cast::<SerialCtx>() };
            match op {
                OP_DO_WORK => {
                    XAsyncComplete(data.block, S_OK, 0);
                    E_PENDING
                }
                OP_CLEANUP => {
                    if let Some(tx) = lock(&ctx.in_cleanup_tx).take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = lock(&ctx.release_rx).take() {
                        let _ = rx.recv();
                    }
                    lock(&ctx.events).push("cleanup_done");
                    S_OK
                }
                _ => S_OK,
            }
        }
        extern "system" fn term_cb(ctx: *mut c_void) {
            let ctx = unsafe { &*ctx.cast::<SerialCtx>() };
            lock(&ctx.events).push("terminated");
        }

        // Mode::Serialized = 2 on both work and completion ports.
        let mut q = std::ptr::null();
        assert_eq!(XTaskQueueCreate(2, 2, &mut q), S_OK);
        let accounting = Arc::clone(&queue(q).unwrap().accounting);

        let (in_cleanup_tx, in_cleanup_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ctx = Arc::new(SerialCtx {
            in_cleanup_tx: Mutex::new(Some(in_cleanup_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            events: Mutex::new(Vec::new()),
        });
        let mut block = Box::new(AsyncBlock {
            queue: q,
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        });
        assert_eq!(
            XAsyncBegin(
                &mut *block,
                Arc::as_ptr(&ctx).cast_mut().cast(),
                std::ptr::null(),
                std::ptr::null(),
                Some(provider),
            ),
            S_OK
        );
        assert_eq!(XAsyncSchedule(&mut *block, 0), S_OK);
        in_cleanup_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While OP_CLEANUP is still running on the serialized port, terminate with wait=true.
        let (term_done_tx, term_done_rx) = std::sync::mpsc::channel();
        let q_addr = q as usize;
        let ctx_addr = Arc::as_ptr(&ctx) as usize;
        let terminator = std::thread::spawn(move || {
            let hr = XTaskQueueTerminate(
                q_addr as *const Queue,
                true,
                ctx_addr as *mut c_void,
                Some(term_cb),
            );
            let _ = term_done_tx.send(hr);
        });
        assert!(
            term_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "serialized-port termination must wait for active OP_CLEANUP"
        );

        release_tx.send(()).unwrap();
        assert_eq!(term_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), S_OK);
        terminator.join().unwrap();
        assert_eq!(*lock(&ctx.events), vec!["cleanup_done", "terminated"]);
        assert_eq!(lock(&accounting.term).outstanding, 0);
        XTaskQueueCloseHandle(q);
    }
}
