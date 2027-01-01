//! DualSense haptics (`LARP_DS_HAPTICS`, default on when a PlayStation
//! controller is detected; `0` disables): the PS5 build's haptic sounds,
//! played on the controller's actuators. Ported from lobomfz/VIctory-xmem#273
//! (`crates/victory-loader/src/haptics.rs`, f9b5585), Windows only.
//!
//! Sounds meant for the pad's actuators carry effect route 7, which both
//! builds' mixers send to the `PadHaptics` mix group. A mix group is one of
//! the title's software submixes: per channel, a buffer of 256 floats each
//! mixer frame (pointers at group+0x670, channel count at group+0x7d0). The
//! PS5 build hands that stereo submix to its pad's haptics port; the Xbox
//! build makes the same group but gives it no output (no sends, nothing at
//! group+0x7b0), so it reaches no speaker.
//!
//! A hook in front of the mixer's per-group output step (`0x144e59960`, run
//! on the title's mixer thread once per frame for each live group) copies
//! that group's two channels into a ring; a thread of ours plays the ring on
//! channels 3 and 4 (the actuators) of the controller's 4-channel USB audio
//! endpoint, "Speakers (DualSense Wireless Controller)", through WASAPI in
//! shared mode. Channels 1 and 2 (the pad's speaker) stay silent. When the
//! group has nothing to play the title skips it, and the endpoint plays
//! silence.
//!
//! Gain: the title's audio settings give haptics +14 dB on PC with a PS5
//! controller (`Haptics_PC_With_PS5_Controller_Gain`, our case: Windows
//! audio to the controller) and +20 dB on the PS5 (`Haptics_PS5_Gain`); the
//! Xbox build applies neither. The default is +8 dB: in play the group peaks
//! around -5 dBFS, so +14 clips the loudest events, and +8 felt right on a
//! wired pad. `LARP_HAPTICS_GAIN_DB` overrides it. `LARP_HAPTICS_LOG=1`
//! logs the group's state once and the levels and frame counts every few
//! seconds.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(windows)]
use std::sync::Condvar;
use std::sync::Mutex;

/// The mixer's per-group output step (title offset) and its first 17 bytes
/// (`push rsi; push rdi; push rbx; sub rsp, 0xa0; mov rsi, [rcx+0x7b0]`, all
/// position independent).
const OUTPUT_STEP: usize = 0x4e5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x48, 0x8b, 0xb1, 0xb0, 0x07, 0x00,
    0x00,
];
/// The mix group manager (a pointer, title offset) and the `PadHaptics`
/// group's index (u16, a field of the audio engine object at 0x14aa31d00).
const MANAGER: usize = 0xa92_4088;
const PAD_HAPTICS_ID: usize = 0xaa3_6944;
/// In the manager: group count (u32) and the groups (pointer).
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
/// In a group: channel buffer pointers, channel count, output object,
/// output (send) count.
const GROUP_BUFFERS: usize = 0x670;
const GROUP_CHANNELS: usize = 0x7d0;
const GROUP_OUTPUT: usize = 0x7b0;
const GROUP_SENDS: usize = 0x7cc;

/// Samples per channel in a mixer frame.
const FRAME: usize = 256;
/// The mixer's and the controller's rate.
const RATE: u32 = 48_000;
/// Ring capacity in stereo frames (~85 ms); older audio is dropped beyond it.
const RING: usize = 4096;
/// Most frames kept waiting for the player (~43 ms).
const BACKLOG: usize = 2048;
const DEFAULT_GAIN_DB: f32 = 8.0;

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);
static PLAYER_STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE_DISABLED: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static USB_ENDPOINT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Latest synthesized fallback `(low, high)` motor request tagged with feedback generation.
static FALLBACK_MOTORS: AtomicU64 = AtomicU64::new(0);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Linear gain, as f32 bits.
static GAIN: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HapticsSetting {
    Off,
    Auto,
    ForceOn,
}

fn parse_haptics_setting(raw: Option<&str>) -> HapticsSetting {
    let Some(val) = raw.map(str::trim) else {
        return HapticsSetting::Auto;
    };
    if val.is_empty() {
        return HapticsSetting::Auto;
    }
    if val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return HapticsSetting::Off;
    }
    if val == "1"
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
    {
        return HapticsSetting::ForceOn;
    }
    HapticsSetting::Auto
}

fn should_install_hook(setting: HapticsSetting) -> bool {
    setting != HapticsSetting::Off
}

#[cfg(any(windows, test))]
fn should_start_player(setting: HapticsSetting, ps_present: bool) -> bool {
    setting == HapticsSetting::ForceOn || ps_present
}

/// Whether live PadHaptics capture has been disabled from the F10 menu.
#[cfg(windows)]
pub(super) fn is_live_disabled() -> bool {
    LIVE_DISABLED.load(Ordering::Acquire)
}

#[cfg(not(windows))]
pub(super) fn is_live_disabled() -> bool {
    false
}

/// Stereo frames from the mixer to the player.
struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
    generation: super::feedback::Feedback,
    /// For the log: mixer frames seen, frames dropped, peak before gain.
    frames: u64,
    dropped: u64,
    peak: f32,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "haptics ring capacity must be > 0");
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
            generation: super::feedback::Feedback::current(),
            frames: 0,
            dropped: 0,
            peak: 0.0,
        }
    }

    fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        assert!(cap > 0, "haptics ring capacity must be > 0");
        let m = left.len().min(right.len());
        self.frames += 1;
        if m == 0 {
            return;
        }
        // Accumulate peak over all incoming samples with exact `f32::max`
        // semantics even when `m > cap` keeps only the tail `cap` samples.
        let mut peak = self.peak;
        for (&l, &r) in left[..m].iter().zip(&right[..m]) {
            peak = peak.max(l.abs()).max(r.abs());
        }
        self.peak = peak;

        let n = self.len;
        let overflow = m.saturating_sub(cap - n);
        self.dropped += overflow as u64;

        let (src_start, write_pos) = if m >= cap {
            self.start = 0;
            self.len = cap;
            (m - cap, 0)
        } else {
            let write_pos = (self.start + n) % cap;
            if overflow > 0 {
                self.start = (self.start + overflow) % cap;
                self.len = cap;
            } else {
                self.len = n + m;
            }
            (0, write_pos)
        };

        let left = &left[src_start..m];
        let right = &right[src_start..m];
        let count = left.len();
        let first = count.min(cap - write_pos);
        for (dst, (&l, &r)) in self.data[write_pos..write_pos + first]
            .iter_mut()
            .zip(left[..first].iter().zip(&right[..first]))
        {
            *dst = [l, r];
        }
        let rem = count - first;
        if rem > 0 {
            for (dst, (&l, &r)) in self.data[..rem]
                .iter_mut()
                .zip(left[first..].iter().zip(&right[first..]))
            {
                *dst = [l, r];
            }
        }
    }

    /// Takes up to `out.len()` frames; returns how many.
    fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.data[(self.start + i) % cap];
        }
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    /// Drops the oldest frames beyond `max`, so latency stays bounded when
    /// the mixer runs a little faster than the controller.
    fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
            self.dropped += extra as u64;
        }
    }

    #[cfg(any(windows, test))]
    fn take_dropped(&mut self) -> u64 {
        std::mem::take(&mut self.dropped) + CONTENDED_DROPS.swap(0, Ordering::Relaxed)
    }

    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }

    fn sync_generation(&mut self, now: super::feedback::Feedback) -> bool {
        if self.generation != now {
            self.clear();
            self.generation = now;
        }
        now.enabled()
    }
}

static RING_STATE: Mutex<Option<Ring>> = Mutex::new(None);
// Stereo frames lost by the mixer while the player holds the ring lock.
static CONTENDED_DROPS: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Option<Ring>> {
    RING_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn clear_pending() {
    let now = super::feedback::Feedback::current();
    FALLBACK_MOTORS.store(0, Ordering::Release);
    if let Some(ring) = lock().as_mut() {
        ring.clear();
        ring.generation = now;
    }
}

pub(super) fn usb_endpoint_active() -> bool {
    USB_ENDPOINT_ACTIVE.load(Ordering::Acquire)
}

fn set_usb_endpoint_active(active: bool) {
    USB_ENDPOINT_ACTIVE.store(active, Ordering::Release);
    if active {
        // USB audio actuators now own PadHaptics; drop any pending fallback motors immediately.
        FALLBACK_MOTORS.store(0, Ordering::Release);
    }
}

pub(super) fn take_fallback_motors() -> super::feedback::Motors {
    super::feedback::Motors(FALLBACK_MOTORS.swap(0, Ordering::AcqRel))
}

/// Maps a quantized fallback motor level in `0.0..=16.0` to `0..=65520`.
/// Rejects `NaN`/`+-Inf` as `0` and clamps BEFORE scaling so multiplying by
/// `4095.0` can never exceed `u16::MAX`.
pub(super) fn quantized_motor_speed(level: f32) -> u16 {
    if !level.is_finite() {
        return 0;
    }
    (level.clamp(0.0, 16.0) * 4095.0).round() as u16
}

/// Synthesizes fallback `(low, high)` motor speeds from a stereo `PadHaptics`
/// frame. Non-finite samples are ignored (`0.0`); finite channel peaks are
/// clamped to `[0.0, 1.0]` before scaling into the `[0.0, 16.0]` domain.
pub(super) fn fallback_motors_from_haptics(left: &[f32], right: &[f32]) -> (u16, u16) {
    let (mut peak_l, mut peak_r) = (0.0f32, 0.0f32);
    for (&l, &r) in left.iter().zip(right) {
        if l.is_finite() {
            peak_l = peak_l.max(l.abs());
        }
        if r.is_finite() {
            peak_r = peak_r.max(r.abs());
        }
    }
    (
        quantized_motor_speed(peak_l.clamp(0.0, 1.0) * 16.0),
        quantized_motor_speed(peak_r.clamp(0.0, 1.0) * 16.0),
    )
}

fn publish_fallback_for_generation(
    captured: super::feedback::Feedback,
    left: &[f32],
    right: &[f32],
) {
    if !captured.enabled() || usb_endpoint_active() || is_live_disabled() {
        return;
    }
    let now = super::feedback::Feedback::current();
    if !now.enabled() || now != captured {
        return;
    }
    let (low, high) = fallback_motors_from_haptics(left, right);
    let packed = captured.motors(low, high).0;
    // Re-check after computing peaks so a mute, live-disable, or USB connect edge cannot store stale rumble.
    if !usb_endpoint_active()
        && !is_live_disabled()
        && super::feedback::Feedback::current() == captured
    {
        FALLBACK_MOTORS.store(packed, Ordering::Release);
    }
}

fn push_capture(left: &[f32], right: &[f32]) {
    let captured = super::feedback::Feedback::current();
    if !captured.enabled() {
        return;
    }
    push_capture_for_generation(captured, left, right);
}

fn push_capture_for_generation(captured: super::feedback::Feedback, left: &[f32], right: &[f32]) {
    if !captured.enabled() {
        return;
    }
    // Synthesize fallback motors even when `RING_STATE` is `None` or no DualSense
    // USB audio endpoint is open. Suppressed whenever USB audio haptics is active.
    publish_fallback_for_generation(captured, left, right);
    // Losing a haptic frame is preferable to stalling the audio mixer.
    let mut state = match RING_STATE.try_lock() {
        Ok(state) => state,
        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            CONTENDED_DROPS.fetch_add(left.len().min(right.len()) as u64, Ordering::Relaxed);
            return;
        }
    };
    if let Some(ring) = state.as_mut() {
        let now = super::feedback::Feedback::current();
        if !ring.sync_generation(now) || now != captured {
            return;
        }
        ring.push(left, right);
    }
}

/// Writes `frames` (stereo, before gain) into `out`, an interleaved buffer of
/// `channels` channels, on channels 3 and 4; every other channel is zero.
fn interleave(frames: &[[f32; 2]], gain: f32, channels: usize, out: &mut [f32]) {
    out.fill(0.0);
    if channels < 4 {
        return;
    }
    for (frame, o) in frames.iter().zip(out.chunks_exact_mut(channels)) {
        o[2] = (frame[0] * gain).clamp(-1.0, 1.0);
        o[3] = (frame[1] * gain).clamp(-1.0, 1.0);
    }
}

/// The actuator gain's range in dB, for the variable and the F10 row alike.
const GAIN_DB_RANGE: std::ops::RangeInclusive<f32> = -24.0..=24.0;

/// The linear actuator gain for `db`, clamped to [`GAIN_DB_RANGE`]; `None`
/// for NaN or an infinity.
fn linear_gain(db: f32) -> Option<f32> {
    db.is_finite().then(|| 10f32.powf(db.clamp(*GAIN_DB_RANGE.start(), *GAIN_DB_RANGE.end()) / 20.0))
}

/// The start gain from `LARP_HAPTICS_GAIN_DB`'s text: [`DEFAULT_GAIN_DB`]
/// when it is unset or not a number, and clamped like the F10 row, so a
/// value such as `40` cannot turn every effect into a clipped full-strength
/// buzz.
fn gain_from_text(text: Option<&str>) -> f32 {
    let db = text.and_then(|v| v.trim().parse::<f32>().ok()).filter(|db| db.is_finite());
    if let Some(db) = db.filter(|db| !GAIN_DB_RANGE.contains(db)) {
        tracing::warn!(db, "LARP_HAPTICS_GAIN_DB is outside -24..+24 dB; clamped");
    }
    db.and_then(linear_gain).unwrap_or_else(|| 10f32.powf(DEFAULT_GAIN_DB / 20.0))
}

fn gain_from_env() -> f32 {
    gain_from_text(std::env::var("LARP_HAPTICS_GAIN_DB").ok().as_deref())
}

/// The `PadHaptics` group, once the title has made it.
///
/// # Safety
/// The title's image is mapped at `base`.
unsafe fn pad_haptics_group(base: usize) -> Option<usize> {
    // SAFETY: globals of the mapped image; the manager and its groups are the
    // title's, alive while its mixer runs.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let id = std::ptr::read_volatile((base + PAD_HAPTICS_ID) as *const u16);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (id != 0xffff && u32::from(id) < count && groups != 0)
            .then(|| groups + usize::from(id) * GROUP_SIZE)
    }
}

/// In front of the mixer's per-group output step.
unsafe extern "system" fn output_step(group: usize) -> usize {
    if ACTIVE.load(Ordering::Relaxed)
        || (!LIVE_DISABLED.load(Ordering::Relaxed) && !STOPPING.load(Ordering::Relaxed))
    {
        let base = IMAGE.load(Ordering::Relaxed);
        // SAFETY: the title's group, on its mixer thread, after the frame's mix and effects.
        unsafe {
            if pad_haptics_group(base) == Some(group) {
                take(group);
            }
        }
    }
    let original = TRAMPOLINE.load(Ordering::Relaxed);
    // SAFETY: our trampoline executes the displaced prologue and jumps back.
    unsafe { std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> usize>(original)(group) }
}

/// Copies the group's frame into the ring.
///
/// # Safety
/// `group` is the title's `PadHaptics` group, during its output step.
unsafe fn take(group: usize) {
    // SAFETY: fields of the title's group; its buffers hold FRAME floats each.
    unsafe {
        let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
        let buffers = (group + GROUP_BUFFERS) as *const *const f32;
        if LOG.load(Ordering::Relaxed) && !DESCRIBED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                group = format_args!("{group:#x}"),
                channels,
                output = format_args!(
                    "{:#x}",
                    std::ptr::read_volatile((group + GROUP_OUTPUT) as *const usize)
                ),
                sends = std::ptr::read_volatile((group + GROUP_SENDS) as *const u32),
                "haptics: first PadHaptics frame"
            );
        }
        if channels == 0 {
            return;
        }
        let left = *buffers;
        let right = if channels >= 2 { *buffers.add(1) } else { left };
        if left.is_null() || right.is_null() {
            return;
        }
        let left = std::slice::from_raw_parts(left, FRAME);
        let right = std::slice::from_raw_parts(right, FRAME);
        push_capture(left, right);
    }
}

/// Starts the WASAPI player thread and enables ring capture once (at startup
/// when a PlayStation pad is present or `LARP_DS_HAPTICS=1`, or later when a
/// PlayStation pad connects after launch).
#[cfg(windows)]
fn start_player() {
    if STOPPING.load(Ordering::Acquire) || PLAYER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    *lock() = Some(Ring::new(RING));
    ACTIVE.store(true, Ordering::Release);
    if let Err(e) = std::thread::Builder::new()
        .name("larp-haptics".into())
        .spawn(player::run)
    {
        ACTIVE.store(false, Ordering::Release);
        PLAYER_STARTED.store(false, Ordering::Release);
        tracing::warn!(error = %e, "haptics: the player thread did not start");
        return;
    }
    tracing::info!(
        gain_db = format_args!(
            "{:.1}",
            20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10()
        ),
        log = LOG.load(Ordering::Relaxed),
        "haptics: the PadHaptics submix goes to the DualSense's actuators (LARP_DS_HAPTICS, LARP_HAPTICS_GAIN_DB, LARP_HAPTICS_LOG)"
    );
}

#[cfg(windows)]
static WAKE_SEQ: Mutex<u64> = Mutex::new(0);
#[cfg(windows)]
static WAKE: Condvar = Condvar::new();

#[cfg(windows)]
fn wake_seq() -> u64 {
    *WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn wake_player() {
    let mut seq = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *seq = seq.wrapping_add(1);
    WAKE.notify_all();
}

#[cfg(windows)]
fn wait_for_retry(since_seq: u64, timeout: std::time::Duration) {
    let guard = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = WAKE.wait_timeout_while(guard, timeout, |seq| {
        *seq == since_seq && !STOPPING.load(Ordering::Acquire)
    });
}

/// Called by [`super::playstation`] when a PlayStation pad connects after
/// launch so USB PadHaptics starts automatically even if the pad was asleep or
/// unplugged at startup, and wakes an already-running player thread immediately
/// on USB replug instead of waiting out the 3-second retry sleep.
#[cfg(windows)]
pub(super) fn on_playstation_connected() {
    if HOOKED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
    {
        start_player();
        wake_player();
    }
}

/// Updates the USB actuator gain live in dB (clamped to `-24..=24` dB).
pub(super) fn set_gain_db(db: f32) {
    if let Some(linear) = linear_gain(db) {
        GAIN.store(linear.to_bits(), Ordering::Relaxed);
    }
}

/// Whether the PadHaptics mixer hook is installed (so live toggling is available).
#[cfg(windows)]
pub(super) fn is_hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Applies a live USB PadHaptics mode (`"0"`, `"1"`, or `"auto"`) from the F10
/// menu. Returns `true` if applied immediately, or `false` if the mixer hook
/// was disabled at startup (requires restart).
#[cfg(windows)]
pub(super) fn set_live_mode(mode: &str) -> bool {
    if !HOOKED.load(Ordering::Acquire) || STOPPING.load(Ordering::Acquire) {
        return false;
    }
    match parse_haptics_setting(Some(mode)) {
        HapticsSetting::Off => {
            LIVE_DISABLED.store(true, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            FALLBACK_MOTORS.store(0, Ordering::Release);
            if let Some(ring) = lock().as_mut() {
                ring.clear();
            }
        }
        HapticsSetting::ForceOn => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if PLAYER_STARTED.load(Ordering::Acquire) {
                ACTIVE.store(true, Ordering::Release);
            } else {
                start_player();
            }
        }
        HapticsSetting::Auto => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if super::playstation::present() {
                if PLAYER_STARTED.load(Ordering::Acquire) {
                    ACTIVE.store(true, Ordering::Release);
                } else {
                    start_player();
                }
            } else {
                ACTIVE.store(false, Ordering::Release);
                if let Some(ring) = lock().as_mut() {
                    ring.clear();
                }
            }
        }
    }
    true
}

/// Stops ring capture and signals the WASAPI player thread to stop on exit.
/// Safe and idempotent when called repeatedly or when haptics was never started.
#[cfg(windows)]
pub(super) fn stop() {
    STOPPING.store(true, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    set_usb_endpoint_active(false);
    FALLBACK_MOTORS.store(0, Ordering::Release);
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
    wake_player();
}

#[cfg(all(windows, test))]
pub(super) fn player_started_for_test() -> bool {
    PLAYER_STARTED.load(Ordering::Acquire)
}

#[cfg(all(windows, test))]
pub(super) fn reset_for_test() {
    STOPPING.store(false, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    LIVE_DISABLED.store(false, Ordering::Release);
}

/// Puts the hook in front of the mixer's output step and starts the player
/// when enabled (on by default when a PlayStation controller is detected or
/// connects later; `LARP_DS_HAPTICS=0` disables it).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
pub(super) unsafe fn apply_asked(base: usize, size: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
    };
    let setting = parse_haptics_setting(std::env::var("LARP_DS_HAPTICS").ok().as_deref());
    if !should_install_hook(setting) {
        tracing::debug!("haptics: disabled by LARP_DS_HAPTICS=0");
        return;
    }
    LOG.store(super::playstation::env_flag("LARP_HAPTICS_LOG"), Ordering::Relaxed);
    if OUTPUT_STEP + OUTPUT_PROLOGUE.len() > size {
        return;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if found != OUTPUT_PROLOGUE {
        tracing::warn!(
            "haptics: not hooked, the mixer's output step is not the expected code (another build?)"
        );
        return;
    }
    let jump = |to: usize| -> [u8; 14] {
        let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        j[6..].copy_from_slice(&(to as u64).to_le_bytes());
        j
    };
    // SAFETY: a fresh page of our own for the trampoline.
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        return;
    }
    // SAFETY: our page: the displaced prologue, then a jump back after it.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), trampoline, OUTPUT_PROLOGUE.len());
        let back = jump(at + OUTPUT_PROLOGUE.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            trampoline.add(OUTPUT_PROLOGUE.len()),
            back.len(),
        );
    }
    GAIN.store(gain_from_env().to_bits(), Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);
    IMAGE.store(base, Ordering::Relaxed);
    let mut patch = [0x90u8; OUTPUT_PROLOGUE.len()];
    patch[..14].copy_from_slice(&jump(
        output_step as unsafe extern "system" fn(usize) -> usize as usize,
    ));
    let mut old = 0;
    // SAFETY: the title's function head (checked above), made writable for the write and put back.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            tracing::warn!("haptics: not hooked, the mixer's code would not become writable");
            return;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
    }
    HOOKED.store(true, Ordering::Release);
    if should_start_player(setting, super::playstation::present()) {
        start_player();
    } else {
        tracing::info!(
            "haptics: mixer hook ready in standby (will start automatically when a PlayStation pad connects; LARP_DS_HAPTICS=0 disables)"
        );
    }
}

/// Plays the ring on the controller's audio endpoint.
#[cfg(windows)]
mod player {
    use super::{BACKLOG, GAIN, LOG, RATE, STOPPING, interleave, lock};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    /// `PKEY_Device_FriendlyName`.
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    /// Buffer asked of WASAPI and how full we keep it (100 ns units / frames).
    const BUFFER_HNS: i64 = 400_000;
    const TARGET_FRAMES: u32 = RATE / 1000 * 25;
    /// `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xfffe;
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM on this thread of ours.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: no COM; not played");
            return;
        }
        let mut announced = false;
        while !STOPPING.load(Ordering::Acquire) {
            let before_probe = super::wake_seq();
            // SAFETY: COM calls with parameters built here.
            match unsafe { find() } {
                Ok(Some((device, name))) => {
                    announced = false;
                    // SAFETY: as above.
                    if let Err(e) = unsafe { play(&device, &name) } {
                        if !STOPPING.load(Ordering::Acquire) {
                            tracing::warn!(error = %e, "haptics: playback stopped; looking for the controller again");
                        }
                    }
                }
                Ok(None) if !announced => {
                    tracing::warn!(
                        "haptics: no 4-channel DualSense audio endpoint (connect it by USB); looking again every few seconds"
                    );
                    announced = true;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "haptics: could not list audio endpoints"),
            }
            if let Some(ring) = lock().as_mut() {
                ring.clear();
            }
            if STOPPING.load(Ordering::Acquire) {
                break;
            }
            super::wait_for_retry(before_probe, Duration::from_secs(3));
        }
    }

    /// Whether an endpoint name is the controller's.
    pub(super) fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    /// Picks the first matching DualSense candidate whose probed channel count
    /// is 4, skipping non-DualSense endpoints and any candidate whose probe
    /// fails (e.g. a stale or asleep Bluetooth "Wireless Controller" endpoint).
    pub(super) fn select_endpoint<D, E, I, F>(candidates: I, mut probe_channels: F) -> Option<(D, String)>
    where
        I: IntoIterator<Item = (D, String)>,
        F: FnMut(&D, &str) -> Result<u16, E>,
        E: std::fmt::Display,
    {
        for (device, name) in candidates {
            if !is_dualsense(&name) {
                continue;
            }
            match probe_channels(&device, &name) {
                Ok(4) => return Some((device, name)),
                Ok(channels) => {
                    tracing::debug!(name, channels, "haptics: skipping non-4-channel controller endpoint");
                }
                Err(error) => {
                    tracing::debug!(name, %error, "haptics: skipping unavailable controller endpoint");
                }
            }
        }
        None
    }

    /// The controller's endpoint: a render endpoint by its name, with 4 channels.
    unsafe fn find() -> windows::core::Result<Option<(IMMDevice, String)>> {
        // SAFETY: COM calls with parameters built here; the property and the
        // mix format are read, then freed.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = list.GetCount()?;
            let mut candidates = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(device) = list.Item(i) else {
                    continue;
                };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                    continue;
                };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else {
                    continue;
                };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                candidates.push((device, name));
            }
            Ok(select_endpoint(candidates, |device, _| {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = client.GetMixFormat()?;
                if format.is_null() {
                    return Ok(0);
                }
                let channels = (*format).nChannels;
                CoTaskMemFree(Some(format as *const _));
                Ok::<u16, windows::core::Error>(channels)
            }))
        }
    }

    unsafe fn play(device: &IMMDevice, name: &str) -> windows::core::Result<()> {
        // SAFETY: COM calls with parameters built here; the render buffer is
        // written only between `GetBuffer` and `ReleaseBuffer`.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            if format.is_null() {
                tracing::warn!(name, "haptics: controller returned null mix format; retrying");
                return Ok(());
            }
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    // WAVEFORMATEXTENSIBLE: SubFormat after the 18-byte header and 6 more bytes.
                    let sub = (format as *const u8)
                        .add(24)
                        .cast::<GUID>()
                        .read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let result =
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            result?;
            if !(float && bits == 32 || !float && bits == 16) {
                tracing::warn!(
                    bits,
                    float,
                    "haptics: the controller's mix format is not 32-bit float or 16-bit; not played"
                );
                return Ok(());
            }
            if rate != RATE {
                tracing::warn!(
                    rate,
                    "haptics: the controller's rate is not 48 kHz; haptics will play off pitch"
                );
            }
            let size = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            struct UsbEndpointActiveGuard;
            impl Drop for UsbEndpointActiveGuard {
                fn drop(&mut self) {
                    super::set_usb_endpoint_active(false);
                }
            }
            super::set_usb_endpoint_active(true);
            let _usb_guard = UsbEndpointActiveGuard;
            tracing::info!(
                name,
                channels,
                rate,
                bits,
                buffer = size,
                "haptics: playing on the controller's channels 3 and 4"
            );
            let target = TARGET_FRAMES.min(size);
            let mut frames = vec![[0f32; 2]; size as usize];
            let mut mixed = vec![0f32; size as usize * channels];
            let mut logged = Instant::now();
            let (mut played, mut starved) = (0u64, 0u64);
            while !STOPPING.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(3));
                if STOPPING.load(Ordering::Acquire) {
                    break;
                }
                let padding = client.GetCurrentPadding()?;
                if padding >= target {
                    continue;
                }
                let want = (target - padding) as usize;
                let report =
                    LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5);
                let (got, stats) = {
                    let mut guard = lock();
                    let Some(ring) = guard.as_mut() else {
                        return Ok(());
                    };
                    let now = super::super::feedback::Feedback::current();
                    let got = if ring.sync_generation(now) {
                        ring.trim(BACKLOG);
                        ring.pop_into(&mut frames[..want])
                    } else {
                        0
                    };
                    let stats = report.then(|| {
                        (
                            std::mem::take(&mut ring.frames),
                            ring.take_dropped(),
                            std::mem::take(&mut ring.peak),
                        )
                    });
                    (got, stats)
                };
                // Nothing to play: let the endpoint run dry (it plays silence)
                // rather than add latency ahead of the next haptic sound.
                if got > 0 {
                    let data = render.GetBuffer(got as u32)?;
                    let gain = f32::from_bits(GAIN.load(Ordering::Relaxed));
                    let out = &mut mixed[..got * channels];
                    interleave(&frames[..got], gain, channels, out);
                    if float {
                        std::ptr::copy_nonoverlapping(out.as_ptr(), data.cast::<f32>(), out.len());
                    } else {
                        let data = std::slice::from_raw_parts_mut(data.cast::<i16>(), out.len());
                        for (d, &s) in data.iter_mut().zip(out.iter()) {
                            *d = (s * 32767.0) as i16;
                        }
                    }
                    render.ReleaseBuffer(got as u32, 0)?;
                    played += got as u64;
                } else if padding == 0 {
                    starved += 1;
                }
                if let Some((mixer_frames, dropped, peak)) = stats {
                    let secs = logged.elapsed().as_secs_f32();
                    tracing::info!(
                        mixer_frames_per_s = mixer_frames as f32 / secs,
                        dropped,
                        peak_db = 20.0 * peak.max(1e-9).log10(),
                        played_per_s = played as f32 / secs,
                        starved,
                        "haptics: levels"
                    );
                    logged = Instant::now();
                    played = 0;
                    starved = 0;
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }
}

/// Hooks the mixer when `LARP_DS_HAPTICS` is on (default on when a PlayStation
/// controller is detected; `0` disables), once, in the main image.
#[cfg(windows)]
pub(super) fn install() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(base) = crate::runtime::main_image() else {
        return;
    };
    // SAFETY: called while the HLE modules are set up, before the title runs.
    unsafe { apply_asked(base, crate::runtime::image_size(base)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_order_and_drops_oldest() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        r.push(&[4.0, 5.0], &[-4.0, -5.0]);
        assert_eq!(r.dropped, 1);
        assert_eq!(r.frames, 2);
        assert_eq!(r.peak, 5.0);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(
            out[..4],
            [[2.0, -2.0], [3.0, -3.0], [4.0, -4.0], [5.0, -5.0]]
        );
        assert_eq!(r.pop_into(&mut out), 0);
        r.push(&[1.0, 2.0, 3.0], &[0.0; 3]);
        r.trim(1);
        assert_eq!(r.pop_into(&mut out), 1);
        assert_eq!(out[0], [3.0, 0.0]);
    }

    #[test]
    #[should_panic(expected = "haptics ring capacity must be > 0")]
    fn ring_rejects_zero_capacity() {
        let _ = Ring::new(0);
    }

    #[test]
    fn ring_push_matches_per_sample_model_across_wraps_and_overflows() {
        fn model_push(ring: &mut Ring, left: &[f32], right: &[f32]) {
            let cap = ring.data.len();
            for (&l, &r) in left.iter().zip(right) {
                if ring.len == cap {
                    ring.start = (ring.start + 1) % cap;
                    ring.len -= 1;
                    ring.dropped += 1;
                }
                ring.data[(ring.start + ring.len) % cap] = [l, r];
                ring.len += 1;
                ring.peak = ring.peak.max(l.abs()).max(r.abs());
            }
            ring.frames += 1;
        }

        fn drain(ring: &mut Ring) -> Vec<[f32; 2]> {
            let mut out = vec![[0.0; 2]; ring.data.len() + 2];
            let n = ring.pop_into(&mut out);
            out.truncate(n);
            out
        }

        let assert_same = |mut actual: Ring, mut expected: Ring, ctx: &str| {
            assert_eq!(actual.frames, expected.frames, "{ctx}: frames");
            assert_eq!(actual.dropped, expected.dropped, "{ctx}: dropped");
            assert_eq!(
                actual.peak.to_bits(),
                expected.peak.to_bits(),
                "{ctx}: peak"
            );
            assert_eq!(actual.len, expected.len, "{ctx}: len");
            let a = drain(&mut actual);
            let e = drain(&mut expected);
            assert_eq!(a.len(), e.len(), "{ctx}: drain len");
            for (i, (x, y)) in a.iter().zip(&e).enumerate() {
                assert_eq!(
                    [x[0].to_bits(), x[1].to_bits()],
                    [y[0].to_bits(), y[1].to_bits()],
                    "{ctx}: sample {i}"
                );
            }
        };

        // Differential sweep over capacities (including C = 1), all initial (start, len),
        // m = 0, unequal left/right lengths, exact wrap, and m > 2 * C with peak in dropped prefix.
        for cap in [1usize, 2, 3, 5, 8] {
            for start in 0..cap {
                for init_len in 0..=cap {
                    for m in [0usize, 1, cap.saturating_sub(1), cap, cap + 1, 2 * cap + 3] {
                        for (left_extra, right_extra) in [(0, 0), (3, 0), (0, 2)] {
                            let mut actual = Ring::new(cap);
                            let mut expected = Ring::new(cap);
                            actual.start = start;
                            expected.start = start;
                            actual.len = init_len;
                            expected.len = init_len;
                            for i in 0..cap {
                                let v = [-(i as f32) - 0.25, (i as f32) + 0.5];
                                actual.data[i] = v;
                                expected.data[i] = v;
                            }
                            let left: Vec<f32> = (0..(m + left_extra))
                                .map(|i| {
                                    // Put the largest magnitude in the dropped prefix when m > cap.
                                    if i == 0 && m > cap {
                                        -99.5
                                    } else {
                                        (i as f32) * 1.25 - 3.0
                                    }
                                })
                                .collect();
                            let right: Vec<f32> = (0..(m + right_extra))
                                .map(|i| {
                                    if i == 1 && m > cap {
                                        123.75
                                    } else {
                                        -((i as f32) * 0.75) + 2.0
                                    }
                                })
                                .collect();
                            actual.push(&left, &right);
                            model_push(&mut expected, &left, &right);
                            let ctx = format!(
                                "cap={cap} start={start} init_len={init_len} m={m} le={left_extra} re={right_extra}"
                            );
                            assert_same(actual, expected, &ctx);
                        }
                    }
                }
            }
        }

        // Repeated wraps including NaN peak semantics.
        let mut actual = Ring::new(4);
        let mut expected = Ring::new(4);
        let seq: Vec<(Vec<f32>, Vec<f32>)> = vec![
            (vec![], vec![]),
            (vec![1.0, -2.0], vec![0.5, 3.0, 999.0]),
            (vec![f32::NAN, 4.0, 5.0], vec![-1.0, f32::NAN, -2.0]),
            (vec![10.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8], vec![0.0; 9]),
            (vec![], vec![50.0]),
        ];
        for (i, (l, r)) in seq.iter().enumerate() {
            actual.push(l, r);
            model_push(&mut expected, l, r);
            assert_eq!(actual.frames, expected.frames, "seq {i}: frames");
            assert_eq!(actual.dropped, expected.dropped, "seq {i}: dropped");
            assert_eq!(actual.peak.to_bits(), expected.peak.to_bits(), "seq {i}: peak");
            assert_eq!(actual.len, expected.len, "seq {i}: len");
        }
        assert_same(actual, expected, "repeated wraps");
    }

    #[test]
    fn interleaves_on_channels_3_and_4() {
        let mut out = [9.0f32; 8];
        interleave(&[[0.1, -0.2], [0.5, 0.9]], 2.0, 4, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.2, -0.4, 0.0, 0.0, 1.0, 1.0]);
        // Fewer than 4 channels: nothing is played.
        let mut out = [9.0f32; 4];
        interleave(&[[0.1, 0.2], [0.3, 0.4]], 1.0, 2, &mut out);
        assert_eq!(out, [0.0; 4]);
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_names() {
        assert!(player::is_dualsense(
            "Speakers (DualSense Wireless Controller)"
        ));
        assert!(player::is_dualsense("Speakers (Wireless Controller)"));
        assert!(!player::is_dualsense("Speakers (Realtek(R) Audio)"));
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_selection_skips_failing_and_stereo_endpoints_to_reach_usb_4ch() {
        let candidates = vec![
            (0u32, "Speakers (Realtek(R) Audio)".to_owned()),
            (1u32, "Speakers (Wireless Controller)".to_owned()),
            (2u32, "Headset (Wireless Controller)".to_owned()),
            (3u32, "Speakers (DualSense Wireless Controller)".to_owned()),
        ];
        let picked = player::select_endpoint(candidates, |&id, _| match id {
            1 => Err("AUDCLNT_E_DEVICE_INVALIDATED"),
            2 => Ok(2),
            3 => Ok(4),
            other => panic!("non-DualSense endpoint {other} should not be probed"),
        });
        assert_eq!(
            picked,
            Some((3u32, "Speakers (DualSense Wireless Controller)".to_owned()))
        );

        // When every matching candidate fails or is non-4-channel, returns None cleanly.
        let none = player::select_endpoint(
            vec![
                (10u32, "Speakers (Wireless Controller)".to_owned()),
                (11u32, "Headset (DualSense Wireless Controller)".to_owned()),
            ],
            |&id, _| if id == 10 { Err("unavailable") } else { Ok(2) },
        );
        assert_eq!(none, None);
    }

    #[cfg(windows)]
    #[test]
    fn wake_player_interrupts_reconnect_wait_promptly() {
        use std::time::{Duration, Instant};

        let seq = wake_seq();
        let waker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            wake_player();
        });
        let started = Instant::now();
        wait_for_retry(seq, Duration::from_secs(3));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "retry wait should wake promptly on USB reconnect or shutdown"
        );
        waker.join().unwrap();
    }

    #[test]
    fn haptics_env_parser_trims_whitespace() {
        assert_eq!(parse_haptics_setting(None), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("   ")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("0")), HapticsSetting::Off);
        // Windows cmd `set LARP_DS_HAPTICS=0 && ...` leaves a trailing space.
        assert_eq!(parse_haptics_setting(Some("0 ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some(" off ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("FALSE")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("1")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some("1 ")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some(" true ")), HapticsSetting::ForceOn);
    }

    #[test]
    fn live_gain_updates_linear_scale_and_clamps() {
        set_gain_db(0.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.0).abs() < 1e-5);
        set_gain_db(6.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.995_262).abs() < 1e-4);
        set_gain_db(100.0);
        let max_scale = 10f32.powf(24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - max_scale).abs() < 1e-4);
        set_gain_db(-100.0);
        let min_scale = 10f32.powf(-24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
        set_gain_db(f32::NAN);
        set_gain_db(f32::INFINITY);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
    }

    #[test]
    fn the_start_gain_is_clamped_like_the_live_one() {
        let db = |db: f32| 10f32.powf(db / 20.0);
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(gain_from_text(Some("40")), db(24.0)));
        assert!(close(gain_from_text(Some("-100")), db(-24.0)));
        assert!(close(gain_from_text(Some(" 8 ")), db(8.0)));
        assert!(close(gain_from_text(Some("0")), 1.0));
        for junk in [None, Some(""), Some("x"), Some("NaN"), Some("inf")] {
            assert!(close(gain_from_text(junk), db(DEFAULT_GAIN_DB)), "{junk:?}");
        }
    }

    #[test]
    fn mute_during_capture_and_immediate_unmute_discard_stale_haptics_samples() {
        use super::super::feedback::{self, Feedback};

        let _test_guard = feedback::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct RestoreFeedback;
        impl Drop for RestoreFeedback {
            fn drop(&mut self) {
                feedback::set_feedback_strength(10);
                *lock() = None;
            }
        }
        let _restore = RestoreFeedback;

        feedback::set_feedback_strength(10);
        let gen0 = Feedback::current();
        assert!(gen0.enabled());
        *lock() = Some(Ring::new(16));

        // 1. Producer captures generation `gen0`, then pauses while mute -> immediate unmute happens.
        push_capture_for_generation(gen0, &[0.5, 0.5], &[0.5, 0.5]);
        assert_eq!(lock().as_ref().unwrap().len, 2);

        // Mute clears pending samples and advances generation.
        feedback::set_feedback_strength(0);
        assert_eq!(lock().as_ref().unwrap().len, 0);

        // Stale producer captured at `gen0` trying to publish while muted is rejected.
        push_capture_for_generation(gen0, &[0.9, 0.9], &[0.9, 0.9]);
        assert_eq!(lock().as_ref().unwrap().len, 0);

        // 2. Immediate unmute advances generation again (`gen2 != gen0`):
        //    - stale producer captured at `gen0` is STILL rejected under ring lock;
        //    - stale samples left in a ring stamped with an older generation are discarded on consumer read.
        feedback::set_feedback_strength(10);
        let gen2 = Feedback::current();
        assert!(gen2.enabled() && gen2 != gen0);
        push_capture_for_generation(gen0, &[0.8, 0.8], &[0.8, 0.8]);
        assert_eq!(
            lock().as_ref().unwrap().len,
            0,
            "stale pre-mute capture must be discarded even after immediate unmute"
        );

        // Simulate stale pre-mute samples sitting in ring with an outdated generation:
        // consumer's `sync_generation(gen2)` must discard them before popping.
        {
            let mut guard = lock();
            let ring = guard.as_mut().unwrap();
            ring.generation = gen0;
            ring.push(&[0.7, 0.7], &[0.7, 0.7]);
            assert_eq!(ring.len, 2);
            assert!(ring.sync_generation(gen2));
            let mut out = [[0.0; 2]; 4];
            assert_eq!(ring.pop_into(&mut out), 0, "stale queued audio must be discarded across mute->unmute");
        }

        // Fresh capture at `gen2` publishes and pops cleanly.
        push_capture_for_generation(gen2, &[0.25, -0.25], &[0.5, -0.5]);
        let mut out = [[0.0; 2]; 4];
        let got = {
            let mut guard = lock();
            let ring = guard.as_mut().unwrap();
            assert!(ring.sync_generation(Feedback::current()));
            ring.pop_into(&mut out)
        };
        assert_eq!(got, 2);
        assert_eq!(out[0], [0.25, 0.5]);
        assert_eq!(out[1], [-0.25, -0.5]);
    }

    #[test]
    fn capture_try_lock_counts_contended_drops_without_blocking() {
        let _test_guard = super::super::feedback::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        CONTENDED_DROPS.store(0, Ordering::Relaxed);
        {
            let mut busy = lock();
            *busy = Some(Ring::new(8));
            // Ring lock is held by the player thread: capture returns immediately
            // and records min(left.len(), right.len()) dropped stereo frames.
            push_capture(&[5.0; 3], &[6.0; 2]);
            assert_eq!(CONTENDED_DROPS.load(Ordering::Relaxed), 2);
            let ring = busy.as_mut().expect("ring installed");
            ring.dropped = 3;
            assert_eq!(ring.take_dropped(), 5);
            assert_eq!(ring.take_dropped(), 0);
        }
        // Once released, capture pushes frames normally.
        push_capture(&[0.25, -0.5], &[0.75, -1.0]);
        let mut guard = lock();
        let ring = guard.as_mut().expect("ring installed");
        let mut out = [[0.0f32; 2]; 4];
        assert_eq!(ring.pop_into(&mut out), 2);
        assert_eq!(out[..2], [[0.25, 0.75], [-0.5, -1.0]]);
        *guard = None;
        CONTENDED_DROPS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn quantized_motor_speed_rejects_non_finite_and_clamps_before_scaling() {
        assert_eq!(quantized_motor_speed(0.0), 0);
        assert_eq!(quantized_motor_speed(-0.0), 0);
        assert_eq!(quantized_motor_speed(-1.0), 0);
        assert_eq!(quantized_motor_speed(-100.0), 0);
        assert_eq!(quantized_motor_speed(f32::NAN), 0);
        assert_eq!(quantized_motor_speed(f32::INFINITY), 0);
        assert_eq!(quantized_motor_speed(f32::NEG_INFINITY), 0);
        assert_eq!(quantized_motor_speed(1.0), 4095);
        assert_eq!(quantized_motor_speed(16.0), 65520);
        assert_eq!(quantized_motor_speed(16.01), 65520);
        assert_eq!(quantized_motor_speed(32.0), 65520);
        assert_eq!(quantized_motor_speed(f32::MAX), 65520);

        // End-to-end synthesis from PadHaptics audio samples.
        assert_eq!(fallback_motors_from_haptics(&[0.0, 0.0], &[0.0, 0.0]), (0, 0));
        assert_eq!(
            fallback_motors_from_haptics(&[f32::NAN, f32::INFINITY], &[f32::NEG_INFINITY, f32::NAN]),
            (0, 0)
        );
        assert_eq!(
            fallback_motors_from_haptics(&[1.0, 0.0], &[-1.0, 0.0]),
            (65520, 65520)
        );
        assert_eq!(
            fallback_motors_from_haptics(&[2.5, f32::MAX], &[-10.0, 0.25]),
            (65520, 65520)
        );
        assert_eq!(
            fallback_motors_from_haptics(&[0.5, f32::NAN], &[0.0, -0.25]),
            (32760, 16380)
        );
    }

    #[test]
    fn fallback_motors_route_when_ring_is_none_and_suppress_when_usb_active_or_muted() {
        use super::super::feedback::{self, Feedback};

        let _test_guard = feedback::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_usb_endpoint_active(false);
                FALLBACK_MOTORS.store(0, Ordering::Release);
                feedback::set_feedback_strength(10);
                *lock() = None;
            }
        }
        let _restore = Restore;

        feedback::set_feedback_strength(10);
        *lock() = None;
        set_usb_endpoint_active(false);
        FALLBACK_MOTORS.store(0, Ordering::Release);

        // No DualSense USB audio ring installed: fallback synthesis still publishes.
        let gen0 = Feedback::current();
        push_capture_for_generation(gen0, &[0.5, 0.25], &[1.0, 0.0]);
        assert_eq!(take_fallback_motors().at(gen0), (32760, 65520));

        // When USB audio endpoint becomes active, fallback is cleared and suppressed.
        push_capture_for_generation(gen0, &[1.0], &[1.0]);
        set_usb_endpoint_active(true);
        assert_eq!(take_fallback_motors().0, 0);
        push_capture_for_generation(gen0, &[1.0], &[1.0]);
        assert_eq!(take_fallback_motors().0, 0);

        // Endpoint loss restores fallback routing immediately.
        set_usb_endpoint_active(false);
        push_capture_for_generation(gen0, &[0.25], &[0.5]);
        assert_eq!(take_fallback_motors().at(gen0), (16380, 32760));

        // Mute clears fallback immediately; stale pre-mute capture cannot replay after unmute.
        push_capture_for_generation(gen0, &[1.0], &[1.0]);
        feedback::set_feedback_strength(0);
        assert_eq!(take_fallback_motors().0, 0);
        push_capture_for_generation(gen0, &[1.0], &[1.0]);
        assert_eq!(take_fallback_motors().0, 0);
        feedback::set_feedback_strength(10);
        let gen2 = Feedback::current();
        push_capture_for_generation(gen0, &[1.0], &[1.0]);
        assert_eq!(take_fallback_motors().at(gen2), (0, 0));
    }

    #[test]
    fn hook_install_allows_auto_without_dualsense_and_live_disabled_suppresses_fallback() {
        // Hook installs for Auto (even when LARP_DUALSENSE=0 / no DualSense present) and ForceOn,
        // and only skips when explicitly disabled via LARP_DS_HAPTICS=0 (HapticsSetting::Off).
        assert!(should_install_hook(HapticsSetting::Auto));
        assert!(should_install_hook(HapticsSetting::ForceOn));
        assert!(!should_install_hook(HapticsSetting::Off));

        // Under Auto with no DualSense present (e.g. LARP_DUALSENSE=0 -> present() == false),
        // the WASAPI USB player does NOT start while fallback synthesis stays active.
        assert!(!should_start_player(HapticsSetting::Auto, false));
        assert!(should_start_player(HapticsSetting::Auto, true));
        assert!(should_start_player(HapticsSetting::ForceOn, false));

        #[cfg(windows)]
        {
            use super::super::feedback::{self, Feedback};

            let _test_guard = feedback::TEST_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            struct Restore;
            impl Drop for Restore {
                fn drop(&mut self) {
                    LIVE_DISABLED.store(false, Ordering::Release);
                    set_usb_endpoint_active(false);
                    FALLBACK_MOTORS.store(0, Ordering::Release);
                    feedback::set_feedback_strength(10);
                    *lock() = None;
                }
            }
            let _restore = Restore;

            feedback::set_feedback_strength(10);
            *lock() = None;
            set_usb_endpoint_active(false);
            LIVE_DISABLED.store(false, Ordering::Release);
            FALLBACK_MOTORS.store(0, Ordering::Release);

            let gen0 = Feedback::current();
            assert!(!is_live_disabled());
            push_capture_for_generation(gen0, &[0.5], &[0.5]);
            assert_eq!(take_fallback_motors().at(gen0), (32760, 32760));

            LIVE_DISABLED.store(true, Ordering::Release);
            assert!(is_live_disabled());
            push_capture_for_generation(gen0, &[1.0], &[1.0]);
            assert_eq!(
                take_fallback_motors().0,
                0,
                "LIVE_DISABLED must suppress fallback motor publication immediately"
            );

            LIVE_DISABLED.store(false, Ordering::Release);
            push_capture_for_generation(gen0, &[0.25], &[0.75]);
            assert_eq!(take_fallback_motors().at(gen0), (16380, 49140));
        }
    }
}
