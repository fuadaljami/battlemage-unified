//! The settings menu over the game: toggled with F10, driven by a pad's
//! d-pad or left stick, A and B and the shoulders, or by the keyboard's
//! arrows, Enter, Escape, Tab and the page keys (`crate::modules::gameinput`
//! gives the buttons held at each of its polls). While it is open, and
//! until everything is let go after it closes, the title is given no pad
//! or keyboard input. Drawn by `larp_gpu::overlay`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_game::settings::{Page, Target, When};
use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

use crate::modules::gameinput::mouse;

use super::{Pick, QUEUED, State, file, save, share, state};

/// Single foreground physical-down edge latch for `VK_F10` (`0x79`) shared
/// across `WM_SYSKEYDOWN`, `WM_KEYDOWN`, `WM_SYSKEYUP`, `WM_KEYUP`, and
/// polling high-bit reads (`GetAsyncKeyState(VK_F10) < 0`).
///
/// Guarantees:
/// - Exactly ONE foreground `up -> down` transition consumes an edge.
/// - Auto-repeats (`lparam & (1 << 30)`), duplicate `WM_KEYDOWN` + `WM_SYSKEYDOWN`,
///   and held poll frames never double-fire.
/// - Missed `WM_KEYUP` / `WM_SYSKEYUP` self-heals when a poll sees F10 up.
/// - Focus loss + focus regain while F10 remains physically held does NOT rearm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct F10Latch {
    physically_down: bool,
    wm_down: bool,
    pending_edge: bool,
    wait_release_on_focus: bool,
    unmatched_poll_downs: u32,
}

impl F10Latch {
    /// Records a `WM_SYSKEYDOWN` or `WM_KEYDOWN` for `VK_F10`.
    /// Returns `true` iff this message latched a new foreground `up -> down` edge.
    pub(crate) fn on_key_down(&mut self, foreground: bool, is_repeat: bool) -> bool {
        if !foreground {
            return false;
        }
        if is_repeat || self.wm_down {
            self.physically_down = true;
            self.wm_down = true;
            return false;
        }
        self.wm_down = true;
        if self.unmatched_poll_downs > 0 {
            self.unmatched_poll_downs -= 1;
            self.physically_down = true;
            return false;
        }
        if self.physically_down || self.wait_release_on_focus {
            self.physically_down = true;
            return false;
        }
        self.physically_down = true;
        self.pending_edge = true;
        true
    }

    /// Records a `WM_SYSKEYUP` or `WM_KEYUP` for `VK_F10`.
    /// Preserves any unconsumed `pending_edge` from a quick tap before the next poll,
    /// and refuses to clear `physically_down` while an unmatched poll edge is held.
    pub(crate) fn on_key_up(&mut self) {
        self.wm_down = false;
        if self.unmatched_poll_downs == 0 {
            self.physically_down = false;
            self.wait_release_on_focus = false;
        }
    }

    /// Window lost focus: if F10 is physically down, prevent rearming on focus regain
    /// until F10 is observed physically released.
    pub(crate) fn on_focus_lost(&mut self, physically_down_now: bool) {
        self.pending_edge = false;
        self.wm_down = false;
        self.unmatched_poll_downs = 0;
        if self.physically_down || physically_down_now {
            self.physically_down = true;
            self.wait_release_on_focus = true;
        } else {
            self.physically_down = false;
            self.wait_release_on_focus = false;
        }
    }

    /// Window regained focus: require a release iff F10 is physically down now;
    /// otherwise clear stale down/wait flags from focus loss.
    pub(crate) fn on_focus_gained(&mut self, physically_down_now: bool) {
        self.pending_edge = false;
        self.wm_down = false;
        self.unmatched_poll_downs = 0;
        self.physically_down = physically_down_now;
        self.wait_release_on_focus = physically_down_now;
    }

    /// Polls the latch with foreground status and physical high-bit state
    /// (`GetAsyncKeyState(0x79) < 0`). Returns `true` at most once per physical press.
    pub(crate) fn poll(&mut self, foreground: bool, physical_high_bit_down: bool) -> bool {
        if !foreground {
            self.pending_edge = false;
            self.wm_down = false;
            self.unmatched_poll_downs = 0;
            self.physically_down = physical_high_bit_down;
            self.wait_release_on_focus = physical_high_bit_down;
            return false;
        }
        if self.pending_edge {
            self.pending_edge = false;
            if !physical_high_bit_down {
                // Quick tap released before poll (or missed keyup): ready for next press.
                self.physically_down = false;
                self.wm_down = false;
                self.wait_release_on_focus = false;
            }
            return true;
        }
        if !physical_high_bit_down {
            // Physical key up: self-heals missed WM_KEYUP / WM_SYSKEYUP.
            self.physically_down = false;
            self.wm_down = false;
            self.wait_release_on_focus = false;
            return false;
        }
        if self.physically_down || self.wait_release_on_focus {
            return false;
        }
        self.physically_down = true;
        self.unmatched_poll_downs = self.unmatched_poll_downs.saturating_add(1);
        true
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

static F10_LATCH: Mutex<F10Latch> = Mutex::new(F10Latch {
    physically_down: false,
    wm_down: false,
    pending_edge: false,
    wait_release_on_focus: false,
    unmatched_poll_downs: 0,
});

pub(crate) fn on_f10_key_down(foreground: bool, is_repeat: bool) -> bool {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_key_down(foreground, is_repeat)
}

pub(crate) fn on_f10_key_up() {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_key_up();
}

pub(crate) fn on_f10_focus_lost(physically_down_now: bool) {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_focus_lost(physically_down_now);
}

pub(crate) fn on_f10_focus_gained(physically_down_now: bool) {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_focus_gained(physically_down_now);
}

pub(crate) fn poll_f10_latch(foreground: bool, physical_high_bit_down: bool) -> bool {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .poll(foreground, physical_high_bit_down)
}

pub(crate) fn reset_f10_latch() {
    F10_LATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset();
}

/// The menu's actions, as bits of what is held.
pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const CONFIRM: u32 = 0x10;
pub const BACK: u32 = 0x20;
pub const PREV_PAGE: u32 = 0x40;
pub const NEXT_PAGE: u32 = 0x80;
pub const TOGGLE: u32 = 0x100;
/// Not the menu's: F7 switches the `first_person` option, menu open or not.
pub const FIRST_PERSON: u32 = 0x200;
/// The row picked back to its default (X on a pad, Backspace / Space).
pub const RESET: u32 = 0x400;
/// Every option of the tab back to its default, asked first (Y on a pad, R).
pub const RESET_ALL: u32 = 0x800;
/// Toggle the All / Modified filter pill (`F`).
pub const FILTER: u32 = 0x1000;

/// Whether the last press came from a pad (the new look shows its buttons).
pub fn from_pad(pad: bool) {
    if let Some(s) = state().as_mut() {
        s.menu.look.pad = pad;
    }
}

const DIRECTIONS: u32 = UP | DOWN | LEFT | RIGHT;
/// A direction held repeats after this, then this often.
const REPEAT_AFTER: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(90);
/// Upper bound on post-close / post-rebind input swallowing: long enough for
/// a slow controller close chord (e.g. holding View+Menu for ~1 s so View does
/// not leak into the title and open the map), yet short enough that a genuinely
/// stuck key or button cannot permanently lock out input devices (#1254).
pub(crate) const SWALLOW_MAX: Duration = Duration::from_secs(2);

/// Tracks every digital input held when closing the F10 menu (or finishing a
/// key rebind) so held keys/buttons are swallowed until released or
/// [`SWALLOW_MAX`] elapses. Analog stick/trigger drift or unrelated inputs
/// pressed after close cannot hold input blocked (#1254).
#[derive(Clone, Debug)]
pub(crate) struct Swallow {
    actions: u32,
    pad_buttons: u32,
    vks: Vec<u8>,
    deadline: Instant,
}

impl Swallow {
    pub(crate) fn start(actions: u32, pad_buttons: u32, raw_vks: &[u8], now: Instant) -> Self {
        Self {
            actions,
            pad_buttons,
            vks: raw_vks.to_vec(),
            deadline: now + SWALLOW_MAX,
        }
    }

    fn any_held(&self, held: u32, pad_buttons: u32, raw_vks: &[u8]) -> bool {
        // Directions also come from the analog stick. Physical D-pad buttons
        // and arrow keys are already tracked by their own bits and key codes.
        (held & self.actions & !DIRECTIONS) != 0
            || (pad_buttons & self.pad_buttons) != 0
            || self.vks.iter().any(|vk| raw_vks.contains(vk))
    }

    pub(crate) fn active(&self, held: u32, pad_buttons: u32, raw_vks: &[u8], now: Instant) -> bool {
        if now >= self.deadline {
            return false;
        }
        self.any_held(held, pad_buttons, raw_vks)
    }
}

const COLUMNS: u16 = 76;
/// Options shown at once; the list scrolls past them.
const VISIBLE: usize = 14;
const LABEL_AT: u16 = 2;
const VALUE_AT: u16 = 34;
const WHEN_AT: u16 = 60;
/// Rows of the selected option's description.
const ABOUT_ROWS: usize = 2;
/// Rows of when its change takes effect.
const EFFECT_ROWS: usize = 2;

const PAGE_COUNT: usize = 3;
const TAB_PICTURE: usize = 0;
const TAB_CONTROLS: usize = 1;
const TAB_UNTESTED: usize = 2;

/// Look sensitivity multiplier presets offered in `F10 -> Controls`.
const SENS_STEPS: &[f32] = &[
    0.20, 0.35, 0.50, 0.75, 1.00, 1.25, 1.50, 2.00, 2.50, 3.00, 4.00, 5.00,
];

/// Rows of the `Controls` tab: MnK options, rebindable actions, and Reset.
#[derive(Clone, Copy, Debug)]
enum ControlRow {
    Profile,
    Enabled,
    Sensitivity,
    InvertY,
    WheelInvert,
    VehicleAutoCenter,
    KeyboardDriving,
    Bind(usize),
    ResetDefaults,
}

fn control_rows() -> Vec<ControlRow> {
    let mut rows = vec![
        ControlRow::Profile,
        ControlRow::Enabled,
        ControlRow::Sensitivity,
        ControlRow::InvertY,
        ControlRow::WheelInvert,
        ControlRow::VehicleAutoCenter,
        ControlRow::KeyboardDriving,
    ];
    for i in 0..mouse::CONTROLS.len() {
        rows.push(ControlRow::Bind(i));
    }
    rows.push(ControlRow::ResetDefaults);
    rows
}

#[derive(Clone, Debug)]
struct Rebind {
    control_idx: usize,
    /// Wait for the Enter/A press that started rebinding to be released first.
    wait_release: bool,
    /// Keys held from before capture or part of Alt+Enter until lifted.
    ignored: Vec<u8>,
    /// Standalone Alt held alone; binds on release if not combined with Enter.
    pending_alt: Option<u8>,
}

fn is_alt_vk(vk: u8) -> bool {
    matches!(vk, 0x12 | 0xA4 | 0xA5)
}

impl Rebind {
    fn new(control_idx: usize) -> Self {
        Self {
            control_idx,
            wait_release: true,
            ignored: Vec::new(),
            pending_alt: None,
        }
    }

    fn next_key(&mut self, raw_vks: &[u8]) -> Option<u8> {
        self.ignored.retain(|key| raw_vks.contains(key));
        if raw_vks.contains(&0x0D) && raw_vks.iter().copied().any(is_alt_vk) {
            // Ignore both halves of the Alt+Enter fullscreen shortcut until each lifts.
            self.pending_alt = None;
            for &vk in raw_vks {
                if (vk == 0x0D || is_alt_vk(vk)) && !self.ignored.contains(&vk) {
                    self.ignored.push(vk);
                }
            }
        }
        let is_modifier = |vk: u8| matches!(vk, 0x10..=0x12 | 0xA0..=0xA5);
        // Windows AltGr synthesizes LCtrl (0xA2) alongside RAlt (0xA5); ignore
        // the synthetic LCtrl so AltGr does not bind as Ctrl.
        let altgr_active = raw_vks.contains(&0xA2) && raw_vks.contains(&0xA5);
        let fresh = raw_vks
            .iter()
            .copied()
            .filter(|&vk| {
                vk != 0
                    && !matches!(vk, 0x78..=0x7A | 0xE5 | 0xE7)
                    && !(altgr_active && vk == 0xA2)
                    && !self.ignored.contains(&vk)
            });
        let key = fresh
            .clone()
            .find(|&vk| vk != 0x7B && !is_modifier(vk))
            .or_else(|| fresh.clone().find(|&vk| vk != 0x7B))
            .or_else(|| fresh.clone().find(|&vk| vk == 0x7B));
        if key.is_some_and(is_alt_vk) {
            self.pending_alt = key;
            return None;
        }
        if key.is_some() {
            self.pending_alt = None;
            return key;
        }
        self.pending_alt.take()
    }
}

/// Another window is in front, though pads may still report. F10 stays up
/// but cancels active rebind/repeat and suppresses held-on-return edges.
pub(crate) fn suspend() -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut().filter(|s| s.menu.open) else {
        return false;
    };
    suspend_menu(s);
    true
}

fn suspend_menu(s: &mut State) {
    s.menu.held = !0;
    s.menu.repeat = None;
    if s.menu.rebind.take().is_some() {
        mouse::set_capturing_rebind(false);
        s.menu.note = Some("Rebind cancelled.".to_owned());
        show(s);
    }
}

#[derive(Default)]
pub(super) struct Menu {
    open: bool,
    /// Configuration lifetime generation stamped by `settings::load`.
    pub(super) config_gen: u64,
    page: usize,
    /// Per page: the option the cursor is on and the first one shown.
    cursor: [usize; PAGE_COUNT],
    top: [usize; PAGE_COUNT],
    /// While a value is being chosen: its index in the option's picks
    /// (0 the default on settings pages).
    edit: Option<usize>,
    /// While waiting for the user to press a key to rebind.
    rebind: Option<Rebind>,
    /// Ignore navigation keys until the bound key is released after a rebind finishes.
    rebind_swallow: Option<Swallow>,
    /// After the import's file dialog closed: `(started, until)` — the menu and
    /// title get no input until every key has been up for `DIALOG_RELEASE`,
    /// bounded by `started + SWALLOW_MAX` so a stuck key cannot wedge input.
    dialog_release: Option<(Instant, Instant)>,
    /// What was held at the last poll.
    held: u32,
    /// Digital gamepad button bitmask from the current poll (for targeted close swallow).
    last_pad_buttons: u32,
    /// Raw keyboard virtual keys from the current poll (for targeted close swallow).
    last_vks: Vec<u8>,
    /// The direction repeating and when it repeats next.
    repeat: Option<(u32, Instant)>,
    /// Closed, and the title ignores everything held at close until released (bounded by `SWALLOW_MAX`).
    swallow: Option<Swallow>,
    /// A line for the next panel (a confirmation or refused change).
    pub(super) note: Option<String>,
    /// The menu's own file (style, console, see-through and the start
    /// options), as key and value; `None` until read.
    values: Option<std::collections::BTreeMap<String, String>>,
    /// Where the cursor is in the new look.
    pub(super) look: super::look::Place,
    /// The recommended settings for this PC, asked about (`super::recommend`):
    /// while it is there the menu shows it and it takes every press.
    pub(super) review: Option<super::recommend::Review>,
    /// The first start's question waits for the title's first poll of its input.
    pub(super) prompt_due: bool,
}

/// The menu's own file as it stands: read once, then as changed.
fn values(s: &State) -> std::collections::BTreeMap<String, String> {
    s.menu.values.clone().unwrap_or_else(|| super::menu_values(&s.path))
}

/// A value of the menu's own file.
pub(super) fn value(s: &State, key: &str) -> Option<String> {
    match &s.menu.values {
        Some(v) => v.get(key).cloned(),
        None => super::menu_values(&s.path).remove(key),
    }
}

/// A value of the menu's own file set (`None`: taken out) and the file written.
pub(super) fn set_value(s: &mut State, key: &str, to: Option<&str>) {
    let mut v = values(s);
    match to {
        Some(to) => v.insert(key.to_owned(), to.to_owned()),
        None => v.remove(key),
    };
    let text: String = v.iter().map(|(k, x)| format!("{k} = {x}\n")).collect();
    s.menu.values = Some(v);
    if let Err(e) = save(&super::menu_path(&s.path), &text) {
        larp_core::out::println!("settings       menu: menu file not written ({e})");
    }
}

/// Whether the classic panel is shown: only when the menu file explicitly asks for it.
pub(super) fn classic(s: &State) -> bool {
    value(s, "style").as_deref() == Some("classic")
}

/// The console chosen for the next start (true: Series S).
pub(super) fn series_s(s: &State) -> bool {
    match value(s, "console").as_deref() {
        Some("series-s") => true,
        Some("series-x") => false,
        _ => crate::console::current() == crate::console::Console::SeriesS,
    }
}

/// Whether the command line fixed the console.
pub(super) fn console_fixed() -> bool {
    super::CONSOLE_FROM_COMMAND_LINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The see-through choices of the new look's background, in percent.
pub(super) const SEES: [u8; 9] = [0, 10, 20, 30, 40, 50, 60, 70, 80];
/// Darner's: a fifth of the game shows through.
pub(super) const SEE_DEFAULT: u8 = 20;

/// How much of the game shows through the new look, in percent.
pub(super) fn see(s: &State) -> u8 {
    value(s, "see").and_then(|v| v.parse().ok()).filter(|v| SEES.contains(v)).unwrap_or(SEE_DEFAULT)
}

/// The see-through set to `to` and kept in the menu's file.
pub(super) fn set_see(s: &mut State, to: u8) {
    set_value(s, "see", Some(&to.to_string()));
}

/// The other console for the next start.
pub(super) fn switch_console(s: &mut State) {
    let to = !series_s(s);
    set_value(s, "console", Some(if to { "series-s" } else { "series-x" }));
    larp_core::out::println!("settings       menu: console at the next start -> {}", if to { "Series S" } else { "Series X" });
}

/// The options of a settings page (`TAB_PICTURE` or `TAB_UNTESTED`), by index.
fn on_page(s: &State, page: usize) -> Vec<usize> {
    let target = match page {
        TAB_PICTURE => Page::Picture,
        TAB_UNTESTED => Page::Untested,
        _ => return Vec::new(),
    };
    let mut list: Vec<usize> = (0..s.opts.len())
        .filter(|&i| {
            s.opts[i].def.page == target
                && !larp_game::settings::is_unused_by_title(s.opts[i].def.key)
        })
        .collect();
    // The first page ends with the export and import rows.
    if page == TAB_PICTURE {
        list.extend([EXPORT_ROW, IMPORT_ROW]);
    }
    list
}

/// The settings export and import, rows of the classic panel.
const EXPORT_ROW: usize = usize::MAX - 1;
const IMPORT_ROW: usize = usize::MAX - 2;
/// The recommended settings for this PC, reviewed before anything changes.
const RECOMMEND_ROW: usize = usize::MAX - 3;

/// Whether a row of a page is one of these and no option.
fn special(o: usize) -> bool {
    o >= RECOMMEND_ROW
}

/// Where `pick` stands in an option's picks: the default first.
pub(super) fn index(pick: Pick) -> usize {
    pick.map_or(0, |i| i + 1)
}

pub(super) fn pick(index: usize) -> Pick {
    index.checked_sub(1)
}

/// Whether the menu is shown (the map's mouse stays out of the way while it is).
pub fn is_open() -> bool {
    super::menu_open()
}

fn nearest_sens_idx(sens: f32) -> usize {
    SENS_STEPS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            ((*a - sens).abs())
                .partial_cmp(&((*b - sens).abs()))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map_or(4, |(i, _)| i)
}

/// How long every key must be up after the import's file dialog closed.
const DIALOG_RELEASE: Duration = Duration::from_millis(300);

/// One poll while the menu waits for the keys to come up after the file
/// dialog: the deadline to keep waiting for, or `None` when it is over. A key
/// down (the dialog's Enter, Esc, a click) puts the deadline off again.
fn release_step(until: Instant, now: Instant, anything: bool) -> Option<Instant> {
    if anything {
        Some(now + DIALOG_RELEASE)
    } else if now >= until {
        None
    } else {
        Some(until)
    }
}

/// Bounded variant of [`release_step`]: caps the post-dialog wait at
/// `started + SWALLOW_MAX` so a stuck key cannot wedge input indefinitely.
fn release_step_bounded(started: Instant, until: Instant, now: Instant, anything: bool) -> Option<Instant> {
    let cap = started + SWALLOW_MAX;
    if now >= cap {
        return None;
    }
    release_step(until.min(cap), now, anything).map(|next| next.min(cap))
}

/// Advances the post-close swallow state when the menu is closed.
/// Returns `(block_title, expired_while_held)` and clears `swallow` once
/// released or past [`SWALLOW_MAX`].
fn post_close_step(
    swallow: &mut Option<Swallow>,
    held: u32,
    pad_buttons: u32,
    raw_vks: &[u8],
    now: Instant,
) -> (bool, bool) {
    let Some(sw) = swallow.as_ref() else {
        return (false, false);
    };
    if sw.active(held, pad_buttons, raw_vks, now) {
        return (true, false);
    }
    let expired_while_held = sw.any_held(held, pad_buttons, raw_vks);
    *swallow = None;
    (false, expired_while_held)
}

/// The menu's share of a poll of the input: `held` menu actions, `pad_buttons`
/// (OR of digital button bitmasks across connected pads, excluding analog
/// stick/trigger drift), and `raw_vks` (currently held keyboard virtual keys).
/// Returns true if the title is to get no input from this poll.
pub fn input_with_state(held: u32, pad_buttons: u32, raw_vks: &[u8]) -> bool {
    input_with_f10_edge(held, pad_buttons, raw_vks, false)
}

/// Like [`input_with_state`], plus a pre-latched foreground `VK_F10` rising edge
/// from [`F10Latch`].
pub(crate) fn input_with_f10_edge(
    held: u32,
    pad_buttons: u32,
    raw_vks: &[u8],
    f10_toggle_edge: bool,
) -> bool {
    let mut guard = state();
    let Some(s) = guard.as_mut() else {
        return false;
    };
    let now = Instant::now();
    s.menu.last_pad_buttons = pad_buttons;
    s.menu.last_vks.clear();
    s.menu.last_vks.extend_from_slice(raw_vks);
    // The settings import's file dialog ran on a thread of its own: take its
    // result, and give the title and the menu nothing while it is open.
    if let Some(result) = share::take_picked() {
        let note = share::finish_pick(s, result);
        s.menu.note = Some(note);
        s.menu.held = held;
        s.menu.dialog_release = Some((now, now + DIALOG_RELEASE));
        if s.menu.open {
            show(s);
        }
        return true;
    }
    if share::picking() {
        s.menu.held = held;
        return true;
    }
    if let Some((started, until)) = s.menu.dialog_release {
        let dialog_held = held != 0 || pad_buttons != 0 || !raw_vks.is_empty();
        s.menu.dialog_release = release_step_bounded(started, until, now, dialog_held).map(|next| (started, next));
        // The wait can end by the cap with a key still down: remember it as
        // held, so the next poll does not take it for a fresh press.
        s.menu.held = held;
        return true;
    }
    // While listening for a keybind press, capture the next keyboard key.
    if s.menu.open
        && s.menu.rebind.is_some()
    {
        let rb = s.menu.rebind.as_mut().unwrap();
        if rb.wait_release {
            let _ = mouse::take_rebind_mouse_vk();
            if (held & CONFIRM) == 0 && raw_vks.is_empty() {
                rb.wait_release = false;
                rb.ignored.extend_from_slice(raw_vks);
            }
            s.menu.held = held;
            return true;
        }
        let key_vk = mouse::take_rebind_mouse_vk().or_else(|| rb.next_key(raw_vks));
        let control_idx = rb.control_idx;
        if let Some(vk) = key_vk {
            s.menu.rebind = None;
            mouse::set_capturing_rebind(false);
            s.menu.rebind_swallow = Some(Swallow::start(held, pad_buttons, raw_vks, now));
            s.menu.held = held;
            let meta = mouse::CONTROLS[control_idx];
            if vk == 0x1B {
                s.menu.note = Some("Rebind cancelled.".to_owned());
            } else if vk == 0x7B {
                s.menu.note = Some(
                    "F12 is reserved for toggling mouse capture and cannot be bound.".to_owned(),
                );
            } else if vk == 0x2E {
                match mouse::clear_control(meta.key) {
                    Ok(path) => {
                        s.menu.note = Some(format!(
                            "Cleared {} (saved to {}).",
                            meta.label,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        s.menu.note = Some(format!("Cleared {} (save failed: {e}).", meta.label));
                    }
                }
            } else {
                match mouse::rebind_control(meta.key, vk) {
                    Ok((name, path)) => {
                        let conflicts = mouse::conflicting_controls(meta.key, &name);
                        let shown = mouse::shown_key(&name);
                        larp_core::out::println!(
                            "controls       rebound {} -> {} (written to {})",
                            meta.key,
                            name,
                            path.display()
                        );
                        s.menu.note = Some(if let Some(other) = conflicts.first() {
                            format!("Bound to {shown} (also used by {other}).")
                        } else {
                            format!("Bound to {shown}.")
                        });
                    }
                    Err(e) => {
                        s.menu.note = Some(format!(
                            "Bound {} live, but could not save controls.ini ({e}).",
                            meta.label
                        ));
                    }
                }
            }
            show(s);
        }
        return true;
    }

    if s.menu.open
        && let Some(ref sw) = s.menu.rebind_swallow
    {
        if !sw.active(held, pad_buttons, raw_vks, now) {
            s.menu.rebind_swallow = None;
            s.menu.held = held;
        } else {
            s.menu.held = held;
            return true;
        }
    }

    // The first start's question (`super::recommend::offer`): shown once the
    // title polls its input, what is held now not taken as a press.
    if s.menu.prompt_due && !s.menu.open {
        s.menu.prompt_due = false;
        if super::recommend::open(s, true) {
            s.menu.open = true;
            super::set_menu_open(true);
            #[cfg(windows)]
            mouse::on_settings_opened();
            s.menu.swallow = None;
            s.menu.look.hover = None;
            mouse::clear_menu_events();
            s.menu.held = held;
            show(s);
            return true;
        }
    }

    let mut pressed = held & !s.menu.held;
    if f10_toggle_edge {
        pressed |= TOGGLE;
    }
    s.menu.held = held;
    if pressed & FIRST_PERSON != 0
        && let Some(o) = s.opts.iter().position(|o| o.def.target == Target::FirstPerson)
    {
        // Its choices are off, on.
        change(s, o, Some(usize::from(!crate::firstperson::on())));
        if s.menu.open {
            show(s);
        }
    }
    if pressed & TOGGLE != 0 {
        if s.menu.open {
            close(s);
        } else {
            s.menu.open = true;
            super::set_menu_open(true);
            #[cfg(windows)]
            mouse::on_settings_opened();
            s.menu.swallow = None;
            s.menu.look.hover = None;
            mouse::clear_menu_events();
            show(s);
        }
        return true;
    }
    if !s.menu.open {
        let snapshot = s.menu.swallow.as_ref().map(|sw| (sw.actions, sw.pad_buttons));
        let (block, expired_while_held) = post_close_step(&mut s.menu.swallow, held, pad_buttons, raw_vks, now);
        if expired_while_held && let Some((actions, sw_pad)) = snapshot {
            tracing::warn!(
                actions = held & actions,
                pad_buttons = pad_buttons & sw_pad,
                "settings menu: post-close input swallow expired after {} ms with closing input still held",
                SWALLOW_MAX.as_millis()
            );
        }
        return block;
    }
    let mut act = pressed;
    act |= advance_direction_repeat(&mut s.menu.repeat, pressed, held, now);
    let mut dirty = false;
    if act != 0 {
        s.menu.look.hover = None;
        act_on(s, act);
        dirty = true;
    }
    let mouse_events = mouse::take_menu_events();
    if s.menu.open
        && !classic(s)
        && s.menu.review.is_none()
        && !mouse_events.is_empty()
        && super::look::handle_mouse(s, &mouse_events)
    {
        dirty = true;
    }
    if dirty && s.menu.open {
        show(s);
    }
    true
}

/// Advances directional hold-to-repeat state.
///
/// When a diagonal (`UP | RIGHT`, etc.) is partially released, repeat narrows
/// to ONLY the still-held diagonal component(s) rather than stopping or
/// repeating the released axis.
fn advance_direction_repeat(
    repeat: &mut Option<(u32, Instant)>,
    pressed: u32,
    held: u32,
    now: Instant,
) -> u32 {
    let held_dirs = held & DIRECTIONS;
    let pressed_dirs = pressed & DIRECTIONS;
    if pressed_dirs != 0 {
        *repeat = Some((pressed_dirs, now + REPEAT_AFTER));
        return 0;
    }
    let Some((dir, at)) = *repeat else {
        return 0;
    };
    let still_held = dir & held_dirs;
    if still_held == 0 {
        if held_dirs != 0 {
            *repeat = Some((held_dirs, now + REPEAT_AFTER));
        } else {
            *repeat = None;
        }
        return 0;
    }
    if still_held != dir {
        *repeat = Some((still_held, at));
    }
    if now >= at {
        *repeat = Some((still_held, now + REPEAT_EVERY));
        still_held
    } else {
        0
    }
}

pub(super) fn close(s: &mut State) {
    s.menu.open = false;
    s.menu.review = None;
    s.menu.look.choosing = None;
    s.menu.look.hover = None;
    mouse::clear_menu_events();
    super::set_menu_open(false);
    s.menu.edit = None;
    s.menu.rebind = None;
    s.menu.rebind_swallow = None;
    s.menu.dialog_release = None;
    mouse::set_capturing_rebind(false);
    s.menu.repeat = None;
    s.menu.note = None;
    s.menu.swallow = Some(Swallow::start(
        s.menu.held,
        s.menu.last_pad_buttons,
        &s.menu.last_vks,
        Instant::now(),
    ));
    overlay::hide();
}

fn keep_cursor_in_view(s: &mut State) {
    let page = s.menu.page;
    let at = s.menu.cursor[page];
    let top = &mut s.menu.top[page];
    if at < *top {
        *top = at;
    } else if at >= *top + VISIBLE {
        *top = at + 1 - VISIBLE;
    }
}

fn act_on(s: &mut State, act: u32) {
    if s.menu.review.is_some() {
        super::recommend::act_on(s, act);
        return;
    }
    if !classic(s) {
        super::look::act_on(s, act);
        return;
    }
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        act_on_controls(s, act);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let Some(&o) = list.get(at) else { return };
    s.menu.note = None;
    if o == EXPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::export(s));
        return;
    }
    if o == IMPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::start_import(s));
        return;
    }
    if o == RECOMMEND_ROW && act & CONFIRM != 0 {
        super::recommend::open(s, false);
        return;
    }
    if let Some(e) = s.menu.edit.filter(|_| !special(o)) {
        let n = s.opts[o].def.choices.len() + 1;
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            change(s, o, pick(e));
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }
    if act & UP != 0 {
        s.menu.cursor[page] = (at + list.len() - 1) % list.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[page] = (at + 1) % list.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 && !special(o) {
        match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
            Some(var) => {
                s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
            }
            None => s.menu.edit = Some(index(s.opts[o].wanted)),
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

fn control_choice_count(row: ControlRow) -> usize {
    match row {
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert
        | ControlRow::KeyboardDriving
        | ControlRow::ResetDefaults => 2,
        ControlRow::VehicleAutoCenter | ControlRow::Profile => 3,
        ControlRow::Sensitivity => SENS_STEPS.len(),
        ControlRow::Bind(_) => 0,
    }
}

fn control_current_edit_idx(row: ControlRow) -> usize {
    match row {
        ControlRow::Profile => mouse::Profile::ALL
            .iter()
            .position(|&p| p == mouse::profile())
            .unwrap_or(0),
        ControlRow::Enabled => usize::from(mouse::live_enabled()),
        ControlRow::Sensitivity => nearest_sens_idx(mouse::look_sensitivity()),
        ControlRow::InvertY => usize::from(mouse::look_invert_y()),
        ControlRow::WheelInvert => usize::from(mouse::wheel_invert()),
        ControlRow::VehicleAutoCenter => match mouse::vehicle_auto_center_mode() {
            mouse::AutoCenterMode::Off => 0,
            mouse::AutoCenterMode::Auto => 1,
            mouse::AutoCenterMode::On => 2,
        },
        ControlRow::KeyboardDriving => usize::from(mouse::keyboard_driving_wanted()),
        ControlRow::ResetDefaults => 0,
        ControlRow::Bind(_) => 0,
    }
}

fn control_edit_choice_text(row: ControlRow, idx: usize) -> String {
    match row {
        ControlRow::Profile => mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)]
            .label()
            .to_owned(),
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert => {
            if idx == 0 {
                "off".to_owned()
            } else {
                "on".to_owned()
            }
        }
        ControlRow::KeyboardDriving => larp_core::i18n::text(if idx == 0 {
            "menu.choice.off"
        } else {
            "menu.choice.on"
        })
        .to_owned(),
        ControlRow::VehicleAutoCenter => match idx {
            0 => "off".to_owned(),
            1 => "auto (1.5s)".to_owned(),
            _ => "on".to_owned(),
        },
        ControlRow::Sensitivity => format!("{:.2}", SENS_STEPS[idx.min(SENS_STEPS.len() - 1)]),
        ControlRow::ResetDefaults => match idx {
            1 => "Classic PC".to_owned(),
            _ => "cancel".to_owned(),
        },
        ControlRow::Bind(_) => String::new(),
    }
}

fn apply_control_edit(s: &mut State, row: ControlRow, idx: usize) {
    let res = match row {
        ControlRow::Profile => {
            let p = mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)];
            if p == mouse::profile() {
                return;
            }
            mouse::set_profile(p).map(|path| {
                format!(
                    "Controls profile -> {} ({}){}",
                    p.label(),
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    if p == mouse::Profile::Custom {
                        ": bindings kept."
                    } else {
                        ": all bindings replaced."
                    }
                )
            })
        }
        ControlRow::Enabled => {
            let on = idx != 0;
            mouse::set_live_enabled(on).map(|p| {
                format!(
                    "Mouse & keyboard -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::Sensitivity => {
            let sens = SENS_STEPS[idx.min(SENS_STEPS.len() - 1)];
            mouse::set_sensitivity(sens).map(|p| {
                format!(
                    "Mouse sensitivity -> {sens:.2} ({})",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::InvertY => {
            let on = idx != 0;
            mouse::set_invert_y(on).map(|p| {
                format!(
                    "Invert mouse Y -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::WheelInvert => {
            let on = idx != 0;
            mouse::set_wheel_invert(on).map(|p| {
                format!(
                    "Invert wheel scroll -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::VehicleAutoCenter => {
            let mode = match idx {
                0 => mouse::AutoCenterMode::Off,
                1 => mouse::AutoCenterMode::Auto,
                _ => mouse::AutoCenterMode::On,
            };
            mouse::set_vehicle_auto_center_mode(mode).map(|p| {
                format!(
                    "Vehicle auto-center -> {} ({})",
                    mode.as_str(),
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::KeyboardDriving => {
            let on = idx != 0;
            mouse::set_keyboard_driving(on).map(|p| {
                let value = larp_core::i18n::text(if on { "menu.choice.on" } else { "menu.choice.off" });
                let file = p.file_name().unwrap_or_default().to_string_lossy();
                larp_core::i18n::format(
                    "controls.saved.keyboard_driving",
                    &[&value, &file],
                )
            })
        }
        ControlRow::ResetDefaults => match idx {
            1 => mouse::reset_defaults().map(|p| {
                format!(
                    "Reset all controls to Classic PC defaults ({}).",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            }),
            _ => return,
        },
        ControlRow::Bind(_) => return,
    };
    match res {
        Ok(msg) => {
            larp_core::out::println!("controls       menu: {msg}");
            s.menu.note = Some(msg);
        }
        Err(e) => {
            s.menu.note = Some(format!(
                "Applied live, but failed to save controls.ini ({e})."
            ));
        }
    }
}

/// Changes keyboard driving from either menu style. It applies at once.
pub(super) fn set_keyboard_driving(s: &mut State, on: bool) {
    apply_control_edit(s, ControlRow::KeyboardDriving, usize::from(on));
}

/// Begins live keyboard/mouse capture for `mouse::CONTROLS[control_idx]`.
pub(super) fn start_rebind(s: &mut State, control_idx: usize) {
    if control_idx >= mouse::CONTROLS.len() {
        return;
    }
    mouse::set_capturing_rebind(true);
    s.menu.look.hover = None;
    s.menu.rebind = Some(Rebind::new(control_idx));
    s.menu.note = Some("Press any key or mouse button (Esc cancel, Del unbind).".to_owned());
}

/// Returns the active keybind index being captured, if any.
pub(super) fn rebind_active_control(s: &State) -> Option<usize> {
    s.menu.rebind.as_ref().map(|rb| rb.control_idx)
}

/// Cancels any active keybind capture cleanly.
#[cfg(test)]
pub(super) fn cancel_rebind(s: &mut State) {
    s.menu.rebind = None;
    s.menu.note = None;
    mouse::set_capturing_rebind(false);
}

/// Resets all keyboard/mouse bindings back to Classic PC defaults immediately.
pub(super) fn reset_all_controls(s: &mut State) {
    match mouse::reset_defaults() {
        Ok(p) => {
            larp_core::out::println!("controls       menu: reset all defaults ({})", p.display());
            s.menu.note = Some("All keybinds reset to defaults.".to_owned());
        }
        Err(e) => {
            s.menu.note = Some(format!("Reset live, but could not save controls.ini ({e})."));
        }
    }
}

/// Resets one keyboard/mouse binding back to its default immediately.
pub(super) fn reset_single_control(s: &mut State, control_idx: usize) {
    let Some(meta) = mouse::CONTROLS.get(control_idx) else {
        return;
    };
    match mouse::reset_control(meta.key) {
        Ok((name, _)) => {
            s.menu.note = Some(format!("Reset {} to {name}.", meta.label));
        }
        Err(e) => {
            s.menu.note = Some(format!("Could not reset {} ({e}).", meta.label));
        }
    }
}

fn act_on_controls(s: &mut State, act: u32) {
    let rows = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(rows.len().saturating_sub(1));
    let Some(&cur) = rows.get(at) else { return };
    s.menu.note = None;

    if let Some(e) = s.menu.edit {
        let n = control_choice_count(cur);
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            apply_control_edit(s, cur, e);
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }

    if act & UP != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + rows.len() - 1) % rows.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + 1) % rows.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 {
        match cur {
            ControlRow::Enabled if mouse::controls_mode() == mouse::ControlsMode::Pad => {
                s.menu.note = Some(
                    "Fixed by LARP_CONTROLS=pad in the environment: not changed here.".to_owned(),
                );
            }
            ControlRow::Bind(control_idx) => {
                mouse::set_capturing_rebind(true);
                s.menu.rebind = Some(Rebind::new(control_idx));
                s.menu.note = Some(
                    "Press any keyboard key or Mouse3/4/5 (Esc cancels, Del clears).".to_owned(),
                );
            }
            _ => {
                s.menu.edit = Some(control_current_edit_idx(cur));
            }
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

/// The file's value of option `o` becomes `to`: written to the file at
/// once, and given to the title at once or at the next start.
pub(super) fn change(s: &mut State, o: usize, to: Pick) {
    let opt = &mut s.opts[o];
    if opt.wanted == to {
        return;
    }
    let (was, def) = (opt.text(opt.wanted), opt.def);
    opt.wanted = to;
    let text = to.map_or("default", |i| def.choices[i].text);
    s.file.set(def.key, text, def.page);
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => format!("not written to {} ({e})", s.path.display()),
    };
    let opt = &mut s.opts[o];
    let when = match opt.when(s.live) {
        When::Now if def.key == super::SYNC_INTERVAL_KEY => {
            opt.running = to;
            super::apply_host_sync_interval(opt.written());
            "at once, by the layer".to_owned()
        }
        w @ (When::Now | When::Reset) if !def.target.in_block() => {
            opt.running = to;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now {
                "at once, by the layer"
            } else {
                "at the title's frame reset, which the layer asks for"
            }
            .to_owned()
        }
        w @ (When::Now | When::Reset) => {
            opt.queued = Some(to);
            if w == When::Reset {
                super::picked_reset();
            }
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now {
                "at once"
            } else {
                "at once, by the title's frame reset"
            }
            .to_owned()
        }
        When::Start(why) => format!("at the next start ({why})"),
    };
    larp_core::out::println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        opt.text(to)
    );
    if def.target == larp_game::settings::Target::TextureDetail && s.live {
        if let Some(u) = s.opts.iter_mut().find(|u| u.def.key == "texture_upgrades_a_frame")
            && u.written().is_none()
        {
            u.queued = Some(None);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    if def.target == larp_game::settings::Target::UnlockBrokenSettings && s.live {
        // Reapply the five saved picks without changing any file entries.
        for row in &mut s.opts {
            if super::visual_limit(row.def.key, 0.0).is_some() {
                row.queued = Some(row.wanted);
            }
        }
        QUEUED.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Words / characters of `text` in lines of at most `width` display columns.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut col = 0usize;
    let mut is_first_word = true;
    for word in text.split_whitespace() {
        let word_w = larp_core::i18n::display_width(word);
        let need_space = usize::from(!is_first_word && col > 0);
        if col > 0 && col + need_space + word_w <= width {
            let line = lines.last_mut().expect("one line at least");
            if need_space > 0 {
                line.push(' ');
                col += 1;
            }
            line.push_str(word);
            col += word_w;
        } else if word_w <= width {
            if col > 0 {
                lines.push(String::new());
            }
            let line = lines.last_mut().expect("one line at least");
            line.push_str(word);
            col = word_w;
        } else {
            // Long CJK run or unspaced token: break on char boundaries by display width.
            if col > 0 && need_space > 0 {
                let first_cw = word.chars().next().map_or(1, larp_core::i18n::char_width);
                if col + 1 + first_cw <= width {
                    lines.last_mut().expect("one line at least").push(' ');
                    col += 1;
                } else {
                    lines.push(String::new());
                    col = 0;
                }
            }
            for ch in word.chars() {
                let cw = larp_core::i18n::char_width(ch);
                if col > 0 && col + cw > width {
                    lines.push(String::new());
                    col = 0;
                }
                lines.last_mut().expect("one line at least").push(ch);
                col += cw;
            }
        }
        is_first_word = false;
    }
    lines
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span {
        column,
        text: text.into(),
        tone,
    }
}

fn row(band: Band, spans: Vec<Span>) -> Row {
    Row { band, spans }
}

fn rule() -> Row {
    row(Band::Rule, Vec::new())
}

fn when_text(when: When) -> (&'static str, Tone) {
    match when {
        When::Now => (larp_core::i18n::text("menu.when.now"), Tone::Now),
        When::Reset => (larp_core::i18n::text("menu.when.reset"), Tone::Now),
        When::Start(_) => (larp_core::i18n::text("menu.when.start"), Tone::Later),
    }
}

pub(super) fn setting_label(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.label", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.label)
}

pub(super) fn setting_about(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.about", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.about)
}

/// The tabs' names, as message keys. The Controls tab shares its name with
/// the new look's (`look.tab.controls`), which every locale translates.
const PAGE_NAMES: [&str; 3] = [
    "menu.page.picture",
    "look.tab.controls",
    "menu.page.untested",
];

fn title_row(page: usize) -> Row {
    let mut title = vec![span(1, larp_core::i18n::text("menu.title"), Tone::Heading)];
    let page_names = PAGE_NAMES.map(larp_core::i18n::text);
    let tabs_width: u16 = page_names
        .iter()
        .map(|name| larp_core::i18n::display_width(name) as u16 + 4)
        .sum();
    let mut column = (COLUMNS - 2).saturating_sub(tabs_width);
    for (i, name) in page_names.iter().enumerate() {
        let tone = if i == page { Tone::Value } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let width = larp_core::i18n::display_width(&text) as u16 + 2;
        title.push(span(column, text, tone));
        column += width;
    }
    row(Band::Title, title)
}

fn control_row_info(item: ControlRow) -> (&'static str, String, &'static str, &'static str) {
    let on_off = |v: bool| if v { "on".to_owned() } else { "off".to_owned() };
    match item {
        ControlRow::Profile => (
            "Controls profile",
            mouse::profile().label().to_owned(),
            "preset",
            "Classic PC is the default. Shift runs, Ctrl crouches, and middle click switches panels while Tab is held. Picking a preset replaces every binding.",
        ),
        ControlRow::Enabled => (
            "Mouse & keyboard",
            on_off(mouse::live_enabled()),
            if mouse::controls_mode() == mouse::ControlsMode::Pad {
                "env"
            } else {
                "now"
            },
            "Enable PC mouse & keyboard input (controllers still work; LARP_CONTROLS=pad locks off).",
        ),
        ControlRow::Sensitivity => (
            "Mouse sensitivity",
            format!("{:.2}", mouse::look_sensitivity()),
            "now",
            "Mouse look speed multiplier (works for both stick and direct camera; [ and ] adjust live).",
        ),
        ControlRow::InvertY => (
            "Invert mouse Y",
            on_off(mouse::look_invert_y()),
            "now",
            "Invert vertical mouse camera look.",
        ),
        ControlRow::WheelInvert => (
            "Invert wheel scroll",
            on_off(mouse::wheel_invert()),
            "now",
            "Reverse scroll wheel direction for weapon/radio cycling.",
        ),
        ControlRow::VehicleAutoCenter => (
            "Vehicle auto-center",
            match mouse::vehicle_auto_center_mode() {
                mouse::AutoCenterMode::Off => "off".to_owned(),
                mouse::AutoCenterMode::Auto => "auto (1.5s)".to_owned(),
                mouse::AutoCenterMode::On => "on".to_owned(),
            },
            if crate::vehicle::auto_center_hook_active() {
                "now"
            } else {
                "restart"
            },
            "Vehicle camera auto-center: on (stock), auto (1.5s mouse hold), or off (F8 cycles live when hooked).",
        ),
        ControlRow::KeyboardDriving => (
            larp_core::i18n::text("controls.keyboard_driving.label"),
            larp_core::i18n::text(if mouse::keyboard_driving_wanted() { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
            // (Never "restart": it applies at once, or this build of the title does not have it.)
            "now",
            larp_core::i18n::text("controls.about.keyboard_driving"),
        ),
        ControlRow::Bind(i) => {
            let m = mouse::CONTROLS[i];
            (m.label, mouse::format_binding(m.key), "rebind", m.about)
        }
        ControlRow::ResetDefaults => (
            "Reset / Preset",
            "choose...".to_owned(),
            "action",
            "Reset to the Classic PC layout and default mouse settings.",
        ),
    }
}

fn show_controls(s: &State) {
    let list = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(list.len().saturating_sub(1));
    let top = s.menu.top[TAB_CONTROLS];
    let mut rows = Vec::new();
    rows.push(title_row(TAB_CONTROLS));
    rows.push(row(
        Band::Plain,
        vec![
            span(
                1,
                "Live Mouse & Keyboard settings (saved to controls.ini).",
                Tone::Dim,
            ),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());

    for slot in 0..VISIBLE {
        let Some(&item) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        let (label, value, tag, _) = control_row_info(item);
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, label, label_tone)];
        let tag_tone = match tag {
            "env" => Tone::Fixed,
            "restart" => Tone::Later,
            _ => Tone::Now,
        };
        if selected && s.menu.rebind.is_some() {
            spans.push(span(VALUE_AT, "[ Press key... ]", Tone::Later));
            spans.push(span(WHEN_AT, "listening", Tone::Later));
        } else if selected && let Some(e) = s.menu.edit {
            spans.push(span(
                VALUE_AT,
                format!("< {} >", control_edit_choice_text(item, e)),
                Tone::Value,
            ));
            spans.push(span(WHEN_AT, tag, tag_tone));
        } else {
            spans.push(span(VALUE_AT, value, Tone::Value));
            spans.push(span(WHEN_AT, tag, tag_tone));
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }

    rows.push(rule());
    let selected_about = list
        .get(at)
        .map(|&item| control_row_info(item).3)
        .unwrap_or("");
    let mut about = wrap(selected_about, (COLUMNS - 2) as usize);
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }

    let effect_text = if s.menu.rebind.is_some() {
        "Press any keyboard key or Mouse3/4/5 to bind. Esc cancels; Delete clears the binding.".to_owned()
    } else if let Some(ControlRow::Bind(i)) = list.get(at).copied() {
        format!(
            "Default: {}. Applies immediately and updates controls.ini (keycap prompts update on restart).",
            mouse::CONTROLS[i].default_text
        )
    } else {
        "Applies immediately and updates controls.ini. Hotkeys while captured: [ / ] adjust sensitivity."
            .to_owned()
    };
    let mut effect = wrap(&effect_text, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(
            Band::Plain,
            vec![span(
                1,
                line,
                if s.menu.rebind.is_some() {
                    Tone::Later
                } else {
                    Tone::Now
                },
            )],
        ));
    }

    let max_status = (COLUMNS - 2) as usize;
    let mut status = s
        .menu
        .note
        .clone()
        .unwrap_or_else(|| format!("File: {}", mouse::controls_path().display()));
    if status.len() > max_status {
        let keep = max_status.saturating_sub(3);
        let tail: String = status
            .chars()
            .rev()
            .take(keep)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        status = format!("...{tail}");
    }
    rows.push(row(Band::Plain, vec![span(1, status, Tone::Later)]));
    rows.push(rule());
    let hints = if s.menu.rebind.is_some() {
        "Press new key/Mouse3-5   Esc cancel   Delete clear"
    } else if s.menu.edit.is_some() {
        "Left/Right choose   A/Enter set   B/Esc cancel"
    } else {
        "Up/Down move  Left/Right tab  Enter edit/rebind  Esc close  F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// The menu as it stands, shown from the next present: the new look, or
/// the classic panel if it is chosen or the new look cannot be painted.
fn show(s: &mut State) {
    if s.menu.review.is_some() {
        super::recommend::show(s);
        return;
    }
    if !classic(s) && super::look::show(s) {
        return;
    }
    show_classic(s);
}

/// The classic panel for the menu as it stands.
fn show_classic(s: &State) {
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        show_controls(s);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let top = s.menu.top[page];
    let mut rows = Vec::new();
    rows.push(title_row(page));
    let about_page = match page {
        TAB_PICTURE => larp_core::i18n::text("menu.page_about.picture"),
        _ => larp_core::i18n::text("menu.page_about.untested"),
    };
    rows.push(row(
        Band::Plain,
        vec![
            span(1, about_page, Tone::Dim),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let Some(&o) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        if special(o) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let (label, value, when) = match o {
                EXPORT_ROW => ("look.share.export.label", "look.share.export.value", "menu.when.now"),
                RECOMMEND_ROW => ("recommend.row.label", "recommend.row.value", "menu.when.now"),
                _ => ("look.share.import.label", "look.share.import.value", "menu.when.now"),
            };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, larp_core::i18n::text(label), tone),
                    span(VALUE_AT, larp_core::i18n::text(value), Tone::Value),
                    span(WHEN_AT, larp_core::i18n::text(when), Tone::Now),
                ],
            ));
            continue;
        }
        let opt = &s.opts[o];
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, setting_label(opt.def), label_tone)];
        match (&opt.env, s.menu.edit.filter(|_| selected)) {
            (Some((text, _)), _) => {
                spans.push(span(VALUE_AT, text.clone(), Tone::Fixed));
                spans.push(span(
                    WHEN_AT,
                    larp_core::i18n::text("menu.when.env"),
                    Tone::Fixed,
                ));
            }
            (None, Some(e)) => {
                spans.push(span(
                    VALUE_AT,
                    format!("< {} >", opt.display_text(pick(e))),
                    Tone::Value,
                ));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
            (None, None) => {
                spans.push(span(VALUE_AT, opt.display_text(opt.wanted), Tone::Value));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
        }
        // A value longer than its column: the when-column gives way to it.
        if spans.iter().any(|sp| sp.column == VALUE_AT && larp_core::i18n::display_width(&sp.text) as u16 >= WHEN_AT - VALUE_AT) {
            spans.retain(|sp| sp.column != WHEN_AT);
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }
    rows.push(rule());
    let special_row = list.get(at).copied().filter(|&o| special(o));
    let selected = list.get(at).filter(|&&o| !special(o)).map(|&o| &s.opts[o]);
    let mut about = match (selected, special_row) {
        (Some(o), _) => wrap(setting_about(o.def), (COLUMNS - 2) as usize),
        (None, Some(EXPORT_ROW)) => wrap(&larp_core::i18n::format("look.share.export.about", &[&share::FILE_NAME]), (COLUMNS - 2) as usize),
        (None, Some(RECOMMEND_ROW)) => wrap(larp_core::i18n::text("recommend.row.about"), (COLUMNS - 2) as usize),
        (None, Some(_)) => wrap(larp_core::i18n::text("look.share.import.about"), (COLUMNS - 2) as usize),
        (None, None) => Vec::new(),
    };
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone, state_line) = match selected {
        Some(o) => match (&o.env, o.def.env) {
            (Some((text, _)), Some(var)) => (
                larp_core::i18n::format("menu.effect.env", &[&var, text]),
                Tone::Fixed,
                String::new(),
            ),
            _ => {
                let when = o.when(s.live);
                let tone = if matches!(when, When::Now | When::Reset) {
                    Tone::Now
                } else {
                    Tone::Later
                };
                let running = if o.wanted != o.running && !matches!(when, When::Now | When::Reset) {
                    larp_core::i18n::format("menu.status.this_run", &[&o.display_text(o.running)])
                } else {
                    super::ours_status(o.def.target)
                };
                (file::when_localized(when), tone, running)
            }
        },
        None => (String::new(), Tone::Dim, String::new()),
    };
    let mut effect = wrap(&effect, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, effect_tone)]));
    }
    let line = s.menu.note.clone().unwrap_or(state_line);
    rows.push(row(Band::Plain, vec![span(1, line, Tone::Later)]));
    if s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block()) {
        let last = rows.len() - 1;
        rows[last] = row(
            Band::Plain,
            vec![span(
                1,
                larp_core::i18n::text("menu.status.no_hooks"),
                Tone::Fixed,
            )],
        );
    }
    rows.push(rule());
    let hints = if s.menu.edit.is_some() {
        larp_core::i18n::text("menu.hints.edit")
    } else {
        larp_core::i18n::text("menu.hints.browse")
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

#[cfg(test)]
mod page_name_tests {
    use super::PAGE_NAMES;

    #[test]
    fn every_tab_name_is_a_message_the_locales_have() {
        for key in PAGE_NAMES {
            assert!(
                larp_core::i18n::lookup(key).is_some(),
                "{key} is in no locale"
            );
        }
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[test]
    fn keys_still_down_after_the_dialog_keep_the_menu_waiting() {
        let t0 = Instant::now();
        let until = t0 + DIALOG_RELEASE;
        // Enter still down: the wait starts over from now.
        let later = t0 + DIALOG_RELEASE * 2;
        assert_eq!(release_step(until, later, true), Some(later + DIALOG_RELEASE));
        // Nothing down but the time is not up (focus may not be back yet).
        assert_eq!(release_step(until, t0 + Duration::from_millis(10), false), Some(until));
        // Up for the whole time: over.
        assert_eq!(release_step(until, until, false), None);
        // Bounded variant stops extending once SWALLOW_MAX elapses even if a key stays stuck.
        assert_eq!(
            release_step_bounded(t0, until, t0 + SWALLOW_MAX - Duration::from_millis(50), true),
            Some(t0 + SWALLOW_MAX)
        );
        assert_eq!(release_step_bounded(t0, until, t0 + SWALLOW_MAX, true), None);
    }
}

#[cfg(test)]
mod swallow_tests {
    use super::*;

    #[test]
    fn post_close_step_clears_swallow_on_release_and_reports_expiry_when_stuck() {
        let t0 = Instant::now();
        let mut sw = Some(Swallow::start(TOGGLE, 0x3, &[0x79], t0));
        // Held immediately after close: blocks title and keeps swallow armed.
        assert_eq!(post_close_step(&mut sw, TOGGLE, 0x3, &[0x79], t0 + Duration::from_millis(50)), (true, false));
        assert!(sw.is_some());
        // Released cleanly: unblocks title, clears swallow, no expiry warning.
        assert_eq!(post_close_step(&mut sw, 0, 0, &[], t0 + Duration::from_millis(80)), (false, false));
        assert!(sw.is_none());
        // Subsequent polls with no swallow stay unblocked.
        assert_eq!(post_close_step(&mut sw, 0, 0, &[b'W'], t0 + Duration::from_millis(100)), (false, false));

        // Stuck key hitting SWALLOW_MAX: unblocks title, clears swallow, signals expiry.
        let mut stuck = Some(Swallow::start(TOGGLE, 0, &[0x79], t0));
        assert_eq!(post_close_step(&mut stuck, TOGGLE, 0, &[0x79], t0 + SWALLOW_MAX), (false, true));
        assert!(stuck.is_none());
    }

    #[test]
    fn closing_swallow_ignores_unrelated_keys_and_analog_drift() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(20);
        // Closed via Esc (0x1B) or gamepad B (bit 0x8):
        let sw = Swallow::start(BACK, 0x8, &[0x1B], t0);
        assert!(sw.active(BACK, 0x8, &[0x1B], t1));
        assert!(sw.active(0, 0x8, &[], t1));
        assert!(sw.active(0, 0, &[0x1B], t1));
        // Once closing inputs are released, unrelated movement keys, other
        // buttons, or analog stick drift (which does not set pad_buttons)
        // must not keep input blocked (#1254).
        assert!(!sw.active(0, 0, &[b'W'], t1));
        assert!(!sw.active(0, 0x4, &[], t1));
        assert!(!sw.active(0, 0, &[], t1));
    }

    #[test]
    fn closing_swallow_holds_controller_chord_until_both_buttons_release() {
        const VIEW: u32 = 0x2;
        const MENU: u32 = 0x1;
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(20);
        let sw = Swallow::start(TOGGLE, VIEW | MENU, &[], t0);
        // Releasing View while Menu is still held keeps swallowing Menu so Pause does not leak.
        assert!(sw.active(0, MENU, &[], t1));
        // Once both buttons release, input resumes immediately.
        assert!(!sw.active(0, 0, &[], t1));
    }

    #[test]
    fn closing_swallow_keeps_slow_one_second_chord_swallowed_until_release_or_cap() {
        const VIEW: u32 = 0x2;
        const MENU: u32 = 0x1;
        let t0 = Instant::now();
        let sw = Swallow::start(TOGGLE, VIEW | MENU, &[], t0);
        let at_1s = t0 + Duration::from_secs(1);
        // Holding View+Menu for ~1 s (or releasing Menu first while View is
        // still held) must remain swallowed so View does not leak and open the
        // world map right after closing F10.
        assert!(sw.active(TOGGLE, VIEW | MENU, &[], at_1s));
        assert!(sw.active(0, VIEW, &[], at_1s));
        // Releasing the chord resumes title input immediately.
        assert!(!sw.active(0, 0, &[], at_1s + Duration::from_millis(50)));
        // If the chord stays held through the 2 s safety cap, input resumes at the cap.
        assert!(!sw.active(TOGGLE, VIEW | MENU, &[], t0 + SWALLOW_MAX));
    }

    #[test]
    fn closing_swallow_expires_at_deadline_even_if_key_stays_stuck() {
        let t0 = Instant::now();
        let sw = Swallow::start(TOGGLE, 0, &[0x79], t0);
        assert!(sw.active(TOGGLE, 0, &[0x79], t0 + Duration::from_secs(1)));
        assert!(!sw.active(TOGGLE, 0, &[0x79], t0 + SWALLOW_MAX));
    }
}

#[cfg(test)]
mod dialog_cap_tests {
    use super::*;

    fn install(menu: Menu) {
        *super::super::state() = Some(super::super::State {
            path: std::path::PathBuf::new(),
            file: super::super::file::File::parse(""),
            opts: vec![],
            menu,
            manager: None,
            live: false,
            applied: false,
        });
    }

    fn take_state() -> super::super::State {
        let s = super::super::state().take().expect("the installed state");
        super::super::set_menu_open(false);
        s
    }

    /// The wait after the dialog ends at its cap while a key is still down:
    /// that key was never released, so the polls after it must not read it as
    /// a new press.
    #[test]
    fn a_key_still_held_when_the_dialog_wait_hits_its_cap_does_not_fire() {
        let _held = super::super::test_globals();
        for (action, vks) in [(TOGGLE, &[0x79u8][..]), (CONFIRM, &[0x0Du8][..])] {
            let mut menu = Menu::default();
            let now = Instant::now();
            let started = now - SWALLOW_MAX - Duration::from_millis(1);
            menu.dialog_release = Some((started, now));
            menu.held = action;
            install(menu);
            // Past the cap on the first poll, the key down through both.
            input_with_state(action, 0, vks);
            input_with_state(action, 0, vks);
            let s = take_state();
            assert_eq!(s.menu.held, action, "a held key was forgotten");
            assert!(!s.menu.open, "a held key opened the menu: {action:#x}");
            assert!(s.menu.dialog_release.is_none());
        }
    }

    #[test]
    fn f12_is_rejected_during_f10_rebind_capture() {
        let _held = super::super::test_globals();
        let mut rb = Rebind::new(0);
        rb.wait_release = false;
        let menu = Menu {
            open: true,
            rebind: Some(rb),
            ..Menu::default()
        };
        install(menu);
        let consumed = input_with_state(0, 0, &[0x7B]);
        let s = take_state();
        assert!(consumed);
        assert!(s.menu.rebind.is_none());
        let note = s.menu.note.as_deref().unwrap_or("");
        assert!(
            note.contains("F12"),
            "expected F12 reservation note, got: {note:?}"
        );
    }

    #[test]
    fn alt_enter_does_not_leak_into_rebind_and_bare_alt_binds_on_release() {
        let mut rb = Rebind::new(0);
        rb.wait_release = false;
        // Holding Alt alone defers binding until release.
        assert_eq!(rb.next_key(&[0x12]), None);
        // Pressing Enter while Alt is held cancels pending_alt and ignores both until lifted (Enter lifts first).
        assert_eq!(rb.next_key(&[0x12, 0x0D]), None);
        assert_eq!(rb.next_key(&[0x12]), None);
        assert_eq!(rb.next_key(&[]), None);
        // Alt lifts first after Alt+Enter: held Enter stays ignored until lifted.
        assert_eq!(rb.next_key(&[0x12, 0x0D]), None);
        assert_eq!(rb.next_key(&[0x0D]), None);
        assert_eq!(rb.next_key(&[]), None);
        // Bare Alt pressed then released binds Alt.
        assert_eq!(rb.next_key(&[0xA4]), None);
        assert_eq!(rb.next_key(&[]), Some(0xA4));
    }

    #[test]
    fn suspend_cancels_active_rebind_and_blocks_held_return_edges() {
        let _held = super::super::test_globals();
        let mut rb = Rebind::new(0);
        rb.wait_release = false;
        let menu = Menu {
            open: true,
            rebind: Some(rb),
            repeat: Some((DOWN, Instant::now())),
            ..Menu::default()
        };
        install(menu);
        assert!(suspend());
        let s = take_state();
        assert!(s.menu.rebind.is_none());
        assert!(s.menu.repeat.is_none());
        assert_eq!(s.menu.held, !0);
        assert_eq!(s.menu.note.as_deref(), Some("Rebind cancelled."));
    }

    #[test]
    fn diagonal_release_repeats_only_still_held_component() {
        let t0 = Instant::now();
        let mut repeat = None;

        // Simultaneous UP + RIGHT diagonal press arms both components.
        assert_eq!(advance_direction_repeat(&mut repeat, UP | RIGHT, UP | RIGHT, t0), 0);
        assert_eq!(repeat, Some((UP | RIGHT, t0 + REPEAT_AFTER)));

        // Releasing UP while RIGHT remains held narrows repeat to RIGHT only.
        let t1 = t0 + Duration::from_millis(120);
        assert_eq!(advance_direction_repeat(&mut repeat, 0, RIGHT, t1), 0);
        assert_eq!(repeat, Some((RIGHT, t0 + REPEAT_AFTER)));

        // First repeat tick emits ONLY RIGHT (never released UP).
        let t2 = t0 + REPEAT_AFTER;
        assert_eq!(advance_direction_repeat(&mut repeat, 0, RIGHT, t2), RIGHT);
        assert_eq!(repeat, Some((RIGHT, t2 + REPEAT_EVERY)));

        // Releasing RIGHT clears repeat cleanly.
        let t3 = t2 + Duration::from_millis(20);
        assert_eq!(advance_direction_repeat(&mut repeat, 0, 0, t3), 0);
        assert_eq!(repeat, None);

        // Staggered diagonal: UP held first, then RIGHT added, then RIGHT released
        // while UP stays held -> re-arms repeat for still-held UP only.
        let t4 = t3 + Duration::from_millis(50);
        assert_eq!(advance_direction_repeat(&mut repeat, UP, UP, t4), 0);
        let t5 = t4 + Duration::from_millis(80);
        assert_eq!(advance_direction_repeat(&mut repeat, RIGHT, UP | RIGHT, t5), 0);
        assert_eq!(repeat, Some((RIGHT, t5 + REPEAT_AFTER)));
        let t6 = t5 + Duration::from_millis(40);
        assert_eq!(advance_direction_repeat(&mut repeat, 0, UP, t6), 0);
        assert_eq!(repeat, Some((UP, t6 + REPEAT_AFTER)));
        assert_eq!(advance_direction_repeat(&mut repeat, 0, UP, t6 + REPEAT_AFTER), UP);
    }

    #[test]
    fn rebind_ignores_altgr_synthetic_lctrl_and_reserved_f9_to_f11() {
        let mut rb = Rebind::new(0);
        rb.wait_release = false;

        // Reserved F9 (0x78), F10 (0x79), F11 (0x7A) and IME VK_PROCESSKEY (0xE5)
        // are left untouched during rebind capture.
        assert_eq!(rb.next_key(&[0x78]), None);
        assert_eq!(rb.next_key(&[0x79]), None);
        assert_eq!(rb.next_key(&[0x7A]), None);
        assert_eq!(rb.next_key(&[0xE5]), None);

        // AltGr (synthetic LCtrl 0xA2 + RAlt 0xA5) released binds RAlt (0xA5), not LCtrl (0xA2).
        assert_eq!(rb.next_key(&[0xA2, 0xA5]), None);
        assert_eq!(rb.next_key(&[]), Some(0xA5));
    }

    #[test]
    fn f10_latch_all_orderings_repeats_missed_keyup_and_focus_regain_no_rearm() {
        // 1. WM_SYSKEYDOWN before poll + duplicate WM_KEYDOWN + auto-repeat frames -> exactly 1 edge.
        let mut latch = F10Latch::default();
        assert!(latch.on_key_down(true, false));
        assert!(!latch.on_key_down(true, false), "duplicate WM_KEYDOWN must not re-latch");
        assert!(!latch.on_key_down(true, true), "auto-repeat must not re-latch");
        assert!(latch.poll(true, true), "first poll consumes the single latched edge");
        assert!(!latch.poll(true, true), "held poll frame must not double-fire");
        assert!(!latch.on_key_down(true, true), "auto-repeat while held must not re-latch");
        latch.on_key_up();
        assert!(!latch.poll(true, false));

        // 2. Poll before WM_SYSKEYDOWN -> poll consumes the single edge; late WM_SYSKEYDOWN ignored.
        assert!(latch.poll(true, true));
        assert!(!latch.on_key_down(true, false), "WM_SYSKEYDOWN after poll must not double-fire");
        assert!(!latch.poll(true, true));
        latch.on_key_up();
        assert!(!latch.poll(true, false));

        // 3. Quick tap (WM_SYSKEYDOWN + WM_SYSKEYUP before poll) -> still fires once on next poll.
        assert!(latch.on_key_down(true, false));
        latch.on_key_up();
        assert!(latch.poll(true, false));
        assert!(!latch.poll(true, false));

        // 4. Missed WM_KEYUP self-heals on poll with high-bit up, then rearms for next press.
        assert!(latch.on_key_down(true, false));
        assert!(latch.poll(true, true));
        // No on_key_up(); poll observes key physically up.
        assert!(!latch.poll(true, false));
        assert!(latch.on_key_down(true, false), "self-healed latch rearms after physical release");
        assert!(latch.poll(true, true));
        latch.on_key_up();

        // 5. Held F10 across focus loss + focus regain must NOT rearm until physically released.
        assert!(latch.on_key_down(true, false));
        assert!(latch.poll(true, true));
        latch.on_focus_lost(true);
        assert!(!latch.poll(false, true));
        latch.on_focus_gained(true);
        assert!(!latch.poll(true, true), "focus regain while F10 held must not rearm");
        assert!(!latch.on_key_down(true, false), "message on focus regain while held must not rearm");
        assert!(!latch.on_key_down(true, true));
        // Release while focused -> rearms cleanly.
        assert!(!latch.poll(true, false));
        assert!(latch.poll(true, true), "fresh press after release fires once");
    }

    #[test]
    fn f10_latch_delayed_wm_double_toggle_interleaved_keyup_and_focus_release() {
        // 1a. Single-tap delayed WM after poll already observed down and up.
        let mut latch = F10Latch::default();
        assert!(latch.poll(true, true));
        assert!(!latch.poll(true, false));
        assert!(
            !latch.on_key_down(true, false),
            "delayed WM_SYSKEYDOWN must pair with poll edge, not double-toggle"
        );
        latch.on_key_up();
        assert!(!latch.poll(true, false));

        // 1b. Two fast taps before WM pumps, with duplicate WM_KEYDOWN after each WM_SYSKEYDOWN:
        //     must produce exactly 2 toggles total.
        let mut toggles = 0u32;
        toggles += u32::from(latch.poll(true, true));
        toggles += u32::from(latch.poll(true, false));
        toggles += u32::from(latch.poll(true, true));
        toggles += u32::from(latch.poll(true, false));
        toggles += u32::from(latch.on_key_down(true, false)); // Tap #1 WM_SYSKEYDOWN
        toggles += u32::from(latch.on_key_down(true, false)); // Tap #1 dup WM_KEYDOWN
        latch.on_key_up(); // Tap #1 WM_SYSKEYUP
        toggles += u32::from(latch.on_key_down(true, false)); // Tap #2 WM_SYSKEYDOWN
        toggles += u32::from(latch.on_key_down(true, false)); // Tap #2 dup WM_KEYDOWN
        latch.on_key_up(); // Tap #2 WM_SYSKEYUP
        toggles += u32::from(latch.poll(true, false));
        assert_eq!(toggles, 2, "two fast taps with duplicate WM_KEYDOWN must toggle exactly twice");

        // 1c. Interleaved Tap #1 delayed WM_SYSKEYUP while Tap #2 is physically held:
        //     must NOT clear physically_down or fire phantom Toggle #3.
        let mut latch = F10Latch::default();
        assert!(latch.poll(true, true)); // Tap #1 down (Toggle #1)
        assert!(!latch.poll(true, false)); // Tap #1 up
        assert!(latch.poll(true, true)); // Tap #2 down and still held (Toggle #2)
        assert!(!latch.on_key_down(true, false)); // delayed Tap #1 WM_SYSKEYDOWN
        latch.on_key_up(); // delayed Tap #1 WM_SYSKEYUP while Tap #2 still held
        assert!(
            !latch.poll(true, true),
            "interleaved Tap #1 keyup must not fire phantom Toggle #3 during Tap #2"
        );
        assert!(!latch.on_key_down(true, false)); // delayed Tap #2 WM_SYSKEYDOWN
        latch.on_key_up(); // Tap #2 WM_SYSKEYUP
        assert!(!latch.poll(true, false));

        // 1d. Quick WM-first tap (WM down + WM up before poll) still fires exactly once.
        let mut latch = F10Latch::default();
        assert!(latch.on_key_down(true, false));
        latch.on_key_up();
        assert!(latch.poll(true, false));
        assert!(!latch.poll(true, false));

        // 2. Focus regain clears stale down/wait flags iff F10 is physically released.
        let mut latch = F10Latch::default();
        latch.on_focus_lost(true);
        latch.on_focus_gained(false);
        assert!(
            latch.on_key_down(true, false),
            "focus regain while F10 is released must clear stale wait_release_on_focus"
        );
        assert!(latch.poll(true, true));

        let mut latch = F10Latch::default();
        latch.on_focus_lost(true);
        latch.on_focus_gained(true);
        assert!(
            !latch.on_key_down(true, false),
            "focus regain while F10 is still held must stay blocked until release"
        );
        assert!(!latch.poll(true, true));
    }

    #[test]
    fn back_button_nesting_unwinds_modals_before_closing_menu_and_diagonal_repeats() {
        let _held = super::super::test_globals();
        reset_f10_latch();

        // Classic edit mode: BACK exits edit mode without closing menu, second BACK closes menu.
        let mut menu = Menu::default();
        menu.open = true;
        menu.edit = Some(0);
        let mut values = std::collections::BTreeMap::new();
        values.insert("style".to_owned(), "classic".to_owned());
        menu.values = Some(values);
        let opt = super::super::Opt {
            def: &larp_game::settings::SETTINGS[0],
            wanted: None,
            running: None,
            queued: None,
            title: None,
            env: None,
        };
        *super::super::state() = Some(super::super::State {
            path: std::path::PathBuf::new(),
            file: super::super::file::File::parse(""),
            opts: vec![opt],
            menu,
            manager: None,
            live: false,
            applied: false,
        });
        super::super::set_menu_open(true);

        // First BACK exits edit mode only (menu stays open).
        assert!(input_with_state(BACK, 0, &[0x1B]));
        assert!(input_with_state(0, 0, &[]));
        {
            let guard = super::super::state();
            let s = guard.as_ref().unwrap();
            assert!(s.menu.open, "first BACK must exit edit modal without closing menu");
            assert!(s.menu.edit.is_none());
        }
        // Second BACK closes the menu.
        assert!(input_with_state(BACK, 0, &[0x1B]));
        let s = take_state();
        assert!(!s.menu.open, "top-level BACK must close menu");

        // Modern look nested modals: RESET_ALL arms tab-reset modal -> BACK cancels it without
        // closing menu; choosing picker modal -> BACK cancels picker without closing menu;
        // top-level BACK closes menu cleanly.
        let mut look_menu = Menu::default();
        look_menu.open = true;
        *super::super::state() = Some(super::super::State {
            path: std::path::PathBuf::new(),
            file: super::super::file::File::parse(""),
            opts: vec![super::super::Opt {
                def: &larp_game::settings::SETTINGS[0],
                wanted: None,
                running: None,
                queued: None,
                title: None,
                env: None,
            }],
            menu: look_menu,
            manager: None,
            live: false,
            applied: false,
        });
        super::super::set_menu_open(true);
        // Open tab-reset confirmation modal via RESET_ALL, then BACK #1 unwinds it without closing.
        assert!(input_with_state(RESET_ALL, 0, &[b'R']));
        assert!(input_with_state(0, 0, &[]));
        assert!(input_with_state(BACK, 0, &[0x1B]));
        assert!(input_with_state(0, 0, &[]));
        assert!(is_open(), "BACK from tab-reset modal must keep menu open");

        // Open choosing picker modal, then BACK #2 unwinds picker without closing menu.
        super::super::state().as_mut().unwrap().menu.look.choosing = Some(0);
        assert!(input_with_state(BACK, 0, &[0x1B]));
        assert!(input_with_state(0, 0, &[]));
        {
            let guard = super::super::state();
            let s = guard.as_ref().unwrap();
            assert!(s.menu.open, "BACK from picker modal must keep menu open");
            assert_eq!(s.menu.look.choosing, None);
        }
        // BACK #3 at top level closes menu cleanly.
        assert!(input_with_state(BACK, 0, &[0x1B]));
        let s = take_state();
        assert!(!s.menu.open);
        assert!(!crate::modules::lifecycle::title_ending(), "quit must stay withheld");

        // Diagonal repeat verified alongside menu repeat cadence.
        let t0 = Instant::now();
        let mut rep = None;
        assert_eq!(advance_direction_repeat(&mut rep, DOWN | LEFT, DOWN | LEFT, t0), 0);
        assert_eq!(
            advance_direction_repeat(&mut rep, 0, LEFT, t0 + Duration::from_millis(50)),
            0
        );
        assert_eq!(
            advance_direction_repeat(&mut rep, 0, LEFT, t0 + REPEAT_AFTER),
            LEFT
        );
    }

    #[test]
    fn config_reload_resets_lazy_menu_state_and_f10_latch_without_stale_state() {
        let _held = super::super::test_globals();
        let tmp = std::env::temp_dir().join(format!("larp-wc10-reload-{}.ini", std::process::id()));
        let _ = std::fs::write(&tmp, "");

        // Seed dirty menu & latch state.
        let mut dirty = Menu::default();
        dirty.open = true;
        dirty.page = 2;
        dirty.note = Some("stale".to_owned());
        let mut vals = std::collections::BTreeMap::new();
        vals.insert("style".to_owned(), "classic".to_owned());
        dirty.values = Some(vals);
        install(dirty);
        super::super::set_menu_open(true);
        super::super::QUEUED.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(on_f10_key_down(true, false));

        // Reloading configuration resets MENU_OPEN, QUEUED, F10Latch, and lazy Menu::values.
        super::super::load(tmp.clone());
        assert!(!is_open());
        assert!(!super::super::QUEUED.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!poll_f10_latch(true, false), "stale F10 pending edge must be cleared on reload");
        let gen1 = {
            let guard = super::super::state();
            let s = guard.as_ref().unwrap();
            assert!(!s.menu.open);
            assert_eq!(s.menu.page, 0);
            assert!(s.menu.note.is_none());
            assert!(s.menu.values.is_none());
            s.menu.config_gen
        };
        super::super::load(tmp.clone());
        let gen2 = super::super::state().as_ref().unwrap().menu.config_gen;
        assert!(gen2 > gen1, "config_gen must advance across reloads");
        let _ = take_state();
        let _ = std::fs::remove_file(&tmp);
    }
}
