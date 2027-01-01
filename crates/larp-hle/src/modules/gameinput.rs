//! `gameinput.dll`: input devices from the host. Gamepads (host slots 0-3)
//! come from SDL3 when its DLL is there and starts (`sdl`: XInput's pads,
//! Switch Pro, 8BitDo, generic pads), else from XInput (`host`), while
//! DualShock 4 and DualSense stay on `playstation`'s direct HID reader in
//! vacant slots unless `LARP_DUALSENSE=0`;
//! while none is connected, the keyboard drives one
//! stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device of its own
//! too. A poll thread turns host state into readings (a new one per change)
//! and runs device callbacks on connect and disconnect. `LARP_INPUT_SCRIPT`
//! plays a script of presses on host slot 0 (`script`).
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

pub mod mouse;
mod feedback;
mod haptics;
pub(crate) use feedback::set_feedback_strength;
mod taps;
mod playstation;
mod ps5_trigger;
mod script;
mod sdl;
mod stats;
#[cfg(any(windows, test))]
mod touchpad;

/// Whether a PlayStation pad (DualSense, DualSense Edge, or DualShock 4) is connected over HID.
pub fn playstation_pad_present() -> bool {
    playstation::present()
}

/// Whether PlayStation capacitive touchpad world-map navigation should keep
/// the `mapmouse` camera hooks installed even under `LARP_CONTROLS=pad`.
pub(crate) fn playstation_touchpad_map_enabled() -> bool {
    playstation::touchpad_map_enabled()
}

/// Stops rumble and releases DualSense adaptive trigger resistance on all open
/// PlayStation pads before process exit (#875).
pub fn stop_playstation_rumble() -> bool {
    #[cfg(windows)]
    {
        playstation::stop_rumble()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether an XInput pad (an Xbox pad, or one a remapper shows as one) is in
/// any of the four slots right now. Asked once at start for the prompt style:
/// an empty slot can take up to ~67 ms to answer.
#[cfg(windows)]
pub fn xinput_pad_present() -> bool {
    use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
    (0..4u32).any(|slot| {
        let mut state = XINPUT_STATE::default();
        // SAFETY: room for the state.
        unsafe { XInputGetState(slot, &mut state) == 0 }
    })
}

#[cfg(not(windows))]
pub fn xinput_pad_present() -> bool {
    false
}

/// Installs the DualSense adaptive-trigger, R2 vehicle notch, PS5 rumble curve,
/// dynamic lightbar, and USB PadHaptics audio hooks, and registers a console
/// control handler so Ctrl+C / console close releases active triggers cleanly.
pub fn install_dualsense_triggers() {
    #[cfg(windows)]
    {
        playstation::install_hook();
        haptics::install();
        install_console_ctrl_handler();
    }
}

/// Updates the DualSense LED light bar colour live from the F10 menu
/// (`None` or `"dynamic"` returns control to the title's live light bar).
pub fn set_dualsense_lightbar(spec: Option<&str>) {
    playstation::set_live_lightbar(spec);
}

/// Toggles USB PadHaptics live from the F10 menu when the mixer hook is active.
/// Returns `false` if haptics was disabled at startup and requires a restart.
pub fn set_dualsense_haptics(mode: &str) -> bool {
    #[cfg(windows)]
    {
        haptics::set_live_mode(mode)
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        false
    }
}

/// Whether the PadHaptics mixer hook is installed for live toggling.
pub fn dualsense_haptics_live() -> bool {
    #[cfg(windows)]
    {
        haptics::is_hooked()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Updates the USB PadHaptics actuator gain live in dB from the F10 menu.
pub fn set_dualsense_haptics_gain_db(db: f32) {
    haptics::set_gain_db(db);
}

/// Updates the DualSense adaptive trigger effect intensity live from the F10 menu
/// (`"strong"`, `"medium"`, `"weak"`, or `"off"`).
pub fn set_dualsense_trigger_intensity(spec: &str) {
    playstation::set_live_trigger_intensity(spec);
}

static TOUCHPAD_CLICK_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Whether DualSense / DualShock 4 touchpad click maps to `VIEW`.
pub fn touchpad_click_enabled() -> bool {
    TOUCHPAD_CLICK_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Live switch for mapping DualSense / DualShock 4 touchpad click to `VIEW`.
pub fn set_touchpad_click_enabled(enabled: bool) {
    TOUCHPAD_CLICK_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Releases DualSense adaptive triggers (`0x05`), stops rumble motors on all
/// connected PlayStation and XInput pads, and stops USB PadHaptics streaming.
/// Safe to call from any exit path (`lifecycle::end`, `kernel::exit`, crashes).
pub fn shutdown() {
    #[cfg(windows)]
    {
        haptics::stop();
        playstation::stop_rumble();
        host::stop_xinput_rumble();
    }
}

#[cfg(windows)]
fn install_console_ctrl_handler() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe extern "system" fn on_ctrl(ctrl_type: u32) -> i32 {
        // CTRL_C_EVENT (0), CTRL_BREAK_EVENT (1), CTRL_CLOSE_EVENT (2).
        if ctrl_type <= 2 {
            shutdown();
        }
        0 // FALSE: continue to default handler after pads are released.
    }
    INSTALLED.call_once(|| {
        // SAFETY: valid process-lifetime console control handler.
        unsafe {
            SetConsoleCtrlHandler(Some(on_ctrl), 1);
        }
    });
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const DEVICES: usize = PADS + 2;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 32;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (virtual key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C.
const FALLBACK_BUTTONS: [(u8, u32); 14] = [
    (0x1B, MENU), // Esc
    (0x09, VIEW), // Tab
    (0x0D, A),    // Enter
    (0x08, B),    // Backspace
    (b'X', X),
    (b'Y', Y),
    (0x26, UP), // arrows
    (0x28, DOWN),
    (0x25, LEFT),
    (0x27, RIGHT),
    (b'Q', LEFT_SHOULDER),
    (b'E', RIGHT_SHOULDER),
    (b'F', LEFT_STICK),
    (b'H', RIGHT_STICK),
];

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

impl PadState {
    /// Whether anything on the pad is pressed or held off its rest.
    fn pressed(&self) -> bool {
        self.buttons != 0
            || [self.left_trigger, self.right_trigger, self.left_x, self.left_y, self.right_x, self.right_y]
                .iter()
                .any(|v| v.abs() > 0.25)
    }
}

/// The kind of device the player used last, for prompts that follow it
/// (`LARP_PROMPTS=auto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastInput {
    /// A key, a mouse button or a mouse movement.
    KeyboardMouse,
    /// A host pad read through XInput or SDL, which do not say what it is.
    Pad,
    /// A DualSense or DualShock 4 read over native HID.
    PlayStationPad,
}

/// [`LastInput`] as a number; 0 until anything is used.
static LAST_INPUT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

impl LastInput {
    const fn code(self) -> u8 {
        match self {
            Self::KeyboardMouse => 1,
            Self::Pad => 2,
            Self::PlayStationPad => 3,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::KeyboardMouse),
            2 => Some(Self::Pad),
            3 => Some(Self::PlayStationPad),
            _ => None,
        }
    }
}

/// The device that last moved the camera or pressed something, as a number.
/// Unlike [`LAST_INPUT`], which button prompts follow, any mouse motion
/// counts: the camera turns with the least of it.
static CAMERA_INPUT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn note_input(input: LastInput) {
    LAST_INPUT.store(input.code(), Ordering::Relaxed);
    CAMERA_INPUT.store(input.code(), Ordering::Relaxed);
}

/// The mouse moved the camera, by however little: the prompts stay as they are.
#[cfg(windows)]
fn note_camera_motion() {
    CAMERA_INPUT.store(LastInput::KeyboardMouse.code(), Ordering::Relaxed);
}

/// The kind of device that controls the camera; `None` until any is used.
pub(crate) fn camera_input() -> Option<LastInput> {
    LastInput::from_code(CAMERA_INPUT.load(Ordering::Relaxed))
}

/// The kind of device the player used last; `None` until any is used.
pub fn last_input() -> Option<LastInput> {
    LastInput::from_code(LAST_INPUT.load(Ordering::Relaxed))
}

#[cfg(test)]
#[test]
fn each_last_device_kind_reads_back_and_nothing_used_reads_as_none() {
    for input in [LastInput::Pad, LastInput::KeyboardMouse, LastInput::PlayStationPad] {
        assert_eq!(LastInput::from_code(input.code()), Some(input));
    }
    assert_eq!(LastInput::from_code(0), None);
}

/// A pad of the host's (not the script, not the keyboard) has pressed
/// something since the start.
static HOST_PAD_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct PadActivity([AtomicU64; PADS]);

impl PadActivity {
    const fn new() -> Self { Self([const { AtomicU64::new(0) }; PADS]) }

    /// True at the start of a physical input burst, once per slot until its priority expires.
    fn observe(&self, slot: usize, pad: &PadState, now: u64) -> bool {
        if !pad.pressed() {
            return false;
        }
        // A late sample must not shorten the slot's active window.
        let previous = self.0[slot].fetch_max(now.saturating_add(300_000), Ordering::Relaxed);
        previous <= now
    }

    fn gone(&self, slot: usize) { self.0[slot].store(0, Ordering::Relaxed); }

    fn maps_keys(&self, mode: mouse::ControlsMode, ever_used: bool, now: u64) -> bool {
        match mode {
            mouse::ControlsMode::Auto => !self.0.iter().any(|until| now < until.load(Ordering::Relaxed)),
            mouse::ControlsMode::Mnk => true,
            // Preserve the legacy keyboard stand-in in pad mode.
            mouse::ControlsMode::Pad => !ever_used,
        }
    }
}

static ACTIVITY: PadActivity = PadActivity::new();

fn maps_keys() -> bool {
    ACTIVITY.maps_keys(mouse::controls_mode(), HOST_PAD_USED.load(Ordering::Relaxed), now())
}

#[cfg(test)]
#[test]
fn a_late_pad_sample_cannot_shorten_an_active_burst() {
    use mouse::ControlsMode::Auto;
    let activity = PadActivity::new();
    let pressed = PadState { buttons: A, ..Default::default() };

    assert!(activity.observe(0, &pressed, 200_000));
    assert!(!activity.observe(0, &pressed, 100_000));
    assert!(!activity.maps_keys(Auto, true, 499_999));
    assert!(activity.maps_keys(Auto, true, 500_000));
    assert!(activity.observe(0, &pressed, 500_000));
}

#[cfg(test)]
#[test]
fn idle_or_disconnected_pads_hand_mapped_input_back_without_stealing_it_from_another_pad() {
    use mouse::ControlsMode::{Auto, Mnk, Pad};
    let activity = PadActivity::new();
    let pressed = PadState { buttons: A, ..Default::default() };
    activity.observe(0, &PadState { left_x: 0.1, ..Default::default() }, 10);
    assert!(activity.maps_keys(Auto, false, 10));
    activity.observe(0, &pressed, 100);
    assert!(!activity.maps_keys(Auto, true, 101));
    assert!(activity.maps_keys(Mnk, true, 101));
    // Polling a held, unchanged packet renews its priority.
    activity.observe(0, &pressed, 290_100);
    activity.observe(1, &pressed, 300_000);
    activity.gone(0);
    assert!(!activity.maps_keys(Auto, true, 599_999));
    assert!(activity.maps_keys(Auto, true, 600_000));
    activity.observe(1, &pressed, 610_000);
    activity.gone(1);
    assert!(activity.maps_keys(Auto, true, 610_001));
    assert!(!activity.maps_keys(Pad, true, 610_001));
}
/// Per host slot: the times the host's state for it changed (its packet
/// number), since the last report.
static HOST_PACKETS: [AtomicU64; PADS] = [const { AtomicU64::new(0) }; PADS];
/// Per host slot: by how much its packet number rose, since the last
/// report (above [`HOST_PACKETS`]: the host's state changed more than once
/// between two polls).
static HOST_PACKET_STEPS: [AtomicU64; PADS] = [const { AtomicU64::new(0) }; PADS];

/// What a read of a host slot with a pad feeds besides its state, for
/// either host source: the counts of its packet number ([`HOST_PACKETS`],
/// [`HOST_PACKET_STEPS`]), a debug line per press and release, and
/// [`HOST_PAD_USED`].
#[derive(Default)]
struct Packets {
    /// The packet number last seen per slot.
    packet: [Option<u32>; PADS],
    /// Per slot, what was down when last read: XInput's button bits, and
    /// above them the two triggers past half way.
    down: [u32; PADS],
}

impl Packets {
    /// A read of `slot`: its packet number (a count of the host state's
    /// changes), what is down (in [`Packets::down`]'s layout), its state.
    fn read(&mut self, slot: usize, packet: u32, down: u32, pad: &PadState) {
        let steps = self.packet[slot].map_or(0, |before| packet.wrapping_sub(before));
        if self.packet[slot] != Some(packet) {
            self.packet[slot] = Some(packet);
            stats::host_packet(slot, steps);
        }
        // A line per press and release, with the log's own time: beside
        // the kernel's time for the same event (`evtest` on the pad) it
        // gives the delay below this read.
        if down != self.down[slot] {
            tracing::debug!(
                "input edge: host slot {slot} buttons {:#06x} -> {:#06x}, triggers down (left, right) {:?} -> {:?}, \
                 packet number up {steps}",
                self.down[slot] & 0xffff,
                down & 0xffff,
                (self.down[slot] >> 16 & 1, self.down[slot] >> 17 & 1),
                (down >> 16 & 1, down >> 17 & 1),
            );
            self.down[slot] = down;
        }
        observe_host_pad(slot, pad, LastInput::Pad, &HOST_PAD_USED);
    }

    /// `slot` was found empty: the next pad there starts a count of its own.
    fn gone(&mut self, slot: usize) {
        if self.packet[slot].take().is_some() { ACTIVITY.gone(slot); }
    }
}

fn observe_host_pad_into(
    activity: &PadActivity,
    slot: usize,
    pad: &PadState,
    now_us: u64,
    used: &std::sync::atomic::AtomicBool,
) -> (bool, bool) {
    let gesture_started = activity.observe(slot, pad, now_us);
    let pressed = pad.pressed();
    if pressed && !used.load(Ordering::Relaxed) {
        used.store(true, Ordering::Relaxed);
        tracing::debug!(slot, "input: first activity on a host pad");
    }
    (pressed, gesture_started)
}

/// Records host pad activity, last-input style, and first-use flag for either
/// XInput, SDL, or native PlayStation HID pads so `Pad` mode drops legacy KBM
/// overlay equally and `Auto` mode hides the stationary cursor on gesture start.
fn observe_host_pad(
    slot: usize,
    pad: &PadState,
    last_input: LastInput,
    used: &std::sync::atomic::AtomicBool,
) {
    let (pressed, gesture_started) = observe_host_pad_into(&ACTIVITY, slot, pad, now(), used);
    if gesture_started {
        #[cfg(windows)]
        mouse::on_controller_gesture();
    }
    if pressed {
        note_input(last_input);
        mouse::note_pad_activity();
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// The host's input.
trait Source: Send {
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Steam Input families in the slots just read. XInput has no such metadata.
    fn steam_pads(&self) -> [Option<playstation::Sony>; PADS] {
        [None; PADS]
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// What sets a pad's motor speeds on the host (slot; low frequency,
    /// left; high frequency, right). Apart from the source: the host's call
    /// can block, and must not hold up the readings.
    fn rumbler(&self) -> Rumbler;
    /// Sets motor speeds on the underlying host backend (XInput/SDL) directly,
    /// bypassing PlayStation HID routing wrappers so route handoffs can stop
    /// the previous physical backend without diversion.
    fn inner_rumbler(&self) -> Rumbler {
        self.rumbler()
    }
}

type Rumbler = Box<dyn FnMut(usize, u16, u16) + Send>;
type PsRumbler = Box<dyn FnMut(u64, u16, u16) + Send>;

fn fallback(keys: &[KeyState]) -> PadState {
    if mouse::mnk_enabled() {
        return mouse::mnk_pad(keys);
    }
    let on = |vk: u8| {
        if keys.iter().any(|k| k.virtual_key == vk) {
            1.0
        } else {
            0.0
        }
    };
    PadState {
        buttons: FALLBACK_BUTTONS
            .iter()
            .filter(|(vk, _)| on(*vk) != 0.0)
            .fold(0, |all, (_, bit)| all | bit),
        left_trigger: on(b'Z'),
        right_trigger: on(b'C'),
        left_x: on(b'D') - on(b'A'),
        left_y: on(b'W') - on(b'S'),
        right_x: on(b'L') - on(b'J'),
        right_y: on(b'I') - on(b'K'),
    }
}

/// A pad with the keyboard's stand-in state on top: its buttons added, and
/// a trigger or stick the keys drive taking the keys' value while held.
fn with_keys(pad: PadState, keys: &PadState) -> PadState {
    let or = |pad: f32, key: f32| if key != 0.0 { key } else { pad };
    PadState {
        buttons: pad.buttons | keys.buttons,
        left_trigger: or(pad.left_trigger, keys.left_trigger),
        right_trigger: or(pad.right_trigger, keys.right_trigger),
        left_x: or(pad.left_x, keys.left_x),
        left_y: or(pad.left_y, keys.left_y),
        right_x: or(pad.right_x, keys.right_x),
        right_y: or(pad.right_y, keys.right_y),
    }
}

/// The performance panel's key, F9 (`larp_gpu::overlay::perf`), and the
/// crash/debug snapshot key, F12 (`larp_gpu::capture`): neither is passed to
/// the title.
fn perf_key(mut keys: Vec<KeyState>) -> Vec<KeyState> {
    const F9: u8 = 0x78;
    const F12: u8 = 0x7B;
    // (The panel also reads both keys itself now and then, for when the title does not poll.)
    larp_gpu::overlay::perf::key(keys.iter().any(|k| k.virtual_key == F9));
    larp_gpu::capture::snapshot_key(keys.iter().any(|k| k.virtual_key == F12));
    keys.retain(|k| k.virtual_key != F9 && k.virtual_key != F12);
    keys
}

#[cfg(test)]
#[test]
fn perf_key_strips_f9_and_f12_without_touching_f6() {
    let input = vec![
        KeyState { virtual_key: 0x75, ..Default::default() }, // F6 (cursor capture)
        KeyState { virtual_key: 0x78, ..Default::default() }, // F9
        KeyState { virtual_key: 0x7B, ..Default::default() }, // F12
        KeyState { virtual_key: b'W', ..Default::default() },
    ];
    let out = perf_key(input);
    let vks: Vec<u8> = out.iter().map(|k| k.virtual_key).collect();
    assert_eq!(vks, vec![0x75, b'W']);
    // Release F9 and F12 edges so static state stays clean.
    let _ = perf_key(Vec::new());
}

/// The diagnostics keys: F7 (frame capture), F8 (pass recorder).
#[cfg(any(test, feature = "diagnostics"))]
const RECORD_KEYS: [u8; 2] = [0x76, 0x77];

/// The keys left once the diagnostics keys in use (`taken`, in the order
/// of [`RECORD_KEYS`]) are taken out.
#[cfg(any(test, feature = "diagnostics"))]
fn without_record_keys(mut keys: Vec<KeyState>, taken: [bool; 2]) -> Vec<KeyState> {
    keys.retain(|k| !RECORD_KEYS.iter().zip(taken).any(|(&key, taken)| taken && k.virtual_key == key));
    keys
}

/// Which diagnostics keys are in use, in the order of [`RECORD_KEYS`]:
/// F7 while frames are captured, F8 while the pass recorder is on.
#[cfg(any(test, feature = "diagnostics"))]
fn record_keys_taken() -> [bool; 2] {
    #[cfg(feature = "diagnostics")]
    let recorder = larp_gpu::passrec::on();
    #[cfg(not(feature = "diagnostics"))]
    let recorder = false;
    [larp_gpu::capture::on(), recorder]
}

/// Diagnostics: F7, while frames are captured (`LARP_CAPTURE`,
/// `larp_gpu::capture::on`), captures the next frame with its targets
/// (`larp_gpu::capture::key`); F8, while the pass recorder is on
/// (`larp_gpu::passrec`), starts or stops its continuous recording. The
/// title and the settings menu are not given a key taken here; a key not
/// in use stays theirs (F7 also switches the first-person view).
#[cfg(feature = "diagnostics")]
fn record_keys(keys: Vec<KeyState>) -> Vec<KeyState> {
    static HELD: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
    let taken = record_keys_taken();
    for (i, key) in RECORD_KEYS.into_iter().enumerate() {
        if !taken[i] {
            continue;
        }
        let held = keys.iter().any(|k| k.virtual_key == key);
        if HELD[i].swap(held, Ordering::Relaxed) != held && held {
            if i == 0 {
                larp_gpu::capture::key();
            } else {
                larp_gpu::passrec::key();
            }
        }
    }
    without_record_keys(keys, taken)
}

/// Extracts the settings-menu action bitmask, digital gamepad button bitmask
/// (excluding analog stick/trigger axes), and raw keyboard virtual keys for
/// a single poll.
fn menu_poll_state(pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> (u32, u32, Vec<u8>) {
    use crate::settings as menu;
    // Virtual keys: F7, the arrows, Enter, Escape, Tab, Page Up, Page Down,
    // Q and E (the sidebar categories of the F10 look), and Space and F/R (reset row / tab).
    // F10 (0x79) is unified through `settings::menu::F10Latch` rather than polled raw here.
    const KEYS: [(u8, u32); 16] = [
        (0x76, menu::FIRST_PERSON),
        (0x26, menu::UP),
        (0x28, menu::DOWN),
        (0x25, menu::LEFT),
        (0x27, menu::RIGHT),
        (0x0D, menu::CONFIRM),
        (0x1B, menu::BACK),
        (0x09, menu::NEXT_PAGE),
        (0x21, menu::PREV_PAGE),
        (0x22, menu::NEXT_PAGE),
        (0x51, menu::PREV_PAGE),
        (0x45, menu::NEXT_PAGE),
        (0x08, menu::RESET),
        (0x20, menu::RESET),
        (0x46, menu::FILTER),
        (0x52, menu::RESET_ALL),
    ];
    const BUTTONS: [(u32, u32); 10] = [
        (UP, menu::UP),
        (DOWN, menu::DOWN),
        (LEFT, menu::LEFT),
        (RIGHT, menu::RIGHT),
        (A, menu::CONFIRM),
        (B, menu::BACK),
        (LEFT_SHOULDER, menu::PREV_PAGE),
        (RIGHT_SHOULDER, menu::NEXT_PAGE),
        (X, menu::RESET),
        (Y, menu::RESET_ALL),
    ];
    let mut held = KEYS
        .iter()
        .filter(|(vk, _)| keys.iter().any(|k| k.virtual_key == *vk))
        .fold(0, |all, (_, action)| all | action);
    for pad in pads.iter().flatten() {
        // Controller toggle for the F10 settings menu (Issue #32):
        // View + Menu (Back+Start / Create+Options) or LB + RB + View.
        const CHORD_VIEW_MENU: u32 = VIEW | MENU;
        const CHORD_BUMPERS_VIEW: u32 = LEFT_SHOULDER | RIGHT_SHOULDER | VIEW;
        if (pad.buttons & CHORD_VIEW_MENU) == CHORD_VIEW_MENU
            || (pad.buttons & CHORD_BUMPERS_VIEW) == CHORD_BUMPERS_VIEW
        {
            held |= menu::TOGGLE;
        }
        held |= BUTTONS.iter().filter(|(bit, _)| pad.buttons & bit != 0).fold(0, |all, (_, action)| all | action);
        // The left stick as a d-pad.
        for (on, action) in [(pad.left_y > 0.5, menu::UP), (pad.left_y < -0.5, menu::DOWN), (pad.left_x < -0.5, menu::LEFT), (pad.left_x > 0.5, menu::RIGHT)] {
            if on {
                held |= action;
            }
        }
    }
    let raw_vks: Vec<u8> = keys.iter().map(|k| k.virtual_key).collect();
    let pad_buttons = pads.iter().flatten().fold(0u32, |all, p| all | p.buttons);
    (held, pad_buttons, raw_vks)
}

/// The settings menu's share of a poll (`crate::settings`): the actions
/// held on the host's pads and keyboard. While the menu takes the input
/// the title gets pads at rest and no keys.
fn menu_input(pads: &[Option<PadState>; PADS], keys: &[KeyState]) -> bool {
    menu_input_for_focus(pads, keys, host_focused())
}

fn menu_input_for_focus(
    pads: &[Option<PadState>; PADS],
    keys: &[KeyState],
    host_fg: bool,
) -> bool {
    let fg = host_fg && !mouse::ime_composing();
    let f10_down = keys.iter().any(|k| k.virtual_key == 0x79) || f10_physically_down();
    menu_input_with(pads, keys, fg, f10_down)
}

fn menu_input_with(
    pads: &[Option<PadState>; PADS],
    keys: &[KeyState],
    foreground: bool,
    f10_down: bool,
) -> bool {
    use crate::settings as menu;
    let (held, pad_buttons, raw_vks) = menu_poll_state(pads, keys);
    let f10_edge = menu::menu::poll_f10_latch(foreground, f10_down);
    let pad_pressed = pads.iter().flatten().any(PadState::pressed);
    if pad_pressed || !keys.is_empty() {
        menu::from_pad(pad_pressed && keys.is_empty());
    }
    menu::menu::input_with_f10_edge(held, pad_buttons, &raw_vks, f10_edge)
}

#[cfg(windows)]
pub(super) fn host_focused() -> bool {
    host::focused()
}

#[cfg(not(windows))]
pub(super) fn host_focused() -> bool {
    true
}

#[cfg(test)]
static F10_PHYSICAL_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
pub(super) struct ScopedF10PhysicalOverride(u8);

#[cfg(test)]
impl ScopedF10PhysicalOverride {
    pub(super) fn set(down: bool) -> Self {
        let prev = F10_PHYSICAL_OVERRIDE.swap(
            if down { 2 } else { 1 },
            std::sync::atomic::Ordering::Relaxed,
        );
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for ScopedF10PhysicalOverride {
    fn drop(&mut self) {
        F10_PHYSICAL_OVERRIDE.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn f10_physically_down() -> bool {
    #[cfg(test)]
    match F10_PHYSICAL_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    #[cfg(windows)]
    {
        host::f10_physically_down()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
#[test]
fn menu_poll_state_boundary_between_analog_drift_and_digital_close_button() {
    use crate::settings as menu;
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let t1 = t0 + Duration::from_millis(20);

    // Analog drift above the old 0.25 PadState::pressed() threshold (and up to
    // the 0.5 stick-to-direction boundary) must not hold title input after the
    // digital close button releases, while the held digital close button itself
    // remains swallowed until release (#1254).
    let drifting_close = PadState {
        buttons: B,
        left_x: 0.35,
        right_y: -0.35,
        left_trigger: 0.35,
        ..Default::default()
    };
    assert!(drifting_close.pressed());
    let pads_closing = [Some(drifting_close), None, None, None];
    let (held_close, btns_close, vks_close) = menu_poll_state(&pads_closing, &[]);
    assert_eq!(held_close, menu::BACK);
    assert_eq!(btns_close, B);
    let sw = menu::Swallow::start(held_close, btns_close, &vks_close, t0);
    // Digital close button still held: stays swallowed.
    assert!(sw.active(held_close, btns_close, &vks_close, t1));

    // Release B while keeping analog drift above 0.25: PadState::pressed() is
    // still true, but menu_poll_state emits no action or digital button, so
    // swallow ends immediately.
    let drifting_idle = PadState {
        buttons: 0,
        ..drifting_close
    };
    assert!(drifting_idle.pressed());
    let (held_drift, btns_drift, vks_drift) = menu_poll_state(&[Some(drifting_idle), None, None, None], &[]);
    assert_eq!((held_drift, btns_drift), (0, 0));
    assert!(!sw.active(held_drift, btns_drift, &vks_drift, t1));

    // Exact 0.5 boundary still emits no direction; above 0.5 maps to RIGHT
    // without setting pad_buttons, and does not keep a B-close swallow active.
    let at_half = PadState { left_x: 0.5, ..Default::default() };
    assert!(at_half.pressed());
    assert_eq!(menu_poll_state(&[Some(at_half), None, None, None], &[]).0, 0);

    let past_half = PadState { left_x: 0.55, ..Default::default() };
    let (held_past, btns_past, vks_past) = menu_poll_state(&[Some(past_half), None, None, None], &[]);
    assert_eq!((held_past, btns_past), (menu::RIGHT, 0));
    assert!(!sw.active(held_past, btns_past, &vks_past, t1));

    // The same stick direction on both sides of closing F10 must not extend
    // the block once the digital closer releases (#3646).
    let held_left = PadState { left_x: -0.55, ..Default::default() };
    let pads_left = [Some(held_left), None, None, None];
    let (left, buttons, keys) = menu_poll_state(&pads_left, &[]);
    assert_eq!((left, buttons), (menu::LEFT, 0));
    let closing = PadState { buttons: B, ..held_left };
    let (h, b, v) = menu_poll_state(&[Some(closing), None, None, None], &[]);
    let sw_deflected = menu::Swallow::start(h, b, &v, t0);
    assert!(sw_deflected.active(h, b, &v, t1));
    assert!(!sw_deflected.active(left, buttons, &keys, t1));

    // A real D-pad or keyboard Left still blocks until it releases, even
    // when the stick keeps producing that same menu action.
    let dpad = menu::Swallow::start(menu::LEFT, LEFT, &[], t0);
    assert!(dpad.active(left, LEFT, &[], t1));
    assert!(!dpad.active(left, 0, &[], t1));
    let arrow = menu::Swallow::start(menu::LEFT, 0, &[0x25], t0);
    assert!(arrow.active(left, 0, &[0x25], t1));
    assert!(!arrow.active(left, 0, &[], t1));

    // Controller close chord (View+Menu) with analog drift stays swallowed
    // across a slow (~1 s) hold while either chord button is held, then
    // releases despite ongoing drift (or at SWALLOW_MAX if held past the cap).
    let chord_close = PadState { buttons: VIEW | MENU, left_x: 0.35, ..Default::default() };
    let (ch, cb, cv) = menu_poll_state(&[Some(chord_close), None, None, None], &[]);
    assert_eq!((ch, cb), (menu::TOGGLE, VIEW | MENU));
    let sw_chord = menu::Swallow::start(ch, cb, &cv, t0);
    let at_1s = t0 + Duration::from_secs(1);
    assert!(sw_chord.active(ch, cb, &cv, at_1s));
    let view_only = PadState { buttons: VIEW, left_x: 0.35, ..Default::default() };
    let (vh, vb, vv) = menu_poll_state(&[Some(view_only), None, None, None], &[]);
    assert!(sw_chord.active(vh, vb, &vv, at_1s));
    let menu_only = PadState { buttons: MENU, left_x: 0.35, ..Default::default() };
    let (mh, mb, mv) = menu_poll_state(&[Some(menu_only), None, None, None], &[]);
    assert!(sw_chord.active(mh, mb, &mv, at_1s));
    assert!(!sw_chord.active(held_drift, btns_drift, &vks_drift, at_1s + Duration::from_millis(50)));
    assert!(!sw_chord.active(ch, cb, &cv, t0 + menu::SWALLOW_MAX));
}

#[cfg(test)]
#[test]
fn f7_switches_first_person_unless_frame_capture_is_on() {
    use crate::settings as menu;
    let key = |virtual_key| KeyState { virtual_key, ..Default::default() };
    let first_person = |keys: Vec<KeyState>| menu_poll_state(&[None; PADS], &keys).0 & menu::FIRST_PERSON;
    // No capture folder, recorder off: F7 and F8 are left alone, and F7
    // reaches the first-person switch.
    let kept = without_record_keys(vec![key(0x76), key(0x77), key(b'W')], [false, false]);
    assert_eq!(kept.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), [0x76, 0x77, b'W']);
    assert_eq!(first_person(kept), menu::FIRST_PERSON);
    // Capturing: F7 is the capture key's alone.
    let kept = without_record_keys(vec![key(0x76), key(0x77), key(b'W')], [true, false]);
    assert_eq!(kept.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), [0x77, b'W']);
    assert_eq!(first_person(kept), 0);
    // Recorder on: only F8 is taken.
    let kept = without_record_keys(vec![key(0x76), key(0x77)], [false, true]);
    assert_eq!(kept.iter().map(|k| k.virtual_key).collect::<Vec<_>>(), [0x76]);
    // What record_keys takes: F7 only with a capture folder, so with
    // LARP_CAPTURE unset (as in CI) F7 reaches the first-person switch.
    let capturing = std::env::var_os("LARP_CAPTURE").is_some();
    assert_eq!(record_keys_taken()[0], capturing);
    if !capturing {
        assert_eq!(first_person(without_record_keys(vec![key(0x76)], record_keys_taken())), menu::FIRST_PERSON);
    }
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..4].copy_from_slice(b"larp");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency, plus trigger motors when DualSense
            // adaptive triggers are not explicitly disabled (allows late-connected
            // PlayStation pads to receive trigger rumble fallback too).
            rumble_motors: if index < PADS {
                if playstation::hooks_enabled() { 0xF } else { 0x3 }
            } else {
                0
            },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

/// Holdback window (microseconds) after the LAST real host pad disconnects
/// before the synthetic fallback pad is exposed again, so a transient dropout
/// is visible to the title and a quick reconnect does not fight the stand-in.
const DISCONNECT_HOLDBACK_US: u64 = 1_500_000;

/// Tracks disconnect holdback for the LAST real host pad only.
/// Multi-pad disconnects while another real pad remains connected never arm holdback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DisconnectHoldback {
    had_real_pad: bool,
    until: Option<u64>,
}

impl DisconnectHoldback {
    /// Updates holdback given whether any real host pad is connected at `now` (us).
    /// Returns `true` while the synthetic fallback pad should be held back (`None`).
    fn update(&mut self, any_real_pad: bool, now: u64) -> bool {
        if any_real_pad {
            self.had_real_pad = true;
            self.until = None;
            return false;
        }
        if self.had_real_pad {
            self.had_real_pad = false;
            self.until = Some(now.saturating_add(DISCONNECT_HOLDBACK_US));
        }
        if let Some(until) = self.until {
            if now < until {
                return true;
            }
            self.until = None;
        }
        false
    }
}

struct State {
    mapped: bool,
    disconnect_holdback: DisconnectHoldback,
    taps: [taps::Taps; FALLBACK + 1],
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// Sets motor speeds on the underlying host backend (XInput/SDL); taken by
    /// the rumble thread alone. Never lock simultaneously with `ps_rumbler`.
    inner_rumbler: Mutex<Rumbler>,
    /// Sets motor speeds on a PlayStation HID pad by id; taken by the rumble
    /// thread alone. Never lock simultaneously with `inner_rumbler`.
    ps_rumbler: Mutex<PsRumbler>,
    /// The motor levels the title asked for last on each pad and the rumble
    /// thread has not set yet: [`RUMBLE_SET`], the low motor's level << 16,
    /// the high's.
    rumble: [AtomicU64; PADS],
    /// Whether each host slot reported a connected pad on the last poll.
    connected: [AtomicBool; PADS],
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

struct RumbleState {
    seen: [feedback::Feedback; PADS],
    title_held: [(u16, u16); PADS],
    routes: [feedback::FallbackRouteState; PADS],
    fallback_seen: feedback::Feedback,
    fallback_at: Option<Instant>,
    fallback_held: (u16, u16),
}

impl Default for RumbleState {
    fn default() -> Self {
        Self {
            seen: [feedback::Feedback::default(); PADS],
            title_held: [(0, 0); PADS],
            routes: [feedback::FallbackRouteState::default(); PADS],
            fallback_seen: feedback::Feedback::default(),
            fallback_at: None,
            fallback_held: (0, 0),
        }
    }
}

struct RumbleEnv {
    now_instant: Instant,
    feedback: feedback::Feedback,
    usb_haptics_active: bool,
    live_disabled: bool,
    polled_fallback: feedback::Motors,
    use_sdl: bool,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            inner_rumbler: Mutex::new(source.inner_rumbler()),
            ps_rumbler: Mutex::new(Box::new(playstation::rumble)),
            rumble: [const { AtomicU64::new(0) }; PADS],
            connected: [const { AtomicBool::new(false) }; PADS],
            source: Mutex::new(source),
            state: Mutex::new(State {
                mapped: true,
                disconnect_holdback: DisconnectHoldback::default(),
                taps: Default::default(),
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    #[cfg(test)]
    fn for_rumble_test(inner_rumbler: Rumbler, ps_rumbler: PsRumbler) -> Hub {
        struct DummySource;
        impl Source for DummySource {
            fn pad(&mut self, _: usize) -> Option<PadState> {
                None
            }
            fn keys(&mut self) -> Vec<KeyState> {
                Vec::new()
            }
            fn rumbler(&self) -> Rumbler {
                Box::new(|_, _, _| {})
            }
        }
        Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            inner_rumbler: Mutex::new(inner_rumbler),
            ps_rumbler: Mutex::new(ps_rumbler),
            rumble: [const { AtomicU64::new(0) }; PADS],
            connected: [const { AtomicBool::new(false) }; PADS],
            source: Mutex::new(Box::new(DummySource)),
            state: Mutex::new(State {
                mapped: true,
                disconnect_holdback: DisconnectHoldback::default(),
                taps: Default::default(),
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
            }),
            returned: Condvar::new(),
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source);
        larp_gpu::on_every_report(stats::report);
        larp_gpu::queue::on_present(stats::presented);
        hub.poll();
        std::thread::spawn(move || {
            larp_tracy::thread_name("gameinput: poll");
            super::placement::title_thread();
            loop {
                std::thread::sleep(POLL);
                hub.poll();
            }
        });
        std::thread::spawn(move || {
            larp_tracy::thread_name("gameinput: rumble");
            let mut state = RumbleState::default();
            loop {
                std::thread::sleep(POLL);
                hub.rumble(&mut state);
            }
        });
        hub
    }

    /// Sets on the host the motor levels the title asked for since the last
    /// time, composes held title rumble with `PadHaptics` fallback motors via
    /// `.max()` on the primary pad when DualSense USB audio haptics is inactive,
    /// and guarantees an explicit stop on the old backend before any route or
    /// feedback generation handoff.
    fn rumble(&self, state: &mut RumbleState) {
        let env = RumbleEnv {
            now_instant: Instant::now(),
            feedback: feedback::Feedback::current(),
            usb_haptics_active: haptics::usb_endpoint_active(),
            live_disabled: haptics::is_live_disabled(),
            polled_fallback: haptics::take_fallback_motors(),
            use_sdl: SDL.is_some(),
        };
        self.rumble_step(state, env, |slot| PS_SLOT_IDS[slot].load(Ordering::Relaxed));
    }

    fn rumble_step(
        &self,
        state: &mut RumbleState,
        env: RumbleEnv,
        ps_id_for_slot: impl Fn(usize) -> u64,
    ) {
        const FALLBACK_IDLE_TIMEOUT: Duration = Duration::from_millis(80);
        let now = env.feedback;

        if state.fallback_seen != now {
            state.fallback_seen = now;
            state.fallback_at = None;
            state.fallback_held = (0, 0);
        }
        if env.usb_haptics_active || !now.enabled() || env.live_disabled {
            state.fallback_at = None;
            state.fallback_held = (0, 0);
        } else if env.polled_fallback.0 != 0 {
            let speeds = env.polled_fallback.at(now);
            if speeds != (0, 0) {
                state.fallback_at = Some(env.now_instant);
                state.fallback_held = speeds;
            } else {
                state.fallback_at = None;
                state.fallback_held = (0, 0);
            }
        } else if state.fallback_held != (0, 0)
            && state
                .fallback_at
                .is_some_and(|t| env.now_instant.saturating_duration_since(t) >= FALLBACK_IDLE_TIMEOUT)
        {
            state.fallback_at = None;
            state.fallback_held = (0, 0);
        }

        let mut primary_slot = None;
        let mut connected = [false; PADS];
        for (slot, flag) in self.connected.iter().enumerate() {
            let is_connected = flag.load(Ordering::Acquire);
            connected[slot] = is_connected;
            if is_connected && primary_slot.is_none() {
                primary_slot = Some(slot);
            }
        }

        for (slot, wanted) in self.rumble.iter().enumerate() {
            if state.seen[slot] != now || !now.enabled() || !connected[slot] {
                state.title_held[slot] = (0, 0);
            }
            state.seen[slot] = now;

            let motors = feedback::Motors(wanted.swap(0, Ordering::Relaxed));
            let title_updated = motors.0 != 0;
            if title_updated {
                state.title_held[slot] = if connected[slot] {
                    motors.at(now)
                } else {
                    (0, 0)
                };
            }

            let slot_fallback = if primary_slot == Some(slot) {
                state.fallback_held
            } else {
                (0, 0)
            };
            let title = state.title_held[slot];
            let effective = (
                title.0.max(slot_fallback.0),
                title.1.max(slot_fallback.1),
            );

            let ps_id = ps_id_for_slot(slot);
            let inputs = feedback::PadRouteInputs {
                feedback: now,
                connected: connected[slot],
                usb_haptics_active: env.usb_haptics_active && title == (0, 0),
                ps_hid_id: (ps_id != u64::MAX).then_some(ps_id),
                xinput_slot: (!env.use_sdl && connected[slot]).then_some(slot),
                gameinput_slot: (env.use_sdl && connected[slot]).then_some(slot),
            };

            state.routes[slot].apply_dedup(
                inputs,
                effective,
                title_updated,
                |old| match old {
                    feedback::MotorRoute::PlayStationHid(id) => {
                        (lock(&self.ps_rumbler))(id, 0, 0);
                    }
                    feedback::MotorRoute::XInput(s) | feedback::MotorRoute::GameInput(s) => {
                        (lock(&self.inner_rumbler))(s, 0, 0);
                    }
                    feedback::MotorRoute::None | feedback::MotorRoute::UsbHaptics => {}
                },
                |owner, low, high| match owner {
                    feedback::MotorRoute::PlayStationHid(id) => {
                        (lock(&self.ps_rumbler))(id, low, high);
                        // Preserve takeover-race parity with `rumbler_with`: if the HID slot
                        // was released while a non-zero send was in flight, re-stop it immediately.
                        if (low != 0 || high != 0) && ps_id_for_slot(slot) != id {
                            (lock(&self.ps_rumbler))(id, 0, 0);
                        }
                    }
                    feedback::MotorRoute::XInput(s) | feedback::MotorRoute::GameInput(s) => {
                        (lock(&self.inner_rumbler))(s, low, high);
                    }
                    feedback::MotorRoute::None | feedback::MotorRoute::UsbHaptics => {}
                },
            );
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        stats::poll_begins();
        let (pads, keys) = {
            let asked = Instant::now();
            let mut source = lock(&self.source);
            let wait = asked.elapsed();
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            for (slot, pad) in pads.iter().enumerate() {
                self.connected[slot].store(pad.is_some(), Ordering::Release);
            }
            // `LARP_TRAINER=1`: publish host pad buttons to Z-ROX's shared page and hold menu buttons while open.
            let all_buttons = pads.iter().flatten().fold(0u32, |b, p| b | p.buttons);
            let held_by_trainer = menu_share::exchange(all_buttons);
            if held_by_trainer != 0 {
                for pad in pads.iter_mut().flatten() {
                    pad.buttons &= !held_by_trainer;
                }
            }
            let typed = Instant::now();
            let keys = source.keys();
            stats::poll_host(wait, typed.elapsed());
            (pads, keys)
        };
        #[cfg(feature = "diagnostics")]
        let keys = record_keys(keys);
        let keys = perf_key(keys);
        // Neutralise mapped mouse buttons as well as host keys/pads while
        // the settings overlay or pipeline prewarm owns input.
        let blocked = menu_input(&pads, &keys) || larp_gpu::pipeline::holding_input();
        let events = self.state().poll(&self.devices, pads, keys, blocked);
        stats::polled();
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        blocked: bool,
    ) -> Vec<Event> {
        self.poll_at(devices, pads, keys, blocked, now())
    }

    fn poll_at(
        &mut self,
        devices: &[Device; DEVICES],
        mut pads: [Option<PadState>; PADS],
        mut keys: Vec<KeyState>,
        blocked: bool,
        now: u64,
    ) -> Vec<Event> {
        let mut events = std::mem::take(&mut self.pending);
        #[cfg(windows)]
        mouse::retake_after_release();
        if blocked {
            pads = pads.map(|p| p.map(|_| PadState::default()));
            keys.clear();
        } else {
            keys = mouse::filter_drop_pause_keys(keys);
            if !keys.is_empty() {
                mouse::note_kbm_activity();
            }
        }
        if !keys.is_empty() {
            note_input(LastInput::KeyboardMouse);
        }
        let any_pad = pads.iter().any(Option::is_some);
        let hold_fallback = self.disconnect_holdback.update(any_pad, now);
        let mapped = !blocked && maps_keys();
        if std::mem::replace(&mut self.mapped, mapped) != mapped {
            // Relative mouse packets received during the other device's turn
            // must not all become one turn of the camera on hand-off.
            mouse::discard_motion();
        }
        let typed = if mapped { fallback(&keys) } else { PadState::default() };
        let capture = mapped && mouse::mouse_captured();
        let fallback = (!any_pad && !hold_fallback).then(PadState::default);
        for (slot, pad) in pads.into_iter().chain([fallback]).enumerate() {
            // The keyboard also presses every connected pad: hosts list
            // pads that press nothing (a keyboard's analog-joystick
            // interface, a virtual copy of a pad), and with one listed the
            // stand-in is gone, so a title waiting on "its" pad (at its
            // start screen) never heard the keyboard.
            let keys = self.taps[slot].poll(typed, capture && pad.is_some(), now);
            let pad = pad.map(|p| with_keys(p, &keys));
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if let Value::Pad(pad) = &value {
                stats::changed(index, slot.sequence, now, pad);
            }
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::debug!(device = index, connected = !was, "input device: connection changed");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

/// Shared SDL gamepad reader so `LARP_PROMPTS=auto` can inspect idle pad
/// presence at startup without starting a second SDL thread.
static SDL: LazyLock<Option<std::sync::Arc<sdl::Shared>>> = LazyLock::new(|| match sdl::start() {
    Ok(shared) => Some(shared),
    Err(why) => {
        let hid = playstation::mode() != playstation::Mode::Off;
        if hid {
            tracing::warn!("host pads: from XInput (PlayStation pads via native HID): {why}");
        } else {
            tracing::warn!("host pads: from XInput, which sees no DualShock 4 or DualSense: {why}");
        }
        None
    }
});

/// Connected SDL pad presence for startup `LARP_PROMPTS=auto` (does not record activity).
pub fn sdl_prompt_pad() -> Option<LastInput> {
    SDL.as_deref().and_then(sdl::Shared::prompt_pad)
}

/// The host's input: pads from SDL when it starts, else from XInput, wrapped
/// with PlayStation HID fallback unless `LARP_DUALSENSE=0`; the keyboard
/// either way.
fn host() -> Box<dyn Source> {
    let inner: Box<dyn Source> = match SDL.as_ref() {
        Some(shared) => shared.source(),
        None => Box::new(host::Host::default()),
    };
    Box::new(PlayStationSource::new(inner))
}

/// Native PlayStation HID pad IDs currently assigned to each slot.
static PS_SLOT_IDS: [AtomicU64; PADS] = [const { AtomicU64::new(u64::MAX) }; PADS];

/// [`ps_route`], and a slot that changed hands starts with no activity.
fn ps_slot(slot: usize, id: u64, ps_rumble: fn(u64, u16, u16)) {
    if ps_route(slot, id, ps_rumble) {
        ACTIVITY.gone(slot);
    }
}

/// Routes `slot` to HID pad `id` (`u64::MAX`: to none) and stops the motors
/// of the HID pad that leaves it, which the title's rumble for the slot no
/// longer reaches. Whether the slot changed hands.
fn ps_route(slot: usize, id: u64, ps_rumble: fn(u64, u16, u16)) -> bool {
    let old = PS_SLOT_IDS[slot].swap(id, Ordering::Relaxed);
    if old != id && old != u64::MAX {
        ps_rumble(old, 0, 0);
    }
    old != id
}

struct PlayStationSource {
    inner: Box<dyn Source>,
    inner_pads: [Option<PadState>; PADS],
    ps_cache: Vec<(u64, PadState)>,
    /// Sets a HID pad's motor speeds ([`playstation::rumble`]): here, to stop
    /// the pad that leaves a slot.
    ps_rumble: fn(u64, u16, u16),
}

impl PlayStationSource {
    fn new(inner: Box<dyn Source>) -> Self {
        Self {
            inner,
            inner_pads: [None; PADS],
            ps_cache: Vec::new(),
            ps_rumble: playstation::rumble,
        }
    }

    #[cfg(test)]
    fn pad_with(
        &mut self,
        slot: usize,
        mode: playstation::Mode,
        read_ps: impl FnOnce(&mut Vec<(u64, PadState)>),
        on_ps: impl FnMut(usize, &PadState),
    ) -> Option<PadState> {
        self.poll_with(slot, mode, |out, _| read_ps(out), on_ps)
    }

    fn poll_with(
        &mut self,
        slot: usize,
        mode: playstation::Mode,
        read_ps: impl FnOnce(&mut Vec<(u64, PadState)>, [Option<playstation::Sony>; PADS]),
        mut on_ps: impl FnMut(usize, &PadState),
    ) -> Option<PadState> {
        let ps_rumble = self.ps_rumble;
        if slot == 0 {
            let inner = &mut self.inner;
            self.inner_pads = playstation::read_xinput_slots(
                |i| inner.pad(i),
                // Called for every slot an inner pad reads, every poll. Only a
                // takeover (the slot leaving a HID pad) releases anything: the
                // HID pad's routing and motors go, and so does its activity
                // window unless the inner pad's own sample is pressed. An inner
                // pad that already held the slot keeps its window.
                |i, inner_pad| {
                    if ps_route(i, u64::MAX, ps_rumble) && !inner_pad.pressed() {
                        ACTIVITY.gone(i);
                    }
                },
            );
            if mode == playstation::Mode::Off {
                self.ps_cache.clear();
            } else {
                let steam = if mode == playstation::Mode::Auto {
                    inner.steam_pads()
                } else {
                    [None; PADS]
                };
                read_ps(&mut self.ps_cache, steam);
            }
        }
        // Inner pads (XInput or SDL) claim their slots first; any vacant slot
        // is filled by PlayStation HID in slot order 0..PADS.
        if let Some(pad) = self.inner_pads[slot] {
            return Some(pad);
        }
        if let Some((ps_id, ps_pad)) = playstation::hid_for_slot(slot, &self.ps_cache, |i| {
            PS_SLOT_IDS[i].load(Ordering::Relaxed)
        }) {
            ps_slot(slot, ps_id, ps_rumble);
            on_ps(slot, &ps_pad);
            return Some(ps_pad);
        }
        ps_slot(slot, u64::MAX, ps_rumble);
        None
    }

    fn rumbler_with(
        &self,
        mut on_ps_rumble: impl FnMut(u64, u16, u16) + Send + 'static,
    ) -> Rumbler {
        let mut inner_rumble = self.inner.rumbler();
        Box::new(move |slot, low, high| {
            let ps_id = PS_SLOT_IDS[slot].load(Ordering::Relaxed);
            if ps_id != u64::MAX {
                on_ps_rumble(ps_id, low, high);
                // A title rumble update can race a slot takeover after the first load.
                // Re-stop the old owner if that update landed after the takeover stop.
                if PS_SLOT_IDS[slot].load(Ordering::Relaxed) != ps_id {
                    on_ps_rumble(ps_id, 0, 0);
                }
                return;
            }
            inner_rumble(slot, low, high);
        })
    }
}

impl Source for PlayStationSource {
    fn pad(&mut self, slot: usize) -> Option<PadState> {
        self.poll_with(
            slot,
            playstation::mode(),
            playstation::pads_into,
            |slot, ps_pad| {
                observe_host_pad(slot, ps_pad, LastInput::PlayStationPad, &HOST_PAD_USED);
            },
        )
    }

    fn keys(&mut self) -> Vec<KeyState> {
        self.inner.keys()
    }

    fn rumbler(&self) -> Rumbler {
        self.rumbler_with(playstation::rumble)
    }

    fn inner_rumbler(&self) -> Rumbler {
        self.inner.inner_rumbler()
    }
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(script::wrap(host())));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::debug!("GameInputCreate: called");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input: QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    stats::timestamp();
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    stats::call(stats::Call::Current, hub.index(device));
    let mut state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "input: current reading"
    );
    counted(&state, hub.index(device), found, true);
    let seen = found.and_then(|r| match r.value {
        Value::Pad(p) => Some((hub.index(r.device)?, p)),
        _ => None,
    });
    let result = hand(out, found);
    if result == S_OK && let Some((slot, pad)) = seen { state.taps[slot].read(pad); }
    result
}

/// Counts what a reading call on `device` answers (`stats`).
fn counted(state: &State, device: Option<usize>, found: Option<&Ref>, current: bool) {
    match found {
        Some(r) if matches!(r.value, Value::Pad(_)) => {
            // SAFETY: our readings name one of the hub's devices.
            let index = unsafe { (*r.device).index };
            let newest = state.slots[index].sequence;
            stats::pad_reading(index, r.sequence, r.timestamp, newest, current);
        }
        Some(_) => {}
        None => stats::failed(device, false),
    }
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    let call = if forward {
        stats::Call::Next
    } else {
        stats::Call::Previous
    };
    stats::call(call, hub.index(reference.device));
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        stats::failed(Some(index), true);
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    counted(&state, Some(index), found, false);
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    stats::call(stats::Call::Temporal, hub.index(device));
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    let found = history.iter().rev().find(|r| r.timestamp <= time);
    counted(&state, Some(index), found, false);
    hand(out, found)
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

// shortcut: reading callbacks never run; the title registers none
// (it polls).
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    tracing::warn!("input: reading callbacks are never called");
    token(out)
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::debug!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input: device callback registered"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// Guide button and keyboard layout callbacks: neither ever changes here.
extern "system" fn register_other(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input: dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("input: aggregate device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50 guide button
    register_other as *const (),      // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped. XInput has none; SDL drives them
// (`SDL_RumbleGamepadTriggers`) on pads that have them, and is not asked to.
// The title sends trigger levels in slot 0x50.
extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.index >= PADS {
        return;
    }
    let [low, high, left_trigger, right_trigger] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    if playstation::enabled() {
        playstation::set_levels(left_trigger, right_trigger);
    }
    let speed = |level: f32| {
        if level.is_finite() {
            (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16
        } else {
            0
        }
    };
    // The call returns at once, as the API's does: the levels are left for
    // the rumble thread, which sets the newest on the host. The title calls
    // this from its input update; the host's call can block, and under the
    // source's lock it held up the readings as well.
    let asked = Instant::now();
    let wanted = feedback::Feedback::current()
        .motors(speed(low), speed(high))
        .0;
    device.hub().rumble[device.index].store(wanted, Ordering::Relaxed);
    stats::rumble(asked.elapsed());
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device: method not implemented"
    );
    E_NOTIMPL
}

static DEVICE: Table<21> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    unsupported::<0x28> as *const (), // battery
    unsupported::<0x30> as *const (), // force feedback
    unsupported::<0x38> as *const (), //
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    unsupported::<0xa0> as *const (), //
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        Value::Pad(_) => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    match &reading(this).value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            true
        }
        _ => false,
    }
}
/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<25> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    nothing as *const (),           // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState,
        XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow (up to 67 ms),
    /// so a thread of its own does it, this often
    /// ([`empty_slots`]); the poll thread asks only about slots with a pad.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);
    /// Per host slot: a pad was there when it was last asked about.
    static CONNECTED: [std::sync::atomic::AtomicBool; PADS] = [const { std::sync::atomic::AtomicBool::new(false) }; PADS];
    /// A trigger pressed past this counts as down in the edge lines.
    const TRIGGER_DOWN: u8 = 128;

    /// Asks XInput about every slot that had no pad when last asked.
    fn empty_slots() {
        for (slot, connected) in CONNECTED.iter().enumerate() {
            if connected.load(Ordering::Relaxed) {
                continue;
            }
            let mut state = XINPUT_STATE::default();
            let asked = Instant::now();
            // SAFETY: room for the state.
            let found = unsafe { XInputGetState(slot as u32, &mut state) } == 0;
            stats::get_state(asked.elapsed(), false);
            connected.store(found, Ordering::Relaxed);
        }
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    /// Our button bits as XInput's.
    pub(super) fn xinput_buttons(buttons: u32) -> u16 {
        BUTTONS.iter().filter(|(_, bit)| buttons & bit != 0).fold(0, |all, (host, _)| all | host)
    }

    fn xinput_state(slot: usize, packets: &mut Packets) -> Option<XINPUT_STATE> {
        if CONNECTED[slot].load(Ordering::Relaxed) {
            let mut state = XINPUT_STATE::default();
            let asked = Instant::now();
            // SAFETY: room for the state.
            let failed = unsafe { XInputGetState(slot as u32, &mut state) } != 0;
            stats::get_state(asked.elapsed(), !failed);
            if !failed {
                return Some(state);
            }
            CONNECTED[slot].store(false, Ordering::Relaxed);
            packets.gone(slot);
        }
        None
    }

    #[derive(Default)]
    pub(super) struct Host {
        packets: Packets,
    }

    impl Source for Host {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            // The slots are asked about once here, so that the first poll
            // sees the pads there are, then by a thread of their own.
            static EMPTY: std::sync::Once = std::sync::Once::new();
            EMPTY.call_once(|| {
                empty_slots();
                std::thread::spawn(|| {
                    larp_tracy::thread_name("gameinput: empty slots");
                    loop {
                        std::thread::sleep(EMPTY_SLOT_RECHECK);
                        empty_slots();
                    }
                });
            });
            let state = xinput_state(slot, &mut self.packets)?;
            let down = u32::from(state.Gamepad.wButtons)
                | (u32::from(state.Gamepad.bLeftTrigger >= TRIGGER_DOWN) << 16)
                | (u32::from(state.Gamepad.bRightTrigger >= TRIGGER_DOWN) << 17);
            let pad = convert(&state.Gamepad);
            self.packets.read(slot, state.dwPacketNumber, down, &pad);
            Some(pad)
        }

        fn keys(&mut self) -> Vec<KeyState> {
            keys()
        }

        fn rumbler(&self) -> Rumbler {
            Box::new(|slot, low, high| {
                let speeds = XINPUT_VIBRATION {
                    wLeftMotorSpeed: low,
                    wRightMotorSpeed: high,
                };
                let asked = Instant::now();
                // SAFETY: a valid vibration; an empty slot just fails.
                unsafe { XInputSetState(slot as u32, &speeds) };
                stats::set_state(asked.elapsed());
            })
        }
    }

    /// Stops motors on any connected XInput pad on exit (idempotent; no-op when
    /// no XInput slot was marked connected).
    pub(super) fn stop_xinput_rumble() {
        let zero = XINPUT_VIBRATION {
            wLeftMotorSpeed: 0,
            wRightMotorSpeed: 0,
        };
        for (slot, connected) in CONNECTED.iter().enumerate() {
            if connected.swap(false, Ordering::AcqRel) {
                // SAFETY: plain struct; an empty slot just fails.
                unsafe { XInputSetState(slot as u32, &zero) };
            }
        }
    }

    /// Keys held down while our process has focus, none without it.
    pub(super) fn keys() -> Vec<KeyState> {
        if !focused() {
            mouse::on_focus_poll_lost();
            return Vec::new();
        }
        mouse::on_focus_poll_gained();
        if mouse::ime_composing() {
            return Vec::new();
        }
        // Left/right modifier keys only, as devices report them; no mouse buttons (below 0x08),
        // and no IME VK_PROCESSKEY (0xE5) or VK_PACKET (0xE7) synthetic keys.
        let held = (0x08..=0xFE_u8)
            .filter(|vk| !(0x10..=0x12).contains(vk) && !matches!(vk, 0xE5 | 0xE7))
            // SAFETY: plain queries.
            .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0);
        let polled = key_states(held);
        mouse::resolve_polled_keys(&polled)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn key_states_preserve_order_and_virtual_keys() {
            let keys = key_states([b'A', b'B', b'Z'].into_iter());

            assert_eq!(
                keys.iter().map(|key| key.virtual_key).collect::<Vec<_>>(),
                [b'A', b'B', b'Z']
            );
            assert!(keys.iter().all(|key| key.code_point == 0 && !key.dead_key));
        }

        #[test]
        fn native_sony_hid_activity_sets_host_pad_used() {
            let activity = PadActivity::new();
            let used = std::sync::atomic::AtomicBool::new(false);
            let idle = PadState::default();
            assert_eq!(observe_host_pad_into(&activity, 0, &idle, 1_000, &used), (false, false));
            assert!(!used.load(Ordering::Relaxed));

            let active = PadState { buttons: A, ..Default::default() };
            assert_eq!(observe_host_pad_into(&activity, 0, &active, 2_000, &used), (true, true));
            assert!(used.load(Ordering::Relaxed));
        }

        #[test]
        fn disconnect_holdback_applies_to_last_real_pad_only_and_clears_on_reconnect() {
            let mut hb = DisconnectHoldback::default();
            // Boot with no real pads: fallback is never held back.
            assert!(!hb.update(false, 10_000));

            // Multi-pad: pad 0 + pad 1 connected, pad 0 disconnects while pad 1 remains -> no holdback.
            assert!(!hb.update(true, 20_000));
            assert!(!hb.update(true, 30_000));

            // Last real pad disconnects at t=100_000 -> holdback active until t=100_000 + DISCONNECT_HOLDBACK_US.
            assert!(hb.update(false, 100_000));
            assert!(hb.update(false, 100_000 + DISCONNECT_HOLDBACK_US - 1));
            // Once holdback expires, fallback returns cleanly.
            assert!(!hb.update(false, 100_000 + DISCONNECT_HOLDBACK_US));

            // Reconnect during holdback clears holdback immediately.
            assert!(!hb.update(true, 2_000_000));
            assert!(hb.update(false, 2_100_000));
            assert!(!hb.update(true, 2_200_000));
            assert!(hb.update(false, 2_300_000));

            // Verify end-to-end in State::poll_at: multi-pad vs last-real-pad disconnect.
            // Hold `mouse::test_lock()` because `State::poll_at` interacts with mouse globals.
            let _mouse_guard = mouse::test_lock();
            let devices: [Device; DEVICES] = std::array::from_fn(Device::new);
            let mut state = State {
                mapped: true,
                disconnect_holdback: DisconnectHoldback::default(),
                taps: Default::default(),
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
            };
            let pad = PadState { buttons: A, ..Default::default() };
            // Both pads connected -> fallback disconnected.
            let _ = state.poll_at(&devices, [Some(pad), Some(pad), None, None], Vec::new(), false, 100);
            assert!(state.slots[0].connected && state.slots[1].connected);
            assert!(!state.slots[FALLBACK].connected);

            // Disconnect pad 0 while pad 1 remains -> pad 1 stays connected, fallback still off.
            let _ = state.poll_at(&devices, [None, Some(pad), None, None], Vec::new(), false, 200);
            assert!(!state.slots[0].connected && state.slots[1].connected);
            assert!(!state.slots[FALLBACK].connected);

            // Disconnect last real pad (pad 1) -> fallback held back during holdback window.
            let _ = state.poll_at(&devices, [None, None, None, None], Vec::new(), false, 1_000);
            assert!(!state.slots[1].connected);
            assert!(!state.slots[FALLBACK].connected, "fallback must stay held back while last pad just disconnected");

            // Still held back before deadline.
            let _ = state.poll_at(
                &devices,
                [None, None, None, None],
                Vec::new(),
                false,
                1_000 + DISCONNECT_HOLDBACK_US - 1,
            );
            assert!(!state.slots[FALLBACK].connected);

            // Past holdback deadline -> fallback resumes.
            let _ = state.poll_at(
                &devices,
                [None, None, None, None],
                Vec::new(),
                false,
                1_000 + DISCONNECT_HOLDBACK_US,
            );
            assert!(state.slots[FALLBACK].connected);
        }
    }

    fn key_states(held: impl Iterator<Item = u8>) -> Vec<KeyState> {
        held.map(|vk| KeyState {
            // SAFETY: plain query.
            scan_code: unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) },
            virtual_key: vk,
            // shortcut: no characters (code point 0);
            // the title reads scan codes and virtual keys only.
            ..Default::default()
        })
        .collect()
    }

    /// The foreground window is one of ours (the title's or our fallback).
    pub(super) fn focused() -> bool {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
    }

    /// Physical high-bit read for `VK_F10` (`0x79`) used by the unified F10 latch.
    pub(super) fn f10_physically_down() -> bool {
        // SAFETY: plain query.
        unsafe { GetAsyncKeyState(0x79) < 0 }
    }

}

/// `LARP_TRAINER=1` (off by default): a page shared with a mod menu running inside the title
/// (the Z-ROX trainer). We publish the host pads' buttons there, and while the menu says it is
/// open, the buttons that drive it (D-pad, A, B, LB, RB) are held back from the title, so they
/// move the menu and not the game. The menu writes a heartbeat; one that stops (the menu gone)
/// ends the hold within a second. Without the switch no page is mapped and nothing changes.
///
/// Ported from Darner / Zettrox's `cgbj-controller-hold.patch` (Z-ROX), GPL-3.0.
mod menu_share {
    use super::{A, B, DOWN, LEFT, LEFT_SHOULDER, RIGHT, RIGHT_SHOULDER, UP};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    /// "ZROX" in the address, 64 KiB aligned; the menu looks for the page here.
    pub const ADDRESS: usize = 0x5A52_4F58_0000;
    const MAGIC: u32 = 0x5A52_4F58;
    const MENU_BUTTONS: u32 = UP | DOWN | LEFT | RIGHT | A | B | LEFT_SHOULDER | RIGHT_SHOULDER;

    #[repr(C)]
    struct Page {
        magic: AtomicU32,
        version: AtomicU32,
        buttons: AtomicU32,
        menu_open: AtomicU32,
        heartbeat: AtomicU32,
    }

    static PAGE: LazyLock<Option<&'static Page>> =
        LazyLock::new(|| if super::super::trainer() { map() } else { None });
    static BEAT: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));

    #[cfg(windows)]
    fn map() -> Option<&'static Page> {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        // SAFETY: a fresh committed page at a fixed address, or null if it is taken.
        let at = unsafe { VirtualAlloc(ADDRESS as *const _, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if at as usize != ADDRESS {
            tracing::info!("trainer menu page not mapped (address taken)");
            return None;
        }
        // SAFETY: committed, zeroed, ours for the process' life; only atomics live there.
        let page = unsafe { &*(at as *const Page) };
        page.version.store(1, Ordering::Relaxed);
        page.magic.store(MAGIC, Ordering::Release);
        tracing::info!("trainer menu page mapped (LARP_TRAINER=1)");
        Some(page)
    }

    #[cfg(not(windows))]
    fn map() -> Option<&'static Page> {
        None
    }

    /// Publishes the host pads' `buttons`; returns the buttons to hold back from the title.
    pub fn exchange(buttons: u32) -> u32 {
        let Some(page) = *PAGE else { return 0 };
        page.buttons.store(buttons, Ordering::Release);
        if page.menu_open.load(Ordering::Acquire) != 1 {
            return 0;
        }
        let beat = page.heartbeat.load(Ordering::Acquire);
        let mut last = BEAT.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if last.0 != beat || last.1.is_none() {
            *last = (beat, Some(now));
        }
        if last.1.is_some_and(|t| now.duration_since(t) > Duration::from_secs(1)) {
            return 0;
        }
        MENU_BUTTONS
    }
}

#[cfg(test)]
mod playstation_source_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[cfg(windows)]
    use std::sync::Barrier;

    struct FakeSource {
        pads: Arc<Mutex<[Option<PadState>; PADS]>>,
        rumbles: Arc<Mutex<Vec<(usize, u16, u16)>>>,
        steam: Arc<Mutex<[Option<playstation::Sony>; PADS]>>,
    }

    impl Source for FakeSource {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            let pad = self.pads.lock().unwrap()[slot]?;
            ACTIVITY.observe(slot, &pad, now());
            Some(pad)
        }

        fn steam_pads(&self) -> [Option<playstation::Sony>; PADS] {
            *self.steam.lock().unwrap()
        }

        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }

        fn rumbler(&self) -> Rumbler {
            let rumbles = self.rumbles.clone();
            Box::new(move |slot, low, high| {
                rumbles.lock().unwrap().push((slot, low, high));
            })
        }
    }

    static PS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn playstation_source_routes_hid_beside_inner_and_releases_on_takeover() {
        let _guard = PS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for slot in 0..PADS {
            PS_SLOT_IDS[slot].store(u64::MAX, Ordering::Relaxed);
        }
        let inner_pads = Arc::new(Mutex::new([None; PADS]));
        let inner_rumbles = Arc::new(Mutex::new(Vec::new()));
        let inner_steam = Arc::new(Mutex::new([None; PADS]));
        let ps_rumbles = Arc::new(Mutex::new(Vec::new()));
        let mut src = PlayStationSource::new(Box::new(FakeSource {
            pads: inner_pads.clone(),
            rumbles: inner_rumbles.clone(),
            steam: inner_steam.clone(),
        }));
        let mut rumbler = {
            let ps_rumbles = ps_rumbles.clone();
            src.rumbler_with(move |id, low, high| {
                ps_rumbles.lock().unwrap().push((id, low, high));
            })
        };

        let ds = PadState { buttons: A, ..Default::default() };
        let xb = PadState { buttons: B, ..Default::default() };

        assert_eq!(
            src.pad_with(
                0,
                playstation::Mode::Auto,
                |out| {
                    out.clear();
                    out.push((42, ds));
                },
                |_, _| {}
            ),
            Some(ds)
        );
        assert_eq!(PS_SLOT_IDS[0].load(Ordering::Relaxed), 42);
        rumbler(0, 0x1111, 0x2222);
        assert_eq!(*ps_rumbles.lock().unwrap(), vec![(42, 0x1111, 0x2222)]);
        assert!(inner_rumbles.lock().unwrap().is_empty());

        inner_pads.lock().unwrap()[0] = Some(xb);
        assert_eq!(
            src.pad_with(
                0,
                playstation::Mode::Auto,
                |out| {
                    out.clear();
                    out.push((42, ds));
                },
                |_, _| {}
            ),
            Some(xb)
        );
        assert_eq!(PS_SLOT_IDS[0].load(Ordering::Relaxed), u64::MAX);
        assert_eq!(
            src.pad_with(
                1,
                playstation::Mode::Auto,
                |_| panic!("not polled on slot 1"),
                |_, _| {}
            ),
            Some(ds)
        );
        assert_eq!(PS_SLOT_IDS[1].load(Ordering::Relaxed), 42);
        rumbler(0, 0x3333, 0x4444);
        assert_eq!(*inner_rumbles.lock().unwrap(), vec![(0, 0x3333, 0x4444)]);
        rumbler(1, 0x5555, 0x6666);
        assert_eq!(
            *ps_rumbles.lock().unwrap(),
            vec![(42, 0x1111, 0x2222), (42, 0x5555, 0x6666)]
        );

        assert_eq!(
            src.pad_with(
                0,
                playstation::Mode::Off,
                |_| panic!("Mode::Off must not poll HID"),
                |_, _| {}
            ),
            Some(xb)
        );
        assert_eq!(
            src.pad_with(
                1,
                playstation::Mode::Off,
                |_| panic!("Mode::Off must not poll HID"),
                |_, _| {}
            ),
            None
        );
        assert_eq!(PS_SLOT_IDS[1].load(Ordering::Relaxed), u64::MAX);
    }

    #[test]
    fn a_takeover_keeps_the_inner_pads_activity_and_stops_hid_rumble() {
        let _guard = PS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reset = || {
            for slot in 0..PADS {
                PS_SLOT_IDS[slot].store(u64::MAX, Ordering::Relaxed);
                ACTIVITY.gone(slot);
            }
        };
        reset();
        thread_local! {
            static SENT: std::cell::RefCell<Vec<(u64, u16, u16)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let inner_pads = Arc::new(Mutex::new([None; PADS]));
        let mut src = PlayStationSource::new(Box::new(FakeSource {
            pads: inner_pads.clone(),
            rumbles: Arc::new(Mutex::new(Vec::new())),
            steam: Arc::new(Mutex::new([None; PADS])),
        }));
        src.ps_rumble = |id, low, high| SENT.with_borrow_mut(|sent| sent.push((id, low, high)));
        let ds = PadState { buttons: A, ..Default::default() };
        let ds4 = PadState { buttons: X, ..Default::default() };
        let xb = PadState { buttons: B, ..Default::default() };
        let mut poll = |hid: &[(u64, PadState)]| -> [Option<PadState>; PADS] {
            std::array::from_fn(|slot| {
                src.pad_with(
                    slot,
                    playstation::Mode::Auto,
                    |out| {
                        out.clear();
                        out.extend_from_slice(hid);
                    },
                    |_, _| {},
                )
            })
        };

        assert_eq!(poll(&[(42, ds), (43, ds4)])[..3], [Some(ds), Some(ds4), None]);
        assert!(SENT.take().is_empty());

        inner_pads.lock().unwrap()[0] = Some(xb);
        assert_eq!(poll(&[(42, ds), (43, ds4)])[..3], [Some(xb), Some(ds4), Some(ds)]);
        assert_eq!(SENT.take(), [(42, 0, 0)]);
        assert_ne!(ACTIVITY.0[0].load(Ordering::Relaxed), 0);
        reset();
    }

    #[test]
    #[cfg(windows)]
    fn rumble_update_in_flight_cannot_restart_a_released_hid_pad() {
        let _guard = PS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for slot in 0..PADS {
            PS_SLOT_IDS[slot].store(u64::MAX, Ordering::Relaxed);
        }
        const ID: u64 = 42;
        PS_SLOT_IDS[0].store(ID, Ordering::Relaxed);
        let entered = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        let src = PlayStationSource::new(Box::new(FakeSource {
            pads: Arc::new(Mutex::new([None; PADS])),
            rumbles: Arc::new(Mutex::new(Vec::new())),
            steam: Arc::new(Mutex::new([None; PADS])),
        }));
        let callback_entered = entered.clone();
        let callback_resume = resume.clone();
        let updates = Arc::new(Mutex::new(Vec::new()));
        let callback_updates = updates.clone();
        let mut rumbler = src.rumbler_with(move |id, low, high| {
            if low != 0 || high != 0 {
                callback_entered.wait();
                callback_resume.wait();
            }
            callback_updates.lock().unwrap().push((id, low, high));
        });

        let update = std::thread::spawn(move || rumbler(0, 0x1111, 0x2222));
        entered.wait();
        ps_slot(0, u64::MAX, |_, _, _| {});
        resume.wait();
        update.join().expect("the in-flight rumble update");
        for slot in 0..PADS {
            PS_SLOT_IDS[slot].store(u64::MAX, Ordering::Relaxed);
        }
        assert_eq!(*updates.lock().unwrap(), vec![(ID, 0x1111, 0x2222), (ID, 0, 0)]);
    }

    #[test]
    #[cfg(windows)]
    fn a_steam_mapped_pad_replaces_its_hid_twin_and_gives_it_back_on_detach() {
        let _guard = PS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reset = || {
            for slot in 0..PADS {
                PS_SLOT_IDS[slot].store(u64::MAX, Ordering::Relaxed);
                ACTIVITY.gone(slot);
            }
        };
        reset();
        let inner_pads = Arc::new(Mutex::new([None; PADS]));
        let inner_steam = Arc::new(Mutex::new([None; PADS]));
        let inner_rumbles = Arc::new(Mutex::new(Vec::new()));
        let ps_rumbles = Arc::new(Mutex::new(Vec::new()));
        let mut src = PlayStationSource::new(Box::new(FakeSource {
            pads: inner_pads.clone(),
            rumbles: inner_rumbles.clone(),
            steam: inner_steam.clone(),
        }));
        let mut rumbler = {
            let ps_rumbles = ps_rumbles.clone();
            src.rumbler_with(move |id, low, high| ps_rumbles.lock().unwrap().push((id, low, high)))
        };
        let ds = PadState { buttons: A, ..Default::default() };
        let xb = PadState { buttons: B, ..Default::default() };
        let hid = |out: &mut Vec<(u64, PadState)>, steam: [Option<playstation::Sony>; PADS]| {
            *out = playstation::test_states(&[(42, playstation::Sony::DualSense, ds)], &steam);
        };
        let mut poll = || -> [Option<PadState>; PADS] {
            std::array::from_fn(|slot| src.poll_with(slot, playstation::Mode::Auto, hid, |_, _| {}))
        };
        let owners = || PS_SLOT_IDS.each_ref().map(|id| id.load(Ordering::Relaxed));
        const NONE: u64 = u64::MAX;

        assert_eq!(poll(), [Some(ds), None, None, None]);
        assert_eq!(owners(), [42, NONE, NONE, NONE]);
        rumbler(0, 0x1111, 0x2222);
        assert_eq!(*ps_rumbles.lock().unwrap(), [(42, 0x1111, 0x2222)]);

        inner_pads.lock().unwrap()[0] = Some(ds);
        inner_steam.lock().unwrap()[0] = Some(playstation::Sony::DualSense);
        assert_eq!(poll(), [Some(ds), None, None, None]);
        assert_eq!(owners(), [NONE; PADS]);
        rumbler(0, 0x3333, 0x4444);
        assert_eq!(*inner_rumbles.lock().unwrap(), [(0, 0x3333, 0x4444)]);
        assert_eq!(ps_rumbles.lock().unwrap().len(), 1);

        inner_pads.lock().unwrap()[0] = None;
        inner_steam.lock().unwrap()[0] = None;
        assert_eq!(poll(), [Some(ds), None, None, None]);
        assert_eq!(owners(), [42, NONE, NONE, NONE]);
        rumbler(0, 0x5555, 0x6666);
        assert_eq!(ps_rumbles.lock().unwrap().last(), Some(&(42, 0x5555, 0x6666)));

        inner_pads.lock().unwrap()[0] = Some(xb);
        assert_eq!(poll(), [Some(xb), Some(ds), None, None]);
        assert_eq!(owners(), [NONE, 42, NONE, NONE]);
        reset();
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum RumbleCall {
        Inner(usize, u16, u16),
        PsHid(u64, u16, u16),
    }

    fn make_rumble_test_hub() -> (Hub, Arc<Mutex<Vec<RumbleCall>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let inner_log = log.clone();
        let ps_log = log.clone();
        let hub = Hub::for_rumble_test(
            Box::new(move |slot, lo, hi| {
                inner_log.lock().unwrap().push(RumbleCall::Inner(slot, lo, hi));
            }),
            Box::new(move |id, lo, hi| {
                ps_log.lock().unwrap().push(RumbleCall::PsHid(id, lo, hi));
            }),
        );
        (hub, log)
    }

    #[test]
    fn hub_rumble_splits_inner_and_ps_hid_on_bidirectional_handoff() {
        let (hub, log) = make_rumble_test_hub();
        hub.connected[0].store(true, Ordering::Release);
        let mut state = RumbleState::default();
        let gen0 = feedback::Feedback::INITIAL;
        let t0 = Instant::now();

        // Start on XInput(0) with active title rumble.
        hub.rumble[0].store(gen0.motors(1000, 2000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 1000, 2000)]
        );

        // Handoff XInput(0) -> PlayStationHid(77): stop MUST hit inner_rumbler(0, 0, 0),
        // NEVER diverted to ps_rumbler(77, 0, 0), before ps_rumbler(77, 1000, 2000).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(4),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |slot| if slot == 0 { 77 } else { u64::MAX },
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                RumbleCall::Inner(0, 0, 0),
                RumbleCall::PsHid(77, 1000, 2000),
            ]
        );

        // Reverse handoff PlayStationHid(77) -> XInput(0): stop hits ps_rumbler(77, 0, 0)
        // before inner_rumbler(0, 1000, 2000).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(8),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                RumbleCall::PsHid(77, 0, 0),
                RumbleCall::Inner(0, 1000, 2000),
            ]
        );

        // Takeover race parity: if ps_id_for_slot(0) changes during non-zero PsHid send,
        // ps_rumbler immediately sends a follow-up (id, 0, 0) stop.
        let race_log = Arc::new(Mutex::new(Vec::new()));
        let race_ps_slot = Arc::new(AtomicU64::new(88));
        let race_ps_slot_cb = race_ps_slot.clone();
        let race_log_ps = race_log.clone();
        let race_hub = Hub::for_rumble_test(
            Box::new(|_, _, _| {}),
            Box::new(move |id, lo, hi| {
                race_log_ps.lock().unwrap().push(RumbleCall::PsHid(id, lo, hi));
                if lo != 0 || hi != 0 {
                    race_ps_slot_cb.store(u64::MAX, Ordering::Relaxed);
                }
            }),
        );
        race_hub.connected[0].store(true, Ordering::Release);
        race_hub.rumble[0].store(gen0.motors(500, 600).0, Ordering::Relaxed);
        let mut race_state = RumbleState::default();
        race_hub.rumble_step(
            &mut race_state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |slot| if slot == 0 { race_ps_slot.load(Ordering::Relaxed) } else { u64::MAX },
        );
        assert_eq!(
            *race_log.lock().unwrap(),
            vec![
                RumbleCall::PsHid(88, 500, 600),
                RumbleCall::PsHid(88, 0, 0),
            ]
        );
    }

    #[test]
    fn hub_rumble_preserves_held_title_rumble_and_avoids_idle_spam() {
        let (hub, log) = make_rumble_test_hub();
        hub.connected[0].store(true, Ordering::Release);
        let mut state = RumbleState::default();
        let gen0 = feedback::Feedback::INITIAL;
        let t0 = Instant::now();

        // Title sets held rumble (12000, 15000).
        hub.rumble[0].store(gen0.motors(12000, 15000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 12000, 15000)]
        );

        // (a) Fallback silence ticks: held title rumble survives AND does not spam 250 Hz writes.
        for ms in [4u64, 8, 12, 100] {
            hub.rumble_step(
                &mut state,
                RumbleEnv {
                    now_instant: t0 + Duration::from_millis(ms),
                    feedback: gen0,
                    usb_haptics_active: false,
                    live_disabled: false,
                    polled_fallback: feedback::Motors::default(),
                    use_sdl: false,
                },
                |_| u64::MAX,
            );
        }
        assert!(log.lock().unwrap().is_empty(), "unchanged held title rumble must not spam");

        // (b) Higher fallback peak composes via .max(), then FALLBACK_IDLE_TIMEOUT returns
        // to held title level (12000, 15000), NOT (0, 0).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(104),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(40000, 8000),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 40000, 15000)]
        );

        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(184),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 12000, 15000)]
        );

        // (c) Unrelated slot DualSense USB connect (usb_haptics_active = true) does NOT stop
        // active held title rumble on XInput(0).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(188),
                feedback: gen0,
                usb_haptics_active: true,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(state.routes[0].owner(), feedback::MotorRoute::XInput(0));

        // (d) live_disabled = true also keeps held title rumble intact.
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(192),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: true,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert!(log.lock().unwrap().is_empty());

        // Explicit title set_rumble(0, 0) stops cleanly and transitions to UsbHaptics if USB is active.
        hub.rumble[0].store(gen0.motors(0, 0).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(196),
                feedback: gen0,
                usb_haptics_active: true,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 0, 0)]
        );
        assert_eq!(state.routes[0].owner(), feedback::MotorRoute::UsbHaptics);
    }

    #[test]
    fn hub_rumble_fallback_only_stops_immediately_on_live_disabled_and_usb_active() {
        let (hub, log) = make_rumble_test_hub();
        hub.connected[0].store(true, Ordering::Release);
        let mut state = RumbleState::default();
        let gen0 = feedback::Feedback::INITIAL;
        let t0 = Instant::now();

        // Fallback-only active on XInput(0).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(32760, 49140),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 32760, 49140)]
        );

        // live_disabled = true stops on the very next tick (4 ms < 80 ms timeout).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(4),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: true,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 0, 0)]
        );

        // Restart fallback-only, then usb_haptics_active = true stops immediately (4 ms < 80 ms).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(8),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(20000, 10000),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 20000, 10000)]
        );

        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(12),
                feedback: gen0,
                usb_haptics_active: true,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 0, 0)]
        );
        assert_eq!(state.routes[0].owner(), feedback::MotorRoute::UsbHaptics);
    }

    #[test]
    fn hub_rumble_simultaneous_title_and_fallback_handoff_stops_old_before_next() {
        let (hub, log) = make_rumble_test_hub();
        hub.connected[0].store(true, Ordering::Release);
        let mut state = RumbleState::default();
        let gen0 = feedback::Feedback::INITIAL;
        let t0 = Instant::now();

        // Establish XInput(0) with title rumble.
        hub.rumble[0].store(gen0.motors(10000, 30000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 10000, 30000)]
        );

        // Simultaneous non-zero title update + non-zero fallback during XInput(0) -> PlayStationHid(99).
        hub.rumble[0].store(gen0.motors(12000, 25000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(4),
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(45000, 5000),
                use_sdl: false,
            },
            |slot| if slot == 0 { 99 } else { u64::MAX },
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                RumbleCall::Inner(0, 0, 0),
                RumbleCall::PsHid(99, 45000, 25000),
            ]
        );
    }

    #[test]
    fn hub_rumble_mute_and_mute_unmute_generation_bump_clear_held_without_replay() {
        let (hub, log) = make_rumble_test_hub();
        hub.connected[0].store(true, Ordering::Release);
        let mut state = RumbleState::default();
        let gen0 = feedback::Feedback::INITIAL;
        let gen1_muted = gen0.with_strength(0);
        let gen2_resumed = gen1_muted.with_strength(10);
        let t0 = Instant::now();

        // Active held title + fallback at gen0.
        hub.rumble[0].store(gen0.motors(15000, 20000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0,
                feedback: gen0,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(30000, 10000),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 30000, 20000)]
        );

        // Direct mute-then-unmute generation bump (0 -> 2) between worker ticks, even with
        // stale gen0 mailbox entries still present: must stop XInput(0) and NEVER replay held effects.
        hub.rumble[0].store(gen0.motors(55555, 6666).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(4),
                feedback: gen2_resumed,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: gen0.motors(44444, 33333),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 0, 0)]
        );

        // Subsequent tick at gen2_resumed remains silent (held state stayed cleared).
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(8),
                feedback: gen2_resumed,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert!(log.lock().unwrap().is_empty());

        // Fresh gen2 rumble works, then explicit mute (gen2 -> gen3) stops immediately.
        let gen3_muted = gen2_resumed.with_strength(0);
        hub.rumble[0].store(gen2_resumed.motors(7000, 8000).0, Ordering::Relaxed);
        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(12),
                feedback: gen2_resumed,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 7000, 8000)]
        );

        hub.rumble_step(
            &mut state,
            RumbleEnv {
                now_instant: t0 + Duration::from_millis(16),
                feedback: gen3_muted,
                usb_haptics_active: false,
                live_disabled: false,
                polled_fallback: feedback::Motors::default(),
                use_sdl: false,
            },
            |_| u64::MAX,
        );
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![RumbleCall::Inner(0, 0, 0)]
        );
    }
}
