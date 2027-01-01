//! The layer's settings for the title (`larp_game::settings`): the
//! settings file beside the saves, the values it gives put into the
//! title's settings blocks at the title's own points, and the menu over
//! the game that changes them (F10, [`input`]).
//!
//! How a value reaches the title: at the entry of every
//! `frame_settings_mgr_apply` ([`applying`]), the block the title is about
//! to make current gets every value of ours, so the boot apply has them
//! before anything reads them. What this run puts in is fixed at the start
//! for an option that takes effect at the next start. An option that takes
//! effect while the title runs is changed the way the title's menu pages
//! change a setting: at the entry of the condition of the settings
//! manager's update ([`asking`]), which the title asks every frame, a copy
//! of the current block with the new value goes to the manager's set. The set keeps it as
//! pending, which the update then commits through the apply, or, for a
//! field of the title's restart list, as restart-pending with a frame
//! reset asked for, which the render thread commits at its next frame
//! boundary before it makes the renderer's resources again
//! (`larp_game::settings::When::Reset`).

mod extra;
mod file;
mod look;
pub(crate) mod menu;
pub mod recommend;
mod share;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use larp_game::hooks::SettingsManager;
use larp_game::settings::{BLOCK_SIZE, Kind, SETTINGS, Setting, Target, When, size, size_of};

pub use menu::{
    BACK, CONFIRM, DOWN, FILTER, FIRST_PERSON, LEFT, NEXT_PAGE, PREV_PAGE, RESET, RESET_ALL, RIGHT,
    TOGGLE, UP, from_pad, input_with_state, is_open,
};
#[cfg(test)]
pub(crate) use menu::{SWALLOW_MAX, Swallow};

/// An option's value: one of its choices, or `None`, the title's own (the
/// layer's, for one of the layer's options).
type Pick = Option<usize>;

struct Opt {
    def: &'static Setting,
    /// The file's value.
    wanted: Pick,
    /// What this run puts into the title: the file's value at the start for
    /// an option that takes effect at the next start, the last one given to
    /// the title for one that takes effect at once.
    running: Pick,
    /// A change of an option that takes effect at once, waiting for the
    /// manager's next update.
    queued: Option<Pick>,
    /// The title's own value as its blocks carry it where ours is not in
    /// them (read at its first apply for every option).
    title: Option<f64>,
    /// The environment's value, when a variable fixes the option: its text
    /// and the number.
    env: Option<(String, f64)>,
}

/// Runtime capability snapshot for [`Opt::when_with`].
#[derive(Clone, Copy)]
struct DynamicWhenCtx {
    live: bool,
    dlss_live: bool,
    hud_virtual: bool,
    hud_live: bool,
    hud_native_available: bool,
    xefg_presents: bool,
    xefg_installed: bool,
    xess_chosen: bool,
    slfg_ready: bool,
    is_intel: bool,
}

/// The setting key for host DXGI sync interval (`C3`: live toggle, no title reset).
pub(super) const SYNC_INTERVAL_KEY: &str = "sync_interval";

/// Forwards an explicit `sync_interval` choice to the host presenter (`None` -> `0` VRR default).
/// Never forwards the title's own `0x664` default when `written` is `None`.
pub(super) fn apply_host_sync_interval(written: Option<f64>) {
    larp_gpu::set_sync_interval(written.map_or(0, |v| (v as u32).clamp(1, 4)));
}

impl Opt {
    /// The number this run writes, if any.
    fn written(&self) -> Option<f64> {
        self.env
            .as_ref()
            .map(|e| e.1)
            .or_else(|| self.running.map(|i| self.def.choices[i].value))
    }

    /// Pure dynamic `When` evaluation against an explicit capability snapshot.
    fn when_with(&self, ctx: DynamicWhenCtx) -> When {
        match self.def.when {
            _ if self.def.key == SYNC_INTERVAL_KEY => When::Now,
            _ if self.def.key == "rt_local_shadows" && ctx.live => {
                match RT_LOCAL_BOOT.load(Ordering::Relaxed) {
                    1 => When::Start("Requires restart (started with the Low shadow pool)"),
                    2 => When::Now,
                    _ => self.def.when,
                }
            }
            _ if matches!(self.def.target, Target::HudPlacement | Target::HudScale)
                && ctx.hud_virtual =>
            {
                if ctx.hud_live {
                    When::Reset
                } else {
                    When::Start("the experimental HUD frame reset is unavailable")
                }
            }
            _ if matches!(self.def.target, Target::HudPlacement | Target::HudScale)
                && !ctx.hud_native_available =>
            {
                When::Start("only active on native ultrawide output")
            }
            _ if self.def.target == Target::FrameGeneration => {
                if ctx.xefg_presents {
                    // Running XeFG 4-buffer swapchain follows 2x/3x/4x/off live.
                    When::Now
                } else if ctx.xefg_installed
                    && !ctx.slfg_ready
                    && ctx.xess_chosen
                    && self.wanted.is_some_and(|i| self.def.choices[i].value as u32 > 0)
                {
                    // When XeFG started off, the swapchain has 2 buffers; starting XeFG needs a restart.
                    When::Start("starting Intel XeSS frame generation takes effect at the next start")
                } else {
                    self.def.when
                }
            }
            _ if self.def.target == Target::FrameGenerator
                && !ctx.slfg_ready
                && (ctx.xefg_presents
                    || (ctx.xefg_installed
                        && matches!(
                            self.wanted.map_or(0u32, |i| self.def.choices[i].value as u32),
                            0 | 5
                        ))) =>
            {
                When::Start("switching to or from Intel XeSS frame generation takes effect at the next start")
            }
            When::Now | When::Reset if !ctx.live && self.def.target.in_block() => {
                When::Start("no hook of the condition of the settings manager's update")
            }
            When::Reset if ctx.is_intel && self.def.target.in_block() => {
                When::Start("takes effect at the next start on Intel Arc (avoids live renderer reset shadow/VRAM glitches)")
            }
            When::Reset if matches!(self.def.target, Target::Upscaler | Target::UpscalerScale) && !ctx.dlss_live => {
                When::Start("neither DLSS nor FSR is there, or no hook of the title's frame reset")
            }
            w => w,
        }
    }

    /// When a change takes effect in this run. One of the layer's own
    /// options does not go through the title's settings manager.
    fn when(&self, live: bool) -> When {
        self.when_with(DynamicWhenCtx {
            live,
            dlss_live: larp_gpu::dlss::live(),
            hud_virtual: larp_gpu::hud_layout::virtual_hud(),
            hud_live: larp_gpu::hud_layout::live(),
            hud_native_available: larp_gpu::hud_layout::available(),
            xefg_presents: larp_gpu::xefg::presents(),
            xefg_installed: larp_gpu::xefg::installed(),
            xess_chosen: larp_gpu::dlssfg::xess_chosen(),
            slfg_ready: larp_gpu::slfg::ready(),
            is_intel: larp_gpu::is_intel(),
        })
    }

    fn text(&self, pick: Pick) -> String {
        match pick {
            Some(i) => self.def.choices[i].text.to_owned(),
            None => match self.def.target.layer_default() {
                Some(ours) => format!("default ({ours})"),
                None => match self.title {
                    Some(v) => format!("title ({})", self.number(v)),
                    None => "title".to_owned(),
                },
            },
        }
    }

    /// Display text for the F10 overlay menu (localised, unlike [`Self::text`]).
    fn display_text(&self, pick: Pick) -> String {
        match pick {
            Some(i) => display_choice(self.def.target, self.def.choices[i].text),
            None => match self.def.target.layer_default() {
                Some(ours) => {
                    let default_word = larp_core::i18n::text("menu.value.default");
                    if matches!(self.def.target, Target::Language) {
                        return default_word.to_owned();
                    }
                    let ours_label = match self.def.target {
                        Target::Upscaler => larp_core::i18n::text("menu.default.dlss_or_fsr").to_owned(),
                        Target::FrameGenerator => larp_core::i18n::text("menu.default.fg_by_gpu").to_owned(),
                        Target::Fov(_) => larp_core::i18n::text("menu.value.title").to_owned(),
                        _ => display_choice(self.def.target, ours),
                    };
                    if ours_label.eq_ignore_ascii_case(default_word) {
                        default_word.to_owned()
                    } else {
                        format!("{default_word} ({ours_label})")
                    }
                }
                None => {
                    let title_word = larp_core::i18n::text("menu.value.title");
                    match self.title {
                        Some(v) => {
                            let shown = display_choice(self.def.target, &self.number(v));
                            format!("{title_word} ({shown})")
                        }
                        None => title_word.to_owned(),
                    }
                }
            },
        }
    }

    /// A number as its choice's text if one has it.
    fn number(&self, v: f64) -> String {
        if let Some(c) = self.def.choices.iter().find(|c| (c.value - v).abs() < 1e-4) {
            return c.text.to_owned();
        }
        if let Some(text) = self.def.title_only_choice(v) {
            return text.to_owned();
        }
        if let Target::OutputSize { .. } = self.def.target {
            let (w, h) = size_of(v);
            return format!("{w}x{h}");
        }
        let t = format!("{v:.3}");
        t.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

struct State {
    path: PathBuf,
    file: file::File,
    opts: Vec<Opt>,
    menu: menu::Menu,
    /// The title's settings manager as the hooks found it, and whether its
    /// update is hooked (changes at once).
    manager: Option<&'static SettingsManager>,
    live: bool,
    /// The title's first apply was seen.
    applied: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Monotonic configuration reload generation counter.
static CONFIG_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A menu change waits for the manager's update.
static QUEUED: AtomicBool = AtomicBool::new(false);

/// How long the menu must rest before a change that costs a frame reset is
/// given to the title. Stepping through a list asked for one reset per press,
/// risking a sun-shadow crash during back-to-back resets; waiting yields one
/// reset for the value stopped at.
const RESET_REST: std::time::Duration = std::time::Duration::from_millis(900);
/// When the menu last picked a change that goes through a frame reset.
static RESET_PICKED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Records that the menu picked a change that goes by the title's frame reset.
pub(super) fn picked_reset() {
    *RESET_PICKED.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

/// Whether such a change was picked less than [`RESET_REST`] before `now`.
fn resting(picked: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    picked.is_some_and(|at| now.saturating_duration_since(at) < RESET_REST)
}

// The local shadow pool cannot grow after startup. 0 = unknown, 1 = one
// slot (Low), 2 = 33 slots. No visual preference can override this.
static RT_LOCAL_BOOT: AtomicU32 = AtomicU32::new(0);

fn unlocked(opts: &[Opt]) -> bool {
    opts.iter().find(|o| o.def.target == Target::UnlockBrokenSettings)
        .and_then(Opt::written) == Some(1.0)
}

fn visual_limit(key: &str, title: f64) -> Option<f64> {
    match key {
        "rt_directional_shadows" | "shadow_soft_shadows" => Some(0.0),
        "tree_quality" | "imposter_quality" | "alpha_transmission" => Some(title),
        _ => None,
    }
}

fn guarded(key: &str, value: f64, title: f64, unlock: bool, boot: u32) -> f64 {
    match key {
        "rt_local_shadows" if boot == 1 => value.min(0.0),
        "global_illumination_quality" if value >= 3.0 => 2.0,
        _ if !unlock => visual_limit(key, title).map_or(value, |max| value.min(max)),
        _ => value,
    }
}

fn effective(o: &Opt, value: f64, unlock: bool) -> f64 {
    let key = o.def.key;
    let applied = guarded(key, value, o.title.unwrap_or(value), unlock, RT_LOCAL_BOOT.load(Ordering::Relaxed));
    if applied != value {
        static SAID: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&key) {
            said.push(key);
            drop(said);
            tracing::info!(key, requested = value, applied, "settings limit applied");
        }
    }
    applied
}

// After world load, ask the manager to rebuild passes once at the title's
// safe defaults, then return to the user's Low/off settings 60 frames later.
// Keep the original picks throughout, including across the manager's apply.
static PHASES_BUILT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static RT_CYCLE: AtomicU8 = AtomicU8::new(2);
static RT_CYCLE_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RT_BOOT_LOW: AtomicU8 = AtomicU8::new(0);

pub fn render_phases_built() {
    PHASES_BUILT.get_or_init(std::time::Instant::now);
}

fn cycle_bit(key: &str) -> u8 {
    match key {
        "global_illumination_quality" => 1,
        "rt_lod_light_shadows" => 2,
        "rt_dynamic_shadows" => 4,
        "rt_directional_shadows" => 8,
        _ => 0, // In particular, never cycle the local shadow pool.
    }
}

fn rt_boot_cycle() -> Option<u8> {
    match RT_CYCLE.load(Ordering::Acquire) {
        0 if PHASES_BUILT.get()?.elapsed().as_secs() >= 20 => Some(1),
        1 if larp_gpu::frame::current().saturating_sub(RT_CYCLE_FRAME.load(Ordering::Relaxed)) >= 60 => Some(2),
        _ => None,
    }
}

fn cycling(o: &Opt) -> bool {
    RT_BOOT_LOW.load(Ordering::Relaxed) & cycle_bit(o.def.key) != 0
}

#[cfg(test)]
mod hold_tests {
    use super::*;

    #[test]
    fn tier1_crash_guards_hold_even_when_unlock_broken_settings_is_true() {
        for unlock in [false, true] {
            assert_eq!(guarded("global_illumination_quality", 3.0, 3.0, unlock, 2), 2.0);
            for level in [1.0, 2.0, 3.0] {
                assert_eq!(guarded("rt_local_shadows", level, 0.0, unlock, 1), 0.0);
                for boot in [0, 2] {
                    assert_eq!(guarded("rt_local_shadows", level, 0.0, unlock, boot), level);
                }
            }
        }
        assert_eq!(cycle_bit("rt_local_shadows"), 0);
    }

    #[test]
    fn tier2_visual_holds_clamp_by_default_and_release_when_unlocked() {
        for (key, limit) in [
            ("rt_directional_shadows", 0.0), ("shadow_soft_shadows", 0.0),
            ("tree_quality", 1.0), ("imposter_quality", 1.0), ("alpha_transmission", 1.0),
        ] {
            assert_eq!(guarded(key, 3.0, 1.0, false, 1), limit);
            assert_eq!(guarded(key, 0.0, 1.0, false, 1), 0.0);
            assert_eq!(guarded(key, 3.0, 1.0, true, 1), 3.0);
        }
    }
}
/// The title's settings manager update's condition was hooked: a change
/// made while the title runs takes effect at once, and [`asking`] runs
/// every frame (the LOD scale's hold rides on it).
static LIVE: AtomicBool = AtomicBool::new(false);
/// The key of the option whose value the world LOD scale is held at
/// ([`lod_scale_once`]): `object_detail_distance`, `lod_scale` before #2309
/// renamed it (the file's old key is read as this one,
/// `larp_game::settings`).
const LOD_KEY: &str = "object_detail_distance";
/// The world LOD scale the [`LOD_KEY`] option asked for, as f32 bits (`0` =
/// nothing asked): the title's LOD start-up stores 1.0 over it and a
/// subsystem init 0.0, and its per-frame consumer divides by it, so
/// [`lod_scale_once`] puts the asked value back. Set at each of the title's
/// applies ([`applying`]) and when a live change is handed over
/// ([`asking`]), which the title's set may take as no change (no apply
/// follows then).
static LOD_WANT: AtomicU32 = AtomicU32::new(0);
/// Where the title keeps that scale in the image (the table's global; `0`
/// until `apps/larp` `hooks.rs` `lod_scale` installed it).
static LOD_SCALE_AT: AtomicUsize = AtomicUsize::new(0);
/// Corrections said so far, to the log's sixteen lines a run.
static LOD_SAID: AtomicU8 = AtomicU8::new(0);
/// Whether the F10 settings menu overlay is currently open (lock-free read).
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
/// [`load`] found no settings file and wrote one: the first start of a new
/// install ([`recommend::offer`] asks then).
static FRESH: AtomicBool = AtomicBool::new(false);

pub(super) fn menu_open() -> bool {
    MENU_OPEN.load(Ordering::Relaxed)
}

pub(super) fn set_menu_open(open: bool) {
    MENU_OPEN.store(open, Ordering::Relaxed);
}

/// Resets runtime menu/latch/overlay globals whenever configuration is loaded
/// or re-initialized so lazy menu state never carries stale state across
/// configuration lifetimes.
fn reset_menu_runtime_state() -> u64 {
    let generation = CONFIG_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    set_menu_open(false);
    QUEUED.store(false, Ordering::Relaxed);
    *RESET_PICKED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    menu::reset_f10_latch();
    crate::modules::gameinput::mouse::set_capturing_rebind(false);
    crate::modules::gameinput::mouse::clear_menu_events();
    larp_gpu::overlay::hide();
    generation
}

#[cfg(test)]
pub(crate) fn set_menu_open_for_test(open: bool) {
    set_menu_open(open);
}

/// The settings of this run, locked.
///
/// For test authors: a test that installs or changes [`STATE`] (through this,
/// or through [`applying`], [`asking`] or the menu's input), or reads or writes
/// [`LOD_WANT`], [`LOD_SCALE_AT`] or [`QUEUED`], must hold `test_globals()`
/// for its whole run. The harness runs tests on parallel threads, and this
/// lock alone does not keep another test's state from replacing its own.
fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by every test that installs [`STATE`] or reads or writes the LOD
/// hold's globals ([`LOD_WANT`], [`LOD_SCALE_AT`], [`QUEUED`]): the test
/// harness runs tests on parallel threads, and these are the process's.
#[cfg(test)]
pub(crate) fn test_globals() -> std::sync::MutexGuard<'static, ()> {
    static HELD: Mutex<()> = Mutex::new(());
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

fn output_size_alias(text: &str) -> &str {
    let t = text.trim();
    if t.eq_ignore_ascii_case("4k") || t.eq_ignore_ascii_case("2160p") {
        "3840x2160"
    } else if t.eq_ignore_ascii_case("1440p") {
        "2560x1440"
    } else if t.eq_ignore_ascii_case("1080p") {
        "1920x1080"
    } else if t.eq_ignore_ascii_case("936p") {
        "1664x936"
    } else if t.eq_ignore_ascii_case("720p") {
        "1280x720"
    } else {
        t
    }
}

/// The choice of `s` whose text is `value` (any case) or whose number it
/// is; `Some(None)` for `default` (or `auto` / `0` on `frame_generator`),
/// `None` if it is neither.
fn parse(s: &Setting, value: &str) -> Option<Pick> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("default") {
        return Some(None);
    }
    if s.target == Target::FrameGenerator
        && (trimmed.eq_ignore_ascii_case("auto") || trimmed == "0")
    {
        return Some(None);
    }
    if s.key == "frame_rate" {
        let fps = larp_game::settings::parse_frame_rate_value(trimmed)?;
        let idx = (fps - larp_game::settings::FRAME_RATE_MIN) as usize;
        return s
            .choices
            .get(idx)
            .filter(|c| (c.value - f64::from(fps)).abs() < 1e-4)
            .map(|_| Some(idx));
    }
    let lookup = if matches!(s.target, Target::OutputSize { .. }) {
        output_size_alias(trimmed)
    } else {
        trimmed
    };
    if let Some(i) = s
        .choices
        .iter()
        .position(|c| c.text.eq_ignore_ascii_case(lookup))
    {
        return Some(Some(i));
    }
    let n = trimmed.parse::<f64>().ok()?;
    s.choices
        .iter()
        .position(|c| (c.value - n).abs() < 1e-4)
        .map(Some)
}

/// The environment's value for `s`, if a variable fixes it.
fn env(s: &Setting) -> Option<(String, f64)> {
    let var = s.env?;
    let text = if matches!(s.target, Target::OutputSize { .. }) {
        ["LARP_NATIVE_OUTPUT", "LARP_NATIVE_SIZE", var]
            .into_iter()
            .find_map(|name| std::env::var(name).ok())?
    } else {
        std::env::var(var).ok()?
    };
    let value = match s.target {
        // One of the option's own values, by its text (as `settings.ini`
        // takes it), or a part of the output's size.
        Target::UpscalerScale => {
            let t = text.trim();
            s.choices
                .iter()
                .find(|c| c.text.eq_ignore_ascii_case(t))
                .map(|c| c.value)
                .or_else(|| t.parse::<f64>().ok().filter(|v| (0.33..=1.0).contains(v)))
        }
        Target::Field { .. } => text
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|r| (1..=1000).contains(r))
            .map(f64::from),
        // One of the option's own values, by its text, or its number; off
        // (`off` or `0`) also leaves the title's upscaler unhooked
        // (`larp_gpu::dlss::wanted`).
        Target::Upscaler | Target::FrameGenerator => match text.trim() {
            "0" => Some(0.0),
            "1" => Some(1.0),
            "2" => Some(2.0),
            "3" => Some(3.0),
            "4" => Some(4.0),
            "5" if s.target == Target::FrameGenerator => Some(5.0),
            t if s.target == Target::FrameGenerator && t.eq_ignore_ascii_case("auto") => Some(0.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        // A strength from 0 to 1, or off.
        Target::Sharpening => match text.trim() {
            t if t.eq_ignore_ascii_case("off") => Some(0.0),
            t => t.parse::<f64>().ok().filter(|v| (0.0..=1.0).contains(v)),
        },
        Target::Exposure => match text.trim() {
            t if t.eq_ignore_ascii_case("off") => Some(0.0),
            t => t.parse::<f64>().ok().filter(|v| (-2.0..=2.0).contains(v)),
        },
        // One of the option's own values, by its text.
        Target::HudPlacement | Target::HudScale | Target::Reflex | Target::Fov(_) => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(text.trim())).map(|c| c.value),
        // The same, or the variable's numbers: 0 none, 1 or 2 one picture
        // to each frame, 3 two, 4 three, 5 four, 6 five.
        Target::FrameGeneration => match text.trim() {
            "0" => Some(0.0),
            "1" | "2" => Some(1.0),
            "3" => Some(2.0),
            "4" => Some(3.0),
            "5" => Some(4.0),
            "6" => Some(5.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        // One of the title's sizes, by its text (`2560x1440`) or shorthand (`1440p`).
        Target::OutputSize { .. } => {
            let key = output_size_alias(&text);
            s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(key)).map(|c| c.value)
        }
        // The levels down, 0 to 2 (0 or 1 for a switch), or one of the
        // option's own values.
        Target::TextureDetail | Target::FirstPerson => match text.trim() {
            "0" => Some(0.0),
            "1" => Some(1.0),
            "2" if s.target == Target::TextureDetail => Some(2.0),
            t => s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(t)).map(|c| c.value),
        },
        Target::NvapiCvv
        | Target::HdrOutput
        | Target::Vignette
        | Target::FilmGrain
        | Target::LensFlares
        | Target::DepthOfField
        | Target::HeatHaze
        | Target::FullReflections
        | Target::WeatherFix
        | Target::AntiLag2 => switch_value(&text),
        Target::SunShadowSharpness => None,
        Target::UnlockBrokenSettings => None,
        // Nits, any number of the variable's range (`larp_gpu::hdr`).
        Target::HdrPaperWhite => nits_value(&text, 80.0, 500.0),
        Target::HdrPeakNits => nits_value(&text, 200.0, 10_000.0),
        Target::Language => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("auto") || trimmed.eq_ignore_ascii_case("system") {
                Some(-1.0)
            } else {
                larp_core::i18n::language_tag(trimmed)
                    .and_then(|tag| s.choices.iter().find(|c| c.text.eq_ignore_ascii_case(tag)))
                    .map(|c| c.value)
            }
        }
    };
    match value {
        Some(v) => Some((text.trim().to_owned(), v)),
        // Blank (cmd keeps the space of `set LARP_UPSCALER= && ...`): unset,
        // as the start options' variables take it (`extra::env_chooses`).
        None if text.trim().is_empty() => None,
        None => {
            tracing::warn!(
                "settings: {var}={text} is not a value this option takes ({}), not used",
                env_values(s)
            );
            None
        }
    }
}

/// A switch's value as a variable gives it: `0`, `off`, `false`, `no` or
/// `1`, `on`, `true`, `yes`, any case, the spaces around it left out.
fn switch_value(text: &str) -> Option<f64> {
    match text.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some(0.0),
        "1" | "on" | "true" | "yes" => Some(1.0),
        _ => None,
    }
}

/// A variable's number of nits, brought within `least` to `most` (as
/// `larp_gpu::hdr` always took these variables); none if it is no number.
fn nits_value(text: &str, least: f64, most: f64) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.clamp(least, most))
}

/// What [`env`] takes for `s`, for its warning: `settings.ini`'s warning
/// lists the file's values, and a variable takes some the file does not
/// (numbers, ranges, shorthands).
fn env_values(s: &Setting) -> String {
    let names = || {
        s.choices
            .iter()
            .map(|c| c.text)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match s.target {
        Target::UpscalerScale => format!("{}, or a number from 0.33 to 1", names()),
        Target::Field { .. } => "a whole number from 1 to 1000".to_owned(),
        Target::Upscaler => format!("{}, or 0 to 4", names()),
        Target::FrameGenerator => format!("auto, {}, or 0 to 5", names()),
        Target::Sharpening => "off, or a number from 0 to 1".to_owned(),
        Target::Exposure => "off, or a number from -2 to 2".to_owned(),
        Target::HudPlacement | Target::HudScale | Target::Reflex | Target::Fov(_) => names(),
        Target::FrameGeneration => format!("{}, or 0 to 6", names()),
        Target::OutputSize { .. } => {
            format!("{}, 4k, 2160p, 1440p, 1080p, 936p, 720p", names())
        }
        Target::TextureDetail => format!("{}, or 0 to 2", names()),
        Target::FirstPerson => format!("{}, or 0 or 1", names()),
        Target::NvapiCvv
        | Target::HdrOutput
        | Target::Vignette
        | Target::FilmGrain
        | Target::LensFlares
        | Target::DepthOfField
        | Target::HeatHaze
        | Target::FullReflections
        | Target::WeatherFix
        | Target::AntiLag2 => "on, off, 1, 0, true, false, yes, no".to_owned(),
        Target::SunShadowSharpness | Target::UnlockBrokenSettings => names(),
        Target::HdrPaperWhite => format!("{}, or a number of nits from 80 to 500", names()),
        Target::HdrPeakNits => format!("{}, or a number of nits from 200 to 10000", names()),
        Target::Language => format!("auto, system, {}", names()),
    }
}

/// Gives the layer the value of one of its own options that takes effect
/// while the title runs (`None`: its default); nothing for the others.
fn ours(target: Target, value: Option<f64>) {
    use larp_gpu::reflex::{self, Mode};
    match target {
        Target::Reflex => reflex::set(match value {
            Some(0.0) => Mode::Off,
            Some(2.0) => Mode::Boost,
            _ => Mode::On,
        }),
        Target::AntiLag2 => larp_gpu::antilag::set(value == Some(1.0)),
        Target::FrameGeneration => {
            larp_gpu::dlssfg::ask(value.unwrap_or(0.0) as u32);
        }
        Target::Upscaler => larp_gpu::dlss::ask_upscaler(value.map(|v| v as u32)),
        Target::UpscalerScale => larp_gpu::dlss::ask_scale(value.unwrap_or(0.5)),
        Target::Sharpening => larp_gpu::sharpen::ask(value.unwrap_or(0.0)),
        Target::Exposure => larp_gpu::planes::ask_exposure(value.unwrap_or(0.0)),
        Target::HdrOutput => larp_gpu::hdr::ask_hdr(value.map(|v| v >= 0.5)),
        Target::HdrPaperWhite => larp_gpu::hdr::ask_paper_white(value.map(|v| v as f32)),
        Target::HdrPeakNits => larp_gpu::hdr::ask_max_nits(value.map(|v| v as f32)),
        Target::HudPlacement => larp_gpu::hud_layout::ask_placement(value.unwrap_or(0.0)),
        Target::HudScale => larp_gpu::hud_layout::ask_scale(value.unwrap_or(1.0)),
        Target::FrameGenerator => larp_gpu::dlssfg::ask_generator(value.map(|v| v as u32)),
        Target::TextureDetail => larp_gpu::cardmem::ask_texture_drop(value.unwrap_or(0.0) as u32),
        Target::NvapiCvv => larp_gpu::nvapi::ask(value.is_some_and(|v| v >= 0.5)),
        Target::FirstPerson => crate::firstperson::set(value == Some(1.0)),
        Target::Vignette => crate::screenfx::set(crate::screenfx::Effect::Vignette, value == Some(0.0)),
        Target::FilmGrain => crate::screenfx::set(crate::screenfx::Effect::FilmGrain, value == Some(0.0)),
        Target::LensFlares => crate::screenfx::set(crate::screenfx::Effect::LensFlares, value == Some(0.0)),
        Target::DepthOfField => crate::clarity::set_depth_of_field(value.is_none_or(|v| v >= 0.5)),
        Target::HeatHaze => crate::clarity::set_heat_haze(value.is_none_or(|v| v >= 0.5)),
        Target::FullReflections => crate::reflections::set(value.is_some_and(|v| v >= 0.5)),
        Target::SunShadowSharpness => crate::sunreach::set(value),
        Target::Fov(view) => crate::fov::set(view, value.map(|v| v as f32)),
        Target::WeatherFix => crate::weather::set(value.map(|v| v >= 0.5)),
        Target::UnlockBrokenSettings => {}
        Target::Language => {
            const LANG_TAGS: [&str; 11] =
                ["en", "de", "fr", "pl", "tr", "zh-CN", "zh-TW", "es", "pt-BR", "ru", "it"];
            let tag = match value {
                Some(v) if v >= 0.0 => LANG_TAGS.get(v as usize).copied(),
                _ => None,
            };
            larp_core::i18n::set_language(tag);
        }
        Target::Field { .. } | Target::OutputSize { .. } => {}
    }
}

fn display_choice(target: Target, text: &str) -> String {
    if target == Target::Language {
        return larp_core::i18n::language_name(text).unwrap_or(text).to_owned();
    }
    let key = match text {
        "off" => Some("menu.choice.off"),
        "on" => Some("menu.choice.on"),
        "low" => Some("menu.choice.low"),
        "medium" => Some("menu.choice.medium"),
        "high" => Some("menu.choice.high"),
        "ultra" => Some("menu.choice.ultra"),
        "custom" => Some("menu.choice.custom"),
        "special" => Some("menu.choice.special"),
        "native" => Some("menu.choice.native"),
        "ultra quality" => Some("menu.choice.ultra_quality"),
        "quality" => Some("menu.choice.quality"),
        "balanced" => Some("menu.choice.balanced"),
        "performance" => Some("menu.choice.performance"),
        "ultra performance" => Some("menu.choice.ultra_performance"),
        "boost" => Some("menu.choice.boost"),
        "full" => Some("menu.choice.full"),
        "1 level down" => Some("menu.choice.1_level_down"),
        "2 levels down" => Some("menu.choice.2_levels_down"),
        "auto" => Some("menu.choice.auto"),
        _ => None,
    };
    key.map_or_else(|| text.to_owned(), |k| larp_core::i18n::text(k).to_owned())
}

/// How one of the layer's own options stands, where it can say: a line
/// for the menu, empty with nothing to say.
fn ours_status(target: Target) -> String {
    match target {
        Target::Reflex => larp_gpu::reflex::status(),
        Target::AntiLag2 => larp_gpu::antilag::status(),
        Target::FrameGeneration => larp_gpu::dlssfg::status(),
        Target::Upscaler | Target::UpscalerScale => larp_gpu::dlss::status(),
        Target::Sharpening => larp_gpu::sharpen::status(),
        Target::Exposure => larp_gpu::planes::exposure_status(),
        Target::HudPlacement | Target::HudScale => String::new(),
        Target::FrameGenerator => larp_gpu::dlssfg::status(),
        Target::TextureDetail => larp_gpu::cardmem::texture_drop_status(),
        Target::NvapiCvv => larp_gpu::nvapi::status(),
        Target::WeatherFix => crate::weather::status(),
        Target::UnlockBrokenSettings => String::new(),
        Target::HdrOutput => larp_gpu::hdr::status(),
        Target::HdrPaperWhite | Target::HdrPeakNits => larp_gpu::hdr::sub_status(),
        Target::FirstPerson => crate::firstperson::status(),
        Target::Vignette | Target::FilmGrain | Target::LensFlares => crate::screenfx::status(),
        Target::DepthOfField => crate::clarity::depth_of_field_status(),
        Target::HeatHaze => crate::clarity::heat_haze_status(),
        Target::FullReflections => crate::reflections::status(),
        Target::SunShadowSharpness => crate::sunreach::status(),
        Target::Fov(_) => crate::fov::status(),
        Target::Language | Target::Field { .. } | Target::OutputSize { .. } => String::new(),
    }
}

pub use extra::{env_chooses, set_by_menu, shader_heap_is};

/// The menu's own file beside the settings file (`menu::menu_file`).
fn menu_path(settings: &Path) -> PathBuf {
    settings.with_file_name("menu_style.ini")
}

/// A settings file's text, decoded as `controls.ini` is
/// (`mouse::decode_controls`): UTF-16 by its byte order mark, else UTF-8
/// with any byte that is not (a code page's accented letter in a comment)
/// replaced, and without a leading byte order mark. Read as strict UTF-8,
/// such a file was refused whole: none of its values was used, and the
/// menu's next change wrote it anew from what it had, nothing.
fn read_text(path: &Path) -> std::io::Result<String> {
    let text = crate::modules::gameinput::mouse::decode_controls(&std::fs::read(path)?);
    Ok(match text.strip_prefix('\u{FEFF}') {
        Some(rest) => rest.to_owned(),
        None => text,
    })
}

/// The menu's own file as key and value.
fn menu_values(settings: &Path) -> std::collections::BTreeMap<String, String> {
    let text = read_text(&menu_path(settings)).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            Some((k.trim().to_owned(), v.trim().to_owned()))
        })
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect()
}

/// A value of the menu's own file beside `settings`.
pub fn menu_value(settings: &Path, key: &str) -> Option<String> {
    menu_values(settings).remove(key)
}

/// The settings file's keys that are the layer's own and no option of the
/// menu: `larp run` reads them before the title starts ([`layer_value`]).
pub const LAYER_KEYS: &[&str] = &["pipeline_cache_dir", "keep_graphics_pipelines"];

/// The value of one of the layer's own keys ([`LAYER_KEYS`]) in the
/// settings file at `settings`, as written (its last line); none without
/// the file or the key.
pub fn layer_value(settings: &Path, key: &str) -> Option<String> {
    let text = read_text(settings).ok()?;
    // A value with a replaced byte (a folder named in a code page) names
    // no folder that is there: as if the key were not written.
    let value = layer_value_in(&text, key)?;
    if value.contains('\u{FFFD}') {
        tracing::warn!(
            "settings: {} `{key}` has a byte that is not text in UTF-8 or UTF-16, so it is not used",
            settings.display()
        );
        return None;
    }
    Some(value)
}

fn layer_value_in(text: &str, key: &str) -> Option<String> {
    let file = file::File::parse(text);
    let mut value = None;
    for e in file.entries() {
        if e.key == key {
            value = Some(e.value.to_owned());
        }
    }
    value
}

#[cfg(test)]
mod layer_tests {
    use super::{LAYER_KEYS, SETTINGS, file, layer_value, layer_value_in, menu_value};

    #[test]
    fn a_layer_key_is_read_as_written_whatever_its_section() {
        let text = "[picture]\nresolution = default\n\n[layer]\npipeline_cache_dir = D:\\larp cache\\pipelines ; mine\n";
        assert_eq!(layer_value_in(text, "pipeline_cache_dir").as_deref(), Some(r"D:\larp cache\pipelines"));
    }

    #[test]
    fn the_last_line_of_a_layer_key_counts_and_a_missing_key_is_none() {
        let text = "pipeline_cache_dir = D:\\a\npipeline_cache_dir = default\n";
        assert_eq!(layer_value_in(text, "pipeline_cache_dir").as_deref(), Some("default"));
        assert_eq!(layer_value_in("[picture]\n", "pipeline_cache_dir"), None);
    }

    /// A settings file saved as UTF-16 (PowerShell 5's `>` and `Out-File`,
    /// Notepad's "Unicode") or with one code-page byte (an accented comment
    /// saved as ANSI) is read, as `controls.ini` is; a value with a byte
    /// that is not UTF-8 is taken as not written.
    #[test]
    fn a_settings_file_that_is_not_utf8_is_read() {
        let dir = std::env::temp_dir().join(format!("larp-settings-text-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let settings = dir.join("settings.ini");
        let utf16 = |text: &str| {
            let mut bytes = vec![0xFF, 0xFE];
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            bytes
        };

        let text = "keep_graphics_pipelines = 0\r\npipeline_cache_dir = D:\\cache\r\n";
        std::fs::write(&settings, utf16(text)).unwrap();
        let from_utf16 = (
            layer_value(&settings, "keep_graphics_pipelines"),
            layer_value(&settings, "pipeline_cache_dir"),
        );

        std::fs::write(&settings, b"; r\xE9glages\npipeline_cache_dir = D:\\cache\n").unwrap();
        let beside_a_code_page_comment = layer_value(&settings, "pipeline_cache_dir");

        std::fs::write(&settings, b"pipeline_cache_dir = D:\\cach\xE9\n").unwrap();
        let a_code_page_path = layer_value(&settings, "pipeline_cache_dir");

        std::fs::write(dir.join("menu_style.ini"), utf16("console = series-s\n")).unwrap();
        let menu = menu_value(&settings, "console");

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(from_utf16, (Some("0".to_owned()), Some(r"D:\cache".to_owned())));
        assert_eq!(beside_a_code_page_comment.as_deref(), Some(r"D:\cache"));
        assert_eq!(a_code_page_path, None);
        assert_eq!(menu.as_deref(), Some("series-s"));
    }

    #[test]
    fn layer_keys_are_no_menu_options_and_the_default_file_has_each() {
        let text = file::default_text();
        for key in LAYER_KEYS {
            assert!(SETTINGS.iter().all(|s| s.key != *key), "{key} is also an option");
            assert_eq!(layer_value_in(&text, key).as_deref(), Some("default"), "{key}");
        }
    }

    #[test]
    fn effective_snapshot_reads_settings_and_env_overrides_without_writes() {
        let text = "[picture]\nupscaler = xess\nupscaler_mode = quality\nframe_generation = 2x\nframe_generator = xess\nframe_rate = 120\nresolution = 2560x1440\nhdr = off\n";
        let snap = super::effective_snapshot_with(text, Some("borderless"), None, |_| None);
        assert_eq!(snap.upscaler, "xess");
        assert_eq!(snap.upscaler_mode.as_deref(), Some("quality"));
        assert!(snap.frame_generation);
        assert_eq!(snap.frame_generation_mode.as_deref(), Some("2x"));
        assert_eq!(snap.frame_generator.as_deref(), Some("xess"));
        assert_eq!(snap.frame_rate, Some(120));
        assert_eq!(snap.resolution.as_deref(), Some("2560x1440"));
        assert_eq!(snap.display_mode, "borderless");
        assert_eq!(snap.hdr, Some(false));

        // Env override wins over file values.
        let env_snap = super::effective_snapshot_with(text, Some("borderless"), Some("windowed"), |def| {
            match def.key {
                "upscaler" => Some(2.0), // fsr
                "frame_generation" => Some(0.0), // off
                _ => None,
            }
        });
        assert_eq!(env_snap.upscaler, "fsr");
        assert!(!env_snap.frame_generation);
        assert_eq!(env_snap.frame_generation_mode, None);
        assert_eq!(env_snap.display_mode, "windowed");

        // Missing file creates zero files/dirs.
        let missing = std::env::temp_dir().join(format!(
            "larp-settings-ro-missing-{}/settings.ini",
            std::process::id()
        ));
        let _ = super::effective_snapshot(Some(&missing));
        assert!(!missing.exists());
        assert!(!missing.parent().unwrap().exists());
    }
}

/// The console chosen in the settings menu for the next start: true for
/// Series S, false for Series X, none if not chosen.
pub fn chosen_console(settings: &Path) -> Option<bool> {
    match menu_value(settings, "console")?.as_str() {
        "series-s" => Some(true),
        "series-x" => Some(false),
        _ => None,
    }
}

/// Read-only snapshot of in-effect non-secret display/upscaler settings for
/// `--port-info` (VIrage #181 v1). Never writes files or logs to stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub upscaler: String,
    pub upscaler_mode: Option<String>,
    pub frame_generation: bool,
    pub frame_generation_mode: Option<String>,
    pub frame_generator: Option<String>,
    pub frame_rate: Option<u32>,
    pub resolution: Option<String>,
    pub display_mode: String,
    pub hdr: Option<bool>,
    pub sync_interval: Option<u32>,
}

/// Resolves in-effect non-secret settings strictly read-only from `settings.ini`,
/// `menu_style.ini`, and active environment overrides. Never creates files.
pub fn effective_snapshot(settings_path: Option<&Path>) -> EffectiveSettings {
    let text = settings_path
        .and_then(|p| read_text(p).ok())
        .unwrap_or_default();
    let menu_display_mode = settings_path.and_then(|p| menu_value(p, "display_mode"));
    let env_display_mode = larp_game::settings::STARTS
        .iter()
        .find(|s| s.key == "display_mode")
        .and_then(|s| s.first)
        .and_then(|var| std::env::var(var).ok());
    effective_snapshot_with(&text, menu_display_mode.as_deref(), env_display_mode.as_deref(), |def| {
        env(def).map(|(_, v)| v)
    })
}

fn effective_snapshot_with(
    text: &str,
    menu_display_mode: Option<&str>,
    env_display_mode: Option<&str>,
    env_override: impl Fn(&Setting) -> Option<f64>,
) -> EffectiveSettings {
    let parsed_file = file::File::parse(text);
    let mut file_picks: Vec<Pick> = vec![None; SETTINGS.len()];
    for e in parsed_file.entries() {
        if LAYER_KEYS.contains(&e.key) {
            continue;
        }
        if let Some(idx) = SETTINGS.iter().position(|s| s.key == e.key)
            && let Some(pick) = parse(&SETTINGS[idx], e.value)
        {
            file_picks[idx] = pick;
        }
    }

    let value_of = |key: &str| -> Option<(&'static Setting, f64)> {
        let idx = SETTINGS.iter().position(|s| s.key == key)?;
        let def = &SETTINGS[idx];
        let val = env_override(def).or_else(|| file_picks[idx].map(|i| def.choices[i].value))?;
        Some((def, val))
    };

    let choice_text = |def: &'static Setting, val: f64| -> Option<&'static str> {
        def.choices
            .iter()
            .find(|c| (c.value - val).abs() < 1e-4)
            .map(|c| c.text)
    };

    let upscaler = match value_of("upscaler") {
        Some((def, val)) => choice_text(def, val).unwrap_or("auto").to_owned(),
        None => "auto".to_owned(),
    };

    let upscaler_mode = match value_of("upscaler_mode") {
        Some((def, val)) => Some(
            choice_text(def, val)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{val:.3}")),
        ),
        None if upscaler != "off" => Some("performance".to_owned()),
        None => None,
    };

    let (frame_generation, frame_generation_mode) = match value_of("frame_generation") {
        Some((def, val)) if val >= 0.5 => {
            let mode = choice_text(def, val).map(str::to_owned);
            (true, mode)
        }
        _ => (false, None),
    };

    let frame_generator = match value_of("frame_generator") {
        Some((def, val)) if val >= 0.5 => choice_text(def, val).map(str::to_owned),
        _ => None,
    };

    let frame_rate = value_of("frame_rate").map(|(_, v)| v.round() as u32);

    let resolution = value_of("resolution").map(|(_, v)| {
        let (w, h) = size_of(v);
        format!("{w}x{h}")
    });

    let normalize_display_mode = |raw: &str| -> Option<&'static str> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "borderless" => Some("borderless"),
            "fullscreen" => Some("fullscreen"),
            "windowed" => Some("windowed"),
            _ => None,
        }
    };
    let display_mode = env_display_mode
        .and_then(normalize_display_mode)
        .or_else(|| menu_display_mode.and_then(normalize_display_mode))
        .unwrap_or("windowed")
        .to_owned();

    let hdr = value_of("hdr").map(|(_, v)| v >= 0.5);
    let sync_interval = value_of(SYNC_INTERVAL_KEY).map(|(_, v)| (v.round() as u32).clamp(1, 4));

    EffectiveSettings {
        upscaler,
        upscaler_mode,
        frame_generation,
        frame_generation_mode,
        frame_generator,
        frame_rate,
        resolution,
        display_mode,
        hdr,
        sync_interval,
    }
}

static CONSOLE_FROM_COMMAND_LINE: AtomicBool = AtomicBool::new(false);

/// Whether the command line chose the console (the menu's choice is then
/// not used).
pub fn console_from_command_line(given: bool) {
    CONSOLE_FROM_COMMAND_LINE.store(given, Ordering::Relaxed);
}

/// Writes the file's text, through a new file put in its place.
fn save(path: &Path, text: &str) -> std::io::Result<()> {
    let new = path.with_extension("ini.new");
    std::fs::write(&new, text)?;
    std::fs::rename(&new, path)
}

/// Reads the settings file at `path`, writing it with its defaults first
/// if there is none, and says in the log what it changes. Call before the
/// title runs.
/// Returns the explicitly requested output resolution `(width, height)` from
/// `LARP_RESOLUTION` or `settings.ini`, or `None` when left at default.
pub fn requested_resolution() -> Option<(u32, u32)> {
    let guard = state();
    let s = guard.as_ref()?;
    for o in &s.opts {
        if matches!(o.def.target, Target::OutputSize { .. }) {
            let val = o
                .env
                .as_ref()
                .map(|(_, v)| *v)
                .or_else(|| o.running.map(|i| o.def.choices[i].value));
            if let Some(v) = val {
                return Some(size_of(v));
            }
        }
    }
    None
}

pub fn load(path: PathBuf) {
    FRESH.store(false, Ordering::Relaxed);
    let text = match read_text(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let text = file::default_text();
            FRESH.store(true, Ordering::Relaxed);
            match save(&path, &text) {
                Ok(()) => larp_core::out::println!(
                    "settings       {} written with its defaults",
                    path.display()
                ),
                Err(e) => tracing::warn!(
                    "settings: {} not written ({e}), the defaults are used",
                    path.display()
                ),
            }
            text
        }
        Err(e) => {
            tracing::warn!(
                "settings: {} not read ({e}), the defaults are used",
                path.display()
            );
            String::new()
        }
    };
    // Read lossily: a menu change saves the file as UTF-8, and such a byte
    // stays U+FFFD from then on, so say where it is while it can be fixed.
    for (i, line) in text.lines().enumerate() {
        if line.contains('\u{FFFD}') {
            tracing::warn!(
                "settings: {} line {}: a byte that is not text in UTF-8 or UTF-16, read as U+FFFD (a change in the menu saves it that way)",
                path.display(),
                i + 1
            );
        }
    }
    let file = file::File::parse(&text);
    let mut opts: Vec<Opt> = SETTINGS
        .iter()
        .map(|def| Opt {
            def,
            wanted: None,
            running: None,
            queued: None,
            title: None,
            env: env(def),
        })
        .collect();
    for line in file.strays() {
        tracing::warn!(
            "settings: {} line {line}: not a `key = value` line, ignored",
            path.display()
        );
    }
    for e in file.entries() {
        // Read by `larp run` before the title starts.
        if LAYER_KEYS.contains(&e.key) {
            continue;
        }
        let Some(o) = opts.iter_mut().find(|o| o.def.key == e.key) else {
            tracing::warn!(
                "settings: {} line {}: unknown key `{}`, ignored",
                path.display(),
                e.line,
                e.key
            );
            continue;
        };
        match parse(o.def, e.value) {
            Some(pick) => o.wanted = pick,
            None => tracing::warn!(
                "settings: {} line {}: `{}` is not a value of {} ({}), ignored",
                path.display(),
                e.line,
                e.value,
                e.key,
                file::values(o.def)
            ),
        }
    }
    for o in &mut opts {
        o.running = o.wanted;
        if o.def.key == SYNC_INTERVAL_KEY {
            apply_host_sync_interval(o.written());
        }
        if o.def.target != Target::Language || o.written().is_some() {
            ours(o.def.target, o.written());
        }
    }
    let set: Vec<String> = opts
        .iter()
        .filter(|o| o.wanted.is_some())
        .map(|o| format!("{}={}", o.def.key, o.text(o.wanted)))
        .collect();
    let fixed: Vec<String> = opts
        .iter()
        .filter_map(|o| {
            o.env
                .as_ref()
                .map(|(t, _)| format!("{}={t} ({})", o.def.key, o.def.env.unwrap_or_default()))
        })
        .collect();
    larp_core::out::println!(
        "settings       {}: {}{}",
        path.display(),
        if set.is_empty() {
            "every option at default (the title's own values)".to_owned()
        } else {
            format!(
                "{} of {} options set: {}",
                set.len(),
                opts.len(),
                set.join(", ")
            )
        },
        if fixed.is_empty() {
            String::new()
        } else {
            format!("; fixed by the environment: {}", fixed.join(", "))
        }
    );
    for o in opts.iter().filter(|o| matches!(o.def.target, Target::OutputSize { .. })) {
        // What a message may tell a player to pick (`larp_gpu`'s frame
        // generation size warning).
        let offered: Vec<(u32, u32)> = o.def.choices.iter().map(|c| size_of(c.value)).collect();
        larp_gpu::set_output_sizes(&offered);
        if let Some(value) = o.written() {
            let (width, height) = size_of(value);
            larp_gpu::set_present_size(width, height);
        }
        let given = match (&o.env, o.running) {
            (Some((_, v)), _) => format!("{} from {}", o.number(*v), o.def.env.unwrap_or_default()),
            (None, Some(i)) => format!("{} from {}", o.def.choices[i].text, path.display()),
            (None, None) => "the title's own, its saved setting".to_owned(),
        };
        larp_core::out::println!("resolution     the title's output size this run: {given}");
    }
    crate::modules::gameinput::set_touchpad_click_enabled(
        menu_value(&path, "ds_touchpad_click").as_deref() != Some("0"),
    );
    let config_gen = reset_menu_runtime_state();
    let mut menu = menu::Menu::default();
    menu.config_gen = config_gen;
    *state() = Some(State {
        path,
        file,
        opts,
        menu,
        manager: None,
        live: false,
        applied: false,
    });
    larp_gpu::on_alt_enter(alt_enter_switched);
    #[cfg(windows)]
    {
        larp_gpu::on_presenter_message(Some(
            crate::modules::gameinput::mouse::handle_window_message,
        ));
    }
}

/// Alt+Enter switched the window, on the window's thread (`larp_gpu::on_alt_enter`).
fn alt_enter_switched(borderless: bool) {
    if let Some(s) = state().as_mut() {
        extra::alt_enter_switched(s, borderless);
    }
}

/// The title's settings manager is hooked: its apply always, its update's
/// condition if `live` (else every change waits for the next start).
pub fn hooked(manager: &'static SettingsManager, live: bool) {
    LIVE.store(live, Ordering::Relaxed);
    if let Some(s) = state().as_mut() {
        s.manager = Some(manager);
        s.live = live;
    }
    #[cfg(feature = "diagnostics")]
    if live {
        let _ = count::TABLE.set(manager);
        larp_gpu::on_report(count::report);
    }
}

/// Whether the title's update's condition is hooked: a change made while
/// the title runs takes effect at once, and [`asking`] (with the LOD
/// scale's hold in it) runs every frame.
pub fn live() -> bool {
    LIVE.load(Ordering::Relaxed)
}

/// Where the title keeps its world LOD scale, in the image
/// (`larp_game::hooks::LodScale`).
pub fn lod_scale_at(at: usize) {
    LOD_SCALE_AT.store(at, Ordering::Relaxed);
}

/// The value the [`LOD_KEY`] option asks this run for, `None` for the
/// title's own: as much of it as the hold needs (`0` = nothing asked).
fn lod_want(want: Option<f64>) {
    LOD_WANT.store(want.map_or(0, |v| (v as f32).to_bits()), Ordering::Relaxed);
}

/// One look at the title's world LOD scale and its correction: the value
/// found before the write, when it wrote. Nothing is touched while nothing
/// is asked for, and an equal value is not written again.
fn lod_hold(want: u32, at: usize) -> Option<u32> {
    if want == 0 || at == 0 {
        return None;
    }
    // SAFETY: the global the table names, in the image at `at` (the caller
    // stored the table's RVA plus the base, before the title ran): a f32,
    // read and written here as the u32 the title's own store makes it.
    let was = unsafe { (at as *const u32).read_volatile() };
    if was == want {
        return None;
    }
    // SAFETY: as above; the same width and alignment the title stores it
    // with.
    unsafe { (at as *mut u32).write_volatile(want) };
    Some(was)
}

/// Whether a correction may be said: sixteen lines a run, then silence.
fn lod_say(said: &AtomicU8) -> bool {
    let n = said.load(Ordering::Relaxed);
    if n >= 16 {
        return false;
    }
    said.store(n + 1, Ordering::Relaxed);
    true
}

/// One hold of the title's world LOD scale: what the [`LOD_KEY`] option
/// asked for is put back whenever the title has replaced it (its LOD
/// start-up stores 1.0 at +0x1df504d, a subsystem init 0.0 at +0x5c7c855,
/// and the per-frame consumer divides by it, so 0.0 is worse than 1.0).
///
/// Called at the entry of the settings manager update's condition, which
/// the title asks every frame in the world, so the correction lands before
/// the next frame; from a thread's loop when that condition is not watched
/// (no hook of it in this build).
pub fn lod_scale_once() {
    let want = LOD_WANT.load(Ordering::Relaxed);
    let Some(was) = lod_hold(want, LOD_SCALE_AT.load(Ordering::Relaxed)) else {
        return;
    };
    if lod_say(&LOD_SAID) {
        tracing::info!(
            "settings: object detail distance put back to {} (the title's LOD start-up stored {})",
            f32::from_bits(want),
            f32::from_bits(was)
        );
    }
}

/// Diagnostics: what the hooks of the manager's update and of its condition
/// saw since the last report, so a run's log says whether a change made in
/// the menu was given, held by a flag of the manager ([`asking`] gives
/// nothing while either is set), and committed by an update.
#[cfg(feature = "diagnostics")]
mod count {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use larp_game::hooks::SettingsManager;

    /// The manager's offsets, read at every entry without the state's lock.
    pub(super) static TABLE: OnceLock<&'static SettingsManager> = OnceLock::new();
    /// Updates entered, and times the update's condition was asked.
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static ASKED: AtomicU64 = AtomicU64::new(0);
    /// Of them, with the pending flag set and with the restart flag set at
    /// entry, whether or not a change of ours waited.
    static PENDING: AtomicU64 = AtomicU64::new(0);
    static RESTART: AtomicU64 = AtomicU64::new(0);
    /// Of them, with a change of ours waiting, and of those held by a flag.
    static WAITING: AtomicU64 = AtomicU64::new(0);
    static HELD: AtomicU64 = AtomicU64::new(0);
    /// Sets of ours given, and of those the title took as no change.
    static GIVEN: AtomicU64 = AtomicU64::new(0);
    static UNCHANGED: AtomicU64 = AtomicU64::new(0);

    /// At the update's entry.
    ///
    /// # Safety
    /// As [`super::updating`].
    pub(super) unsafe fn entered(manager: usize) {
        CALLS.fetch_add(1, Relaxed);
        let Some(m) = TABLE.get() else { return };
        // SAFETY: the manager's flag bytes (the caller; offsets of the table).
        let (pending, restart) = unsafe {
            (
                ((manager + m.pending_flag_at) as *const u8).read() != 0,
                ((manager + m.restart_flag_at) as *const u8).read() != 0,
            )
        };
        PENDING.fetch_add(u64::from(pending), Relaxed);
        RESTART.fetch_add(u64::from(restart), Relaxed);
    }

    pub(super) fn asked() {
        ASKED.fetch_add(1, Relaxed);
    }

    pub(super) fn waiting() {
        WAITING.fetch_add(1, Relaxed);
    }

    pub(super) fn held() {
        HELD.fetch_add(1, Relaxed);
    }

    pub(super) fn given(changed: bool) {
        GIVEN.fetch_add(1, Relaxed);
        UNCHANGED.fetch_add(u64::from(!changed), Relaxed);
    }

    /// The report's line: when the update ran or a change of ours waits.
    pub(super) fn report() {
        let take = |c: &AtomicU64| c.swap(0, Relaxed);
        let (calls, asked) = (take(&CALLS), take(&ASKED));
        let (pending, restart) = (take(&PENDING), take(&RESTART));
        let (waiting, held) = (take(&WAITING), take(&HELD));
        let (given, unchanged) = (take(&GIVEN), take(&UNCHANGED));
        let queued = super::QUEUED.load(Relaxed);
        if calls == 0 && given == 0 && !queued {
            return;
        }
        tracing::debug!(
            "settings manager's update since the last report: {calls} calls, at entry the pending flag set in \
             {pending} and the restart flag in {restart}; its condition asked {asked} times, {waiting} with a \
             change of ours waiting, {held} of them held by a flag; {given} sets given ({unchanged} taken as no \
             change); a change of ours waiting now: {}",
            if queued { "yes" } else { "no" }
        );
    }
}

/// Reads a field of a settings block.
///
/// # Safety
/// `block` must be a settings block of [`BLOCK_SIZE`] bytes.
unsafe fn read(block: *const u8, at: usize, kind: Kind) -> f64 {
    // SAFETY: inside the block, by the caller and the table.
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => f64::from(p.read()),
            Kind::U32 => f64::from(p.cast::<u32>().read_unaligned()),
            Kind::I32 => f64::from(p.cast::<i32>().read_unaligned()),
            Kind::F32 => f64::from(p.cast::<f32>().read_unaligned()),
        }
    }
}

/// Writes a field of a settings block.
///
/// # Safety
/// As [`read`], and the block writable.
unsafe fn write(block: *mut u8, at: usize, kind: Kind, v: f64) {
    // SAFETY: inside the block, by the caller and the table.
    unsafe {
        let p = block.add(at);
        match kind {
            Kind::Bool => p.write(u8::from(v != 0.0)),
            Kind::U32 => p.cast::<u32>().write_unaligned(v as u32),
            Kind::I32 => p.cast::<i32>().write_unaligned(v as i32),
            Kind::F32 => p.cast::<f32>().write_unaligned(v as f32),
        }
    }
}

/// The value an option has in a settings block; `None` for one of the
/// layer's own options.
///
/// # Safety
/// As [`read`].
unsafe fn get(block: *const u8, target: Target) -> Option<f64> {
    // SAFETY: the caller's block; the offsets lie inside it (the table).
    unsafe {
        match target {
            Target::Field { at, kind } => Some(read(block, at, kind)),
            Target::OutputSize { width_at, height_at } => Some(size(
                read(block, width_at, Kind::U32) as u32,
                read(block, height_at, Kind::U32) as u32,
            )),
            Target::UpscalerScale
            | Target::Reflex
            | Target::AntiLag2
            | Target::Upscaler
            | Target::Sharpening
            | Target::HudPlacement
            | Target::HudScale
            | Target::Exposure
            | Target::FrameGeneration
            | Target::FrameGenerator
            | Target::TextureDetail
            | Target::WeatherFix
            | Target::UnlockBrokenSettings
            | Target::NvapiCvv
            | Target::FirstPerson
            | Target::Vignette
            | Target::FilmGrain
            | Target::LensFlares
            | Target::DepthOfField
            | Target::HeatHaze
            | Target::FullReflections
            | Target::SunShadowSharpness
            | Target::HdrOutput
            | Target::HdrPaperWhite
            | Target::HdrPeakNits
            | Target::Fov(_)
            | Target::Language => None,
        }
    }
}

/// Puts an option's value into a settings block; nothing for one of the
/// layer's own options.
///
/// # Safety
/// As [`write`].
unsafe fn put(block: *mut u8, target: Target, v: f64) {
    // SAFETY: the caller's block; the offsets lie inside it (the table).
    unsafe {
        match target {
            Target::Field { at, kind } => write(block, at, kind, v),
            Target::OutputSize { width_at, height_at } => {
                let (w, h) = size_of(v);
                write(block, width_at, Kind::U32, f64::from(w));
                write(block, height_at, Kind::U32, f64::from(h));
                // When rendering below 4K (e.g. 2560x1440 or 1920x1080 on Series X), enable
                // the title's legacy 4K UI layout flag (+0x638) and size (+0x63C/+0x640) so
                // HUD/menus scale properly and match the patched UI memory pool (Issues #7, #14).
                if (w, h) != (3840, 2160) {
                    write(block, 0x638, Kind::Bool, 1.0);
                    let active = if larp_gpu::hud_layout::virtual_hud() {
                        larp_gpu::hud_layout::active_virtual_size()
                    } else {
                        None
                    };
                    let legacy = legacy_ui_size(active);
                    write(block, 0x63C, Kind::U32, f64::from(legacy.0));
                    write(block, 0x640, Kind::U32, f64::from(legacy.1));
                }
            }
            Target::UpscalerScale
            | Target::Reflex
            | Target::AntiLag2
            | Target::Upscaler
            | Target::Sharpening
            | Target::HudPlacement
            | Target::HudScale
            | Target::Exposure
            | Target::FrameGeneration
            | Target::FrameGenerator
            | Target::TextureDetail
            | Target::WeatherFix
            | Target::UnlockBrokenSettings
            | Target::NvapiCvv
            | Target::FirstPerson
            | Target::Vignette
            | Target::FilmGrain
            | Target::LensFlares
            | Target::DepthOfField
            | Target::HeatHaze
            | Target::FullReflections
            | Target::SunShadowSharpness
            | Target::HdrOutput
            | Target::HdrPaperWhite
            | Target::HdrPeakNits
            | Target::Fov(_)
            | Target::Language => {}
        }
    }
}

/// At the entry of `frame_settings_mgr_apply(manager, block, flag)`: our
/// values into `block`, which the title is about to make current; the
/// title's own values read from it first where ours are not in it.
///
/// # Safety
/// `block` must be the title's settings block, [`BLOCK_SIZE`] bytes,
/// writable, and not read by another thread meanwhile.
/// Adaptive `texture_upgrades_a_frame` (`+0x560`) when the user leaves
/// `texture_upgrades_a_frame` at `default` (`None`):
/// - `texture_detail = 2 levels down` (`drop >= 2`) -> `20` (1/16 mip size, 4x faster pop-in)
/// - `texture_detail = 1 level down` (`drop == 1`) -> `10` (1/4 mip size, 2x faster pop-in)
/// - `texture_detail = full` (`drop == 0`) -> `None` (preserve title default `5`)
/// Any explicit user or environment override of `texture_upgrades_a_frame` always wins.
pub(super) const fn auto_texture_upgrades_for_drop(drop: u32) -> Option<f64> {
    match drop {
        0 => None,
        1 => Some(10.0),
        _ => Some(20.0),
    }
}

fn current_texture_drop(opts: &[Opt]) -> u32 {
    opts.iter()
        .find(|o| o.def.target == Target::TextureDetail)
        .and_then(|o| o.written())
        .map_or(0, |v| v.max(0.0) as u32)
}

pub unsafe fn applying(block: *mut u8) {
    // In-game Vibration & Haptics Strength (`+0x230`, 0..=10): mute GameInput
    // motors, DualSense triggers, and PadHaptics audio when set to 0.
    if 0x230 + std::mem::size_of::<u32>() <= BLOCK_SIZE {
        // SAFETY: `block` is `BLOCK_SIZE` bytes of readable title settings.
        let strength = unsafe { block.add(0x230).cast::<u32>().read_unaligned() };
        crate::modules::gameinput::set_feedback_strength(strength);
    }
    let mut guard = state();
    let Some(s) = guard.as_mut() else { return };
    let first = !s.applied;
    s.applied = true;
    let unlock = unlocked(&s.opts);
    let tex_drop = current_texture_drop(&s.opts);
    let mut low = 0;
    let mut ours = Vec::new();
    let mut own = Vec::new();
    for o in &mut s.opts {
        if o.def.key == LOD_KEY {
            lod_want(o.written());
        }
        if o.def.key == SYNC_INTERVAL_KEY {
            apply_host_sync_interval(o.written());
        }
        // SAFETY: the caller's block.
        let Some(was) = (unsafe { get(block, o.def.target) }) else {
            continue;
        };
        if first {
            own.push((o.def.key, o.number(was)));
            o.title = Some(was);
        }
        let key = o.def.key;
        let requested = if key == "texture_upgrades_a_frame" {
            o.written().or_else(|| auto_texture_upgrades_for_drop(tex_drop))
        } else {
            o.written()
        };
        let value = if !first && RT_CYCLE.load(Ordering::Relaxed) == 1 && cycling(o) {
            o.title.unwrap_or(was)
        } else {
            requested.unwrap_or(was)
        };
        let applied = effective(o, value, unlock);
        if first {
            if key == "rt_local_shadows" {
                RT_LOCAL_BOOT.store(if applied <= 0.0 { 1 } else { 2 }, Ordering::Relaxed);
            }
            if applied == 0.0 && applied < guarded(key, was, was, unlock, 0) {
                low |= cycle_bit(key);
            }
        }
        if requested.is_none() && applied == was {
            // A later block may already contain our clamp. Keep the original
            // baseline for reset, the boot cycle, and unlocking in F10.
            if visual_limit(key, was).is_none() && cycle_bit(key) == 0 && key != "rt_local_shadows" {
                o.title = Some(was);
            }
            continue;
        }
        // SAFETY: as above, and writable (the caller).
        unsafe { put(block, o.def.target, applied) };
        if first {
            ours.push(format!("{} {} (the title's {})", key, o.number(applied), o.number(was)));
        }
        if o.def.env == Some("LARP_FRAME_RATE") && o.env.is_some() && was != applied {
            larp_core::out::println!(
                "frame rate     the title's settings held a cap of {was} frames a second: made {applied} (LARP_FRAME_RATE)"
            );
        }
    }
    if first {
        RT_BOOT_LOW.store(low, Ordering::Relaxed);
        RT_CYCLE.store(if low == 0 { 2 } else { 0 }, Ordering::Release);
    }
    // The cap now in the block, ours or the title's: the frame clock's.
    for o in s.opts.iter().filter(|o| o.def.key == "frame_rate") {
        // SAFETY: the caller's block.
        if let Some(cap) = unsafe { get(block, o.def.target) } {
            larp_gpu::frame::set_cap(cap as u32);
        }
    }
    if first {
        larp_core::out::println!(
            "settings       the title's first settings apply: {}",
            if ours.is_empty() {
                "nothing of ours in it".to_owned()
            } else {
                format!("ours put in: {}", ours.join(", "))
            }
        );
        larp_core::out::println!("{}", title_values_line(&own));
    }
}

/// The line of the title's own value of every option at its first apply,
/// `key=value` in the options' order, for a launcher to show as "the
/// game's value". The separator is `", "`; a choice word may hold spaces
/// ("ultra performance") but none holds the separator, so a reader splits
/// on it.
fn title_values_line(pairs: &[(&str, String)]) -> String {
    let list: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("settings       the title's own values: {}", list.join(", "))
}

/// At the entry of `frame_settings_mgr_update(manager)`, in a diagnostics
/// build: counted.
///
/// # Safety
/// `manager` must be the title's settings manager.
#[cfg(feature = "diagnostics")]
pub unsafe fn updating(manager: usize) {
    // SAFETY: the caller's.
    unsafe { count::entered(manager) };
}

/// At the entry of `frame_settings_mgr_needs_update(manager)`: a change
/// waiting to take effect in this run goes to the manager's set in a copy
/// of its current block, unless the manager holds a pending or a
/// restart-pending block of its own (then at a later frame).
///
/// The place is the title's: the manager's update is a node of a job
/// graph the title begins every frame, and this function is the node's
/// condition. With the settings file idle and nothing pending it answers
/// no and the update is not entered, which is every frame of the world;
/// the update itself is no place to hand a change over. The condition is
/// asked every frame, after the frame before's run of the graph was waited
/// for and before this one's update can be queued, so the set races with
/// no update, and its answer then has the pending flag the set raised:
/// the update commits the change in the same frame. A change of the
/// restart list needs no update (`larp_game::settings::When::Reset`).
///
/// The frame's ask is also where the world LOD scale is held
/// ([`lod_scale_once`]): every frame, whichever way the hand-over ends, so
/// a frame that hands nothing over still corrects the scale the title's
/// LOD start-up or its subsystem init has replaced; and after it, so the
/// frame that hands over a change of [`LOD_KEY`] holds the new value, not
/// the one it replaces.
///
/// # Safety
/// `manager` must be the title's settings manager, at the entry of its
/// update's condition.
pub unsafe fn asking(manager: usize) {
    // SAFETY: the caller's.
    unsafe { hand_over(manager) };
    lod_scale_once();
}

/// [`asking`]'s hand-over of a waiting change to the manager's set.
///
/// # Safety
/// As [`asking`].
unsafe fn hand_over(manager: usize) {
    #[cfg(feature = "diagnostics")]
    count::asked();
    let cycle = rt_boot_cycle();
    if cycle.is_none() && !QUEUED.load(Ordering::Acquire) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    count::waiting();
    // Match menu::change so a new reset cannot sneak past the debounce check.
    let mut guard = state();
    let last_reset = *RESET_PICKED.lock().unwrap_or_else(|e| e.into_inner());
    if resting(last_reset, std::time::Instant::now()) {
        return;
    }
    let Some(s) = guard.as_mut() else { return };
    let Some(m) = s.manager else { return };
    // SAFETY: the manager's flag bytes (the caller; offsets of the table).
    let busy = unsafe {
        ((manager + m.pending_flag_at) as *const u8).read() != 0
            || ((manager + m.restart_flag_at) as *const u8).read() != 0
    };
    if busy {
        #[cfg(feature = "diagnostics")]
        count::held();
        return;
    }
    // Aligned as the title's own blocks; a copy the title only reads.
    let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: the manager's current block, BLOCK_SIZE bytes; written only
    // on this thread (by the apply).
    unsafe {
        std::ptr::copy_nonoverlapping((manager + m.current_at) as *const u8, block, BLOCK_SIZE)
    };
    let mut given = Vec::new();
    let unlock = unlocked(&s.opts);
    let tex_drop = current_texture_drop(&s.opts);
    if let Some(step) = cycle {
        RT_CYCLE_FRAME.store(larp_gpu::frame::current(), Ordering::Relaxed);
        RT_CYCLE.store(step, Ordering::Release);
    }
    for o in &mut s.opts {
        if let Some(pick) = o.queued.take() {
            o.running = pick;
            // A newer menu choice supersedes the boot-time request.
            RT_BOOT_LOW.fetch_and(!cycle_bit(o.def.key), Ordering::Relaxed);
        } else if cycle.is_none() || !cycling(o) {
            continue;
        }
        // The hold follows the change now: the set may take it as no change
        // (the title's block already held that value), and then no apply
        // ([`applying`]) follows to update it, e.g. `1` to `default` with the
        // title's own `1`.
        if o.def.key == LOD_KEY {
            lod_want(o.written());
        }
        let wanted = o.written().or_else(|| {
            (o.def.key == "texture_upgrades_a_frame")
                .then(|| auto_texture_upgrades_for_drop(tex_drop))
                .flatten()
        });
        if o.def.target.in_block()
            && let Some(value) = (if cycle == Some(1) && cycling(o) {
                o.title
            } else {
                wanted.or(o.title)
            })
        {
            let v = effective(o, value, unlock);
            // SAFETY: our copy, BLOCK_SIZE bytes.
            unsafe { put(block, o.def.target, v) };
            given.push(format!("{}={}", o.def.key, o.number(v)));
        }
    }
    QUEUED.store(false, Ordering::Release);
    drop(guard);
    if given.is_empty() {
        return;
    }
    // SAFETY: the manager's vtable and its set slot (the table); the set
    // reads the copy (frame_settings_copy into its pending block) and does
    // not keep it.
    let changed = unsafe {
        let vtable = *(manager as *const usize);
        let set: extern "system" fn(usize, usize) -> u8 =
            std::mem::transmute(*((vtable + m.set_slot) as *const usize));
        set(manager, block as usize)
    };
    #[cfg(feature = "diagnostics")]
    count::given(changed & 1 != 0);
    larp_core::out::println!(
        "settings       given at once to the title's settings manager ({}): {}{}",
        thread(),
        given.join(", "),
        if changed & 1 != 0 {
            ""
        } else {
            "; it took no change"
        }
    );
    drop(copy);
}

/// Resolves the legacy UI surface size (`+0x63C/+0x640`) for sub-4K outputs.
/// Only uses a virtual HUD layout when `ultrawide_output` actually installed one;
/// standard sub-4K Series X/S outputs (`2560x1440`, `1920x1080`, `1664x936`, `1280x720`)
/// use `(3840, 2160)` to match the patched UI memory pool.
fn legacy_ui_size(active_virtual: Option<(u32, u32)>) -> (u32, u32) {
    active_virtual.unwrap_or((3840, 2160))
}

/// The calling thread, for the log.
fn thread() -> String {
    // SAFETY: a plain query.
    let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    format!("thread {id}")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use larp_game::settings::{BLOCK_SIZE, SETTINGS, Setting, Target, size_of};

    use super::{
        LOD_KEY, LOD_SCALE_AT, LOD_WANT, Opt, Pick, QUEUED, State, applying, asking, env,
        env_values, file, get, legacy_ui_size, lod_hold, lod_say, menu, parse, put, state,
        test_globals,
    };

    #[test]
    fn output_size_parses_exact_and_shorthand_presets() {
        let res = SETTINGS
            .iter()
            .find(|s| matches!(s.target, Target::OutputSize { .. }))
            .expect("resolution setting exists");
        let parsed_dims = |raw: &str| {
            parse(res, raw)
                .flatten()
                .map(|idx| size_of(res.choices[idx].value))
        };
        assert_eq!(parsed_dims("2560x1440"), Some((2560, 1440)));
        assert_eq!(parsed_dims("1440p"), Some((2560, 1440)));
        assert_eq!(parsed_dims("1080P"), Some((1920, 1080)));
        assert_eq!(parsed_dims("936p"), Some((1664, 936)));
        assert_eq!(parsed_dims("720p"), Some((1280, 720)));
        assert_eq!(parsed_dims("4k"), Some((3840, 2160)));
        assert_eq!(parsed_dims("2160p"), Some((3840, 2160)));
        assert_eq!(parse(res, "default"), Some(None));
        assert_eq!(parse(res, "800x600"), None);
    }

    #[test]
    fn legacy_ui_size_only_uses_active_virtual_hud() {
        assert_eq!(legacy_ui_size(None), (3840, 2160));
        assert_eq!(legacy_ui_size(Some((5160, 2160))), (5160, 2160));
    }

    /// The hold writes only when the title's value differs from what was
    /// asked for: a correction says its line once, an equal value and a run
    /// with nothing asked for are silent, and the log stops at sixteen.
    #[test]
    fn the_lod_hold_corrects_only_a_differing_value_and_says_it_sixteen_times() {
        let mut cell = 1.0f32.to_bits();
        let at = std::ptr::addr_of_mut!(cell) as usize;
        let read = || unsafe { (at as *const u32).read_volatile() };
        // The title's LOD start-up stored 1.0: the asked 2.0 goes back, once.
        assert_eq!(lod_hold(2.0f32.to_bits(), at), Some(1.0f32.to_bits()));
        assert_eq!(f32::from_bits(read()), 2.0);
        // Already the asked value: nothing written, nothing said.
        assert_eq!(lod_hold(2.0f32.to_bits(), at), None);
        // Nothing asked for: the title's own value stays as it is.
        assert_eq!(lod_hold(0, at), None);
        assert_eq!(f32::from_bits(read()), 2.0);
        // No global installed yet: nothing.
        assert_eq!(lod_hold(2.0f32.to_bits(), 0), None);
        let said = std::sync::atomic::AtomicU8::new(0);
        for i in 0..16 {
            assert!(lod_say(&said), "line {i}");
        }
        assert_eq!(said.load(Ordering::Relaxed), 16);
        assert!(!lod_say(&said), "sixteen lines a run");
        assert_eq!(said.load(Ordering::Relaxed), 16);
    }

    /// The line of the title's own values: `key=value`, in order, split on
    /// `", "`.
    #[test]
    fn title_values_line_lists_every_pair_in_order() {
        let pairs = [
            ("taa", "high".to_owned()),
            ("resolution", "2560x1440".to_owned()),
            ("upscaler", "ultra performance".to_owned()),
        ];
        assert_eq!(
            super::title_values_line(&pairs),
            "settings       the title's own values: taa=high, resolution=2560x1440, upscaler=ultra performance"
        );
        assert!(super::title_values_line(&[]).ends_with("values: "));
    }

    /// The option the LOD hold follows, and the index of its choice `text`.
    fn lod_setting() -> &'static Setting {
        SETTINGS.iter().find(|s| s.key == LOD_KEY).expect("the LOD hold's option exists")
    }

    fn lod_choice(text: &str) -> usize {
        lod_setting().choices.iter().position(|c| c.text == text).expect("a choice of it")
    }

    fn lod_opt(pick: Pick) -> Opt {
        Opt {
            def: lod_setting(),
            wanted: pick,
            running: pick,
            queued: None,
            title: None,
            env: None,
        }
    }

    fn install(opts: Vec<Opt>, manager: Option<&'static larp_game::hooks::SettingsManager>) {
        *state() = Some(State {
            path: PathBuf::new(),
            file: file::File::parse(""),
            opts,
            menu: menu::Menu::default(),
            manager,
            live: manager.is_some(),
            applied: false,
        });
    }

    /// The LOD hold's globals as a test found them, put back however it
    /// ends (a panic included), so no other test sees its values.
    struct LodGlobals(u32, usize, bool);

    impl LodGlobals {
        fn save() -> Self {
            Self(
                LOD_WANT.load(Ordering::Relaxed),
                LOD_SCALE_AT.load(Ordering::Relaxed),
                QUEUED.load(Ordering::Relaxed),
            )
        }
    }

    impl Drop for LodGlobals {
        fn drop(&mut self) {
            LOD_WANT.store(self.0, Ordering::Relaxed);
            LOD_SCALE_AT.store(self.1, Ordering::Relaxed);
            QUEUED.store(self.2, Ordering::Relaxed);
            state().take();
        }
    }

    /// #2309 renamed `lod_scale` to `object_detail_distance`: the hold
    /// follows the option by that key, so the key must name an option of
    /// the title's block that carries a scale.
    #[test]
    fn the_lod_hold_follows_an_option_that_exists() {
        let s = lod_setting();
        assert_eq!(s.key, "object_detail_distance");
        assert!(s.target.in_block());
        for text in ["0.5", "0.75", "1"] {
            let _ = lod_choice(text);
        }
        assert!(SETTINGS.iter().all(|s| s.key != "lod_scale"), "the old key is back as an option");
    }

    /// The title's apply sets what the hold wants: the option's value when
    /// one is configured, nothing (`0`) at default.
    #[test]
    fn applying_sets_the_lod_want_from_object_detail_distance() {
        let _globals = test_globals();
        let _saved = LodGlobals::save();
        let want_after_apply = |pick: Pick| {
            install(vec![lod_opt(pick)], None);
            let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
            // SAFETY: our copy, BLOCK_SIZE bytes, on this thread only.
            unsafe { applying(copy.as_mut_ptr().cast::<u8>()) };
            state().take();
            LOD_WANT.load(Ordering::Relaxed)
        };
        LOD_WANT.store(0, Ordering::Relaxed);
        assert_eq!(want_after_apply(Some(lod_choice("0.75"))), 0.75f32.to_bits());
        assert_eq!(want_after_apply(None), 0, "default asks for nothing");
        assert_eq!(want_after_apply(Some(lod_choice("1"))), 1.0f32.to_bits());
    }

    /// Sets made by the fake manager's set ([`fake_set`]).
    static SETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// The title's set as it answers when the block equals its current one:
    /// no change, so no apply follows.
    extern "system" fn fake_set(_manager: usize, _block: usize) -> u8 {
        SETS.fetch_add(1, Ordering::Relaxed);
        0
    }

    /// A live change of the option in the F10 menu, handed over at the
    /// manager's condition ([`asking`]), moves the hold at once and in the
    /// same frame, even when the title's set takes it as no change (no
    /// apply follows): 0.75 to 0.5, then 1 to default with the title's own
    /// value 1, which left the hold stuck at 1 before. A frame whose
    /// hand-over waits (the manager busy) still holds the value it had.
    #[test]
    fn a_live_change_moves_the_lod_hold_in_its_own_frame() {
        use larp_game::hooks::{Function, SettingsManager};
        let _globals = test_globals();
        let _saved = LodGlobals::save();
        const NONE: Function = Function { rva: 0, entry: &[], rip_relative: &[] };
        let m: &'static SettingsManager = Box::leak(Box::new(SettingsManager {
            apply: NONE,
            update: NONE,
            needs_update: NONE,
            current_at: 16,
            pending_flag_at: 8,
            restart_flag_at: 9,
            set_slot: 0,
        }));
        // The manager: its vtable at +0, its flags at +8 and +9, its current
        // block from +16. Leaked, as the title's is never freed.
        type Set = extern "system" fn(usize, usize) -> u8;
        let vtable: &'static [usize; 1] = Box::leak(Box::new([fake_set as Set as usize]));
        let at = Box::leak(vec![0u128; 1 + BLOCK_SIZE.div_ceil(16)].into_boxed_slice()).as_mut_ptr()
            as usize;
        // SAFETY: the first word of our manager, aligned (u128s).
        unsafe { (at as *mut usize).write(vtable.as_ptr() as usize) };
        // SAFETY: the pending flag's byte of our manager.
        let busy = |on: bool| unsafe { ((at + 8) as *mut u8).write(u8::from(on)) };
        // The title's global, leaked: the hold may write it from any frame.
        let scale: &'static std::sync::atomic::AtomicU32 =
            Box::leak(Box::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits())));
        LOD_SCALE_AT.store(scale.as_ptr() as usize, Ordering::Relaxed);
        let held = || f32::from_bits(scale.load(Ordering::Relaxed));
        let want = || LOD_WANT.load(Ordering::Relaxed);
        let queue = |pick: Pick| {
            state().as_mut().unwrap().opts[0].queued = Some(pick);
            QUEUED.store(true, Ordering::Release);
        };
        let running = || state().as_ref().unwrap().opts[0].running;
        // SAFETY: our manager, laid out as `m` says.
        let frame = || unsafe { asking(at) };

        let mut opt = lod_opt(Some(lod_choice("0.75")));
        opt.title = Some(1.0);
        install(vec![opt], Some(m));
        QUEUED.store(false, Ordering::Release);
        super::lod_want(Some(0.75));
        // A frame with nothing to hand over still holds the scale.
        frame();
        assert_eq!(held(), 0.75);

        // 0.75 to 0.5 while the manager is busy: nothing handed over, the
        // old value held.
        queue(Some(lod_choice("0.5")));
        busy(true);
        scale.store(1.0f32.to_bits(), Ordering::Relaxed);
        frame();
        assert_eq!(held(), 0.75, "the hold runs on the frame that waits");
        assert_eq!(want(), 0.75f32.to_bits());
        assert!(QUEUED.load(Ordering::Acquire));
        // Then handed over: the new value held in that frame.
        busy(false);
        let sets = SETS.load(Ordering::Relaxed);
        frame();
        assert_eq!(SETS.load(Ordering::Relaxed), sets + 1, "handed to the set");
        assert!(!QUEUED.load(Ordering::Acquire));
        assert_eq!(running(), Some(lod_choice("0.5")));
        assert_eq!(want(), 0.5f32.to_bits());
        assert_eq!(held(), 0.5, "the transition frame holds the new value");

        // 0.5 to 1, then 1 to default, the title's own value 1: the set sees
        // no change, no apply follows, and the hold lets go.
        queue(Some(lod_choice("1")));
        frame();
        assert_eq!(want(), 1.0f32.to_bits());
        assert_eq!(held(), 1.0);
        queue(None);
        frame();
        assert_eq!(running(), None);
        assert_eq!(want(), 0, "default asks for nothing");
        // The title's own LOD start-up or init now has its way.
        scale.store(0.25f32.to_bits(), Ordering::Relaxed);
        frame();
        assert_eq!(held(), 0.25);
    }

    /// The title's first [`applying`] of a block holding its own `taa`:
    /// with `taa` at default the block keeps the title's value (nothing of
    /// ours goes in); an explicit 0, 1 or 2 is written over it. Either way
    /// the title's value is read first.
    #[test]
    fn taa_at_default_leaves_the_titles_value_untouched() {
        let _held = test_globals();
        let taa = SETTINGS
            .iter()
            .find(|s| s.key == "taa")
            .expect("setting exists");
        let values: Vec<f64> = taa.choices.iter().map(|c| c.value).collect();
        assert_eq!(values, [0.0, 1.0, 2.0]);
        // Non-zero title value (`1` or `2` depending on profile).
        const TITLE: f64 = 2.0;
        // With `taa` at `pick`: the block's `taa` after the apply, and the
        // title's value as read.
        let apply = |pick: Pick| {
            *state() = Some(State {
                path: PathBuf::new(),
                file: file::File::parse(""),
                opts: vec![Opt {
                    def: taa,
                    wanted: pick,
                    running: pick,
                    queued: None,
                    title: None,
                    env: None,
                }],
                menu: menu::Menu::default(),
                manager: None,
                live: false,
                applied: false,
            });
            let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
            let block = copy.as_mut_ptr().cast::<u8>();
            // SAFETY: our copy, BLOCK_SIZE bytes, on this thread only.
            let after = unsafe {
                put(block, taa.target, TITLE);
                applying(block);
                get(block, taa.target)
            };
            let title = state().take().and_then(|s| s.opts[0].title);
            (after, title)
        };
        assert_eq!(apply(None), (Some(TITLE), Some(TITLE)));
        for (i, c) in taa.choices.iter().enumerate() {
            assert_eq!(apply(Some(i)), (Some(c.value), Some(TITLE)), "taa {}", c.text);
        }
    }

    #[test]
    fn antilag2_takes_its_two_values_by_text_or_number() {
        let s = SETTINGS.iter().find(|s| s.key == "antilag2").expect("the anti-lag option");
        assert_eq!(parse(s, "off"), Some(Some(0)));
        assert_eq!(parse(s, "on"), Some(Some(1)));
        assert_eq!(parse(s, "0"), Some(Some(0)));
        assert_eq!(parse(s, "1"), Some(Some(1)));
        assert_eq!(parse(s, "boost"), None);
    }

    #[test]
    fn antilag2_env_uses_shared_switch_words_with_case_and_whitespace() {
        const VAR: &str = "TEST_3C34_ANTILAG2";
        let s = SETTINGS.iter().find(|s| s.key == "antilag2").expect("the anti-lag option");
        assert_eq!(env_values(s), "on, off, 1, 0, true, false, yes, no");
        for truthy in ["1", " 1 ", "on", "ON", " On\t", "true", "TRUE", " True ", "yes", "YES", " Yes "] {
            assert_eq!(from_env("antilag2", VAR, truthy), Some(1.0), "value {truthy:?}");
        }
        for falsy in ["0", " 0 ", "off", "OFF", " Off\t", "false", "FALSE", " False ", "no", "NO", " No "] {
            assert_eq!(from_env("antilag2", VAR, falsy), Some(0.0), "value {falsy:?}");
        }
        for invalid in ["boost", "maybe", "2", "   ", ""] {
            assert_eq!(from_env("antilag2", VAR, invalid), None, "invalid value {invalid:?}");
        }
    }

    /// `upscaler_mode` read from a variable of its own, so no other test
    /// or the user's environment can race it.
    fn scale_from_env(value: &str) -> Option<(String, f64)> {
        const VAR: &str = "LARP_TEST_663_UPSCALER_SCALE";
        let def = SETTINGS
            .iter()
            .find(|s| s.target == Target::UpscalerScale)
            .unwrap();
        let s = Setting {
            env: Some(VAR),
            ..*def
        };
        // SAFETY: only this test reads or writes this variable.
        unsafe { std::env::set_var(VAR, value) };
        let got = env(&s);
        // SAFETY: as above.
        unsafe { std::env::remove_var(VAR) };
        got
    }

    /// The option `key` read from a variable of this test's own.
    fn from_env(key: &str, var: &'static str, value: &str) -> Option<f64> {
        let def = SETTINGS.iter().find(|s| s.key == key).unwrap();
        assert!(def.env.is_some(), "{key} has no variable");
        let s = Setting { env: Some(var), ..*def };
        // SAFETY: only the one test that names this variable reads or writes it.
        unsafe { std::env::set_var(var, value) };
        let got = env(&s).map(|(_, v)| v);
        // SAFETY: as above.
        unsafe { std::env::remove_var(var) };
        got
    }

    #[test]
    fn the_effect_rows_and_motion_blur_have_no_variable() {
        for key in ["vignette", "film_grain", "lens_flares", "motion_blur"] {
            let def = SETTINGS.iter().find(|s| s.key == key).unwrap();
            assert_eq!(def.env, None, "{key}");
            assert!(env(def).is_none(), "{key}");
        }
    }

    #[test]
    fn the_hdr_switch_takes_off_and_on_from_its_variable() {
        {
            let key = "hdr";
            const VAR: &str = "LARP_TEST_CAMERA_SWITCH";
            for off in ["0", "off", " OFF ", "false", "no"] {
                assert_eq!(from_env(key, VAR, off), Some(0.0), "{key}={off:?}");
            }
            for on in ["1", "on", "True", " yes\t"] {
                assert_eq!(from_env(key, VAR, on), Some(1.0), "{key}={on:?}");
            }
            for junk in ["", "2", "maybe", "0.5"] {
                assert_eq!(from_env(key, VAR, junk), None, "{key}={junk:?}");
            }
        }
    }

    #[test]
    fn a_number_field_keeps_its_variables_range() {
        // `LARP_FRAME_RATE` is a field too, and no switch.
        const VAR: &str = "LARP_TEST_CAMERA_FRAME_RATE";
        assert_eq!(from_env("frame_rate", VAR, "144"), Some(144.0));
        assert_eq!(from_env("frame_rate", VAR, "off"), None);
        assert_eq!(from_env("frame_rate", VAR, "0"), None);
    }

    #[test]
    fn frame_rate_parses_every_integer_20_to_240_and_rejects_invalid_strings() {
        let def = SETTINGS.iter().find(|s| s.key == "frame_rate").expect("frame_rate setting");
        for fps in larp_game::settings::FRAME_RATE_MIN..=larp_game::settings::FRAME_RATE_MAX {
            let text = fps.to_string();
            let expected = Some(Some((fps - larp_game::settings::FRAME_RATE_MIN) as usize));
            assert_eq!(parse(def, &text), expected, "frame_rate={text}");
            assert_eq!(def.choices[expected.unwrap().unwrap()].value, f64::from(fps));
        }
        assert_eq!(parse(def, "default"), Some(None));
        assert_eq!(parse(def, "DEFAULT"), Some(None));
        for bad in ["19", "241", "60.5", "60.0", "60.00001", "+60", "-60", "abc", "", "   ", "0", "off"] {
            assert_eq!(parse(def, bad), None, "must reject frame_rate={bad:?}");
        }
    }

    #[test]
    fn the_hdr_nits_variables_take_any_number_within_their_range() {
        const VAR: &str = "LARP_TEST_CAMERA_NITS";
        assert_eq!(from_env("hdr_paper_white", VAR, " 203 "), Some(203.0));
        assert_eq!(from_env("hdr_paper_white", VAR, "175.5"), Some(175.5));
        assert_eq!(from_env("hdr_paper_white", VAR, "20"), Some(80.0));
        assert_eq!(from_env("hdr_paper_white", VAR, "5000"), Some(500.0));
        assert_eq!(from_env("hdr_paper_white", VAR, "bright"), None);
        assert_eq!(from_env("hdr_paper_white", VAR, "NaN"), None);
        assert_eq!(from_env("hdr_peak_nits", VAR, "1450"), Some(1450.0));
        assert_eq!(from_env("hdr_peak_nits", VAR, "50"), Some(200.0));
        assert_eq!(from_env("hdr_peak_nits", VAR, "99999"), Some(10_000.0));
    }

    #[test]
    fn the_effect_and_hdr_rows_are_at_default_in_a_new_settings_file() {
        // Nothing is asked of the title or the layer until a player says so.
        let file = file::File::parse(&file::default_text());
        for key in ["vignette", "film_grain", "lens_flares", "motion_blur", "hdr", "hdr_paper_white", "hdr_peak_nits"] {
            let def = SETTINGS.iter().find(|s| s.key == key).unwrap();
            let entry = file.entries().find(|e| e.key == key).unwrap_or_else(|| panic!("{key} is not in the file"));
            assert_eq!(parse(def, entry.value), Some(None), "{key} = {}", entry.value);
        }
    }

    #[test]
    fn upscaler_scale_env_takes_the_choice_names() {
        assert_eq!(
            scale_from_env("quality"),
            Some(("quality".to_owned(), 2.0 / 3.0))
        );
        assert_eq!(
            scale_from_env(" Ultra Performance "),
            Some(("Ultra Performance".to_owned(), 1.0 / 3.0))
        );
        assert_eq!(scale_from_env("NATIVE"), Some(("NATIVE".to_owned(), 1.0)));
        // A number still works, in range only.
        assert_eq!(scale_from_env("0.75"), Some(("0.75".to_owned(), 0.75)));
        assert_eq!(scale_from_env("0.2"), None);
        assert_eq!(scale_from_env("junk"), None);
    }

    /// `s` read from a variable of its own (`LARP_TEST_ENV_<key>`), so no
    /// other test or the user's environment can race it.
    fn own_env(def: &Setting, value: &str) -> Option<(String, f64)> {
        let var: &'static str =
            Box::leak(format!("LARP_TEST_ENV_{}", def.key.to_ascii_uppercase()).into_boxed_str());
        let s = Setting {
            env: Some(var),
            ..*def
        };
        // SAFETY: only this test reads or writes this variable.
        unsafe { std::env::set_var(var, value) };
        let got = env(&s);
        // SAFETY: as above.
        unsafe { std::env::remove_var(var) };
        got
    }

    /// Every value a variable's warning lists by name is one the variable
    /// takes, and a blank variable counts as unset.
    #[test]
    fn env_warning_lists_values_the_variable_takes() {
        // `resolution` also reads LARP_NATIVE_OUTPUT/LARP_NATIVE_SIZE first.
        for def in SETTINGS
            .iter()
            .filter(|s| s.env.is_some() && !matches!(s.target, Target::OutputSize { .. }))
        {
            let listed = env_values(def);
            for c in def.choices {
                assert!(
                    own_env(def, c.text).is_some(),
                    "{}: {} not taken",
                    def.key,
                    c.text
                );
                let named = !matches!(
                    def.target,
                    Target::Field { .. } | Target::Sharpening | Target::Exposure
                );
                if named {
                    assert!(
                        listed.split(", ").any(|v| v == c.text),
                        "{}: {} not listed in `{listed}`",
                        def.key,
                        c.text
                    );
                }
            }
            assert_eq!(own_env(def, " "), None, "{}", def.key);
        }
        let by_key = |k: &str| SETTINGS.iter().find(|s| s.key == k).unwrap();
        assert_eq!(
            env_values(by_key("upscaler_mode")),
            "native, ultra quality, quality, balanced, performance, ultra performance, or a number from 0.33 to 1"
        );
        assert_eq!(
            env_values(by_key("upscaler")),
            "off, dlss, fsr, dittosr, xess, or 0 to 4"
        );
        assert_eq!(own_env(by_key("upscaler_mode"), "perf"), None);
        assert_eq!(own_env(by_key("upscaler"), "dlss3"), None);
        // The numbers the lists name are taken too.
        assert_eq!(
            own_env(by_key("upscaler"), "3"),
            Some(("3".to_owned(), 3.0))
        );
        assert_eq!(
            own_env(by_key("upscaler"), "dittosr"),
            Some(("dittosr".to_owned(), 3.0))
        );
        assert_eq!(
            own_env(by_key("upscaler"), "4"),
            Some(("4".to_owned(), 4.0))
        );
        assert_eq!(
            own_env(by_key("upscaler"), "xess"),
            Some(("xess".to_owned(), 4.0))
        );
        assert_eq!(parse(by_key("upscaler"), "dittosr"), Some(Some(3)));
        assert_eq!(parse(by_key("upscaler"), "xess"), Some(Some(4)));
        assert_eq!(
            own_env(by_key("frame_generator"), "4"),
            Some(("4".to_owned(), 4.0))
        );
        assert_eq!(
            own_env(by_key("frame_generator"), "5"),
            Some(("5".to_owned(), 5.0))
        );
        assert_eq!(
            own_env(by_key("frame_generator"), "xess"),
            Some(("xess".to_owned(), 5.0))
        );
        assert_eq!(
            own_env(by_key("frame_generator"), "auto"),
            Some(("auto".to_owned(), 0.0))
        );
        assert_eq!(
            own_env(by_key("frame_generator"), "0"),
            Some(("0".to_owned(), 0.0))
        );
        assert_eq!(
            own_env(by_key("frame_generation"), "6"),
            Some(("6".to_owned(), 5.0))
        );
        assert_eq!(
            own_env(by_key("texture_detail"), "2"),
            Some(("2".to_owned(), 2.0))
        );
        assert_eq!(
            own_env(by_key("language"), "auto"),
            Some(("auto".to_owned(), -1.0))
        );
    }

    #[test]
    fn frame_generator_settings_parse_auto_xess_and_all_backends() {
        let fg = SETTINGS.iter().find(|s| s.key == "frame_generator").expect("frame_generator");
        // `auto`, `0`, and `default` map to `Some(None)` (auto/default selection).
        for auto in ["auto", "AUTO", " 0 ", "default"] {
            assert_eq!(parse(fg, auto), Some(None), "auto={auto:?}");
        }
        // Explicit backends map to their exact choice indices and numeric values.
        for (text, num, expected_idx, expected_val) in [
            ("dlss", "1", 0usize, 1.0f64),
            ("fsr", "2", 1, 2.0),
            ("mvfg", "3", 2, 3.0),
            ("ditto", "4", 3, 4.0),
            ("xess", "5", 4, 5.0),
        ] {
            assert_eq!(parse(fg, text), Some(Some(expected_idx)), "text={text}");
            assert_eq!(parse(fg, &text.to_ascii_uppercase()), Some(Some(expected_idx)), "upper={text}");
            assert_eq!(parse(fg, num), Some(Some(expected_idx)), "num={num}");
            assert_eq!(fg.choices[expected_idx].value, expected_val);
            assert_eq!(own_env(fg, text), Some((text.to_owned(), expected_val)));
            assert_eq!(own_env(fg, num), Some((num.to_owned(), expected_val)));
        }
        assert_eq!(own_env(fg, "auto"), Some(("auto".to_owned(), 0.0)));
        assert_eq!(own_env(fg, "0"), Some(("0".to_owned(), 0.0)));
        assert_eq!(parse(fg, "6"), None);
        assert_eq!(parse(fg, "unknown"), None);
        assert_eq!(own_env(fg, "6"), None);
        assert_eq!(own_env(fg, "unknown"), None);
    }

    fn opt_with_title(key: &str, title: f64) -> Opt {
        let def = SETTINGS.iter().find(|s| s.key == key).expect("setting exists");
        Opt { def, wanted: None, running: None, queued: None, title: Some(title), env: None }
    }

    #[test]
    fn quality_title_values_name_custom_and_special_without_offering_them() {
        let vol_custom = opt_with_title("volumetrics_quality", 4.0);
        let vol_special = opt_with_title("volumetrics_quality", 5.0);
        let ssro = opt_with_title("ssro_sample_count", 4.0);

        assert_eq!(vol_custom.number(4.0), "custom");
        assert_eq!(vol_custom.text(None), "title (custom)");
        assert_eq!(vol_special.number(5.0), "special");
        assert_eq!(vol_special.text(None), "title (special)");
        assert_eq!(ssro.number(4.0), "4");
        assert_eq!(ssro.text(None), "title (4)");

        // Custom (4) and Special (5) stay title-only, never accepted as user choices.
        assert_eq!(parse(vol_custom.def, "custom"), None);
        assert_eq!(parse(vol_custom.def, "4"), None);
        assert_eq!(parse(vol_custom.def, "special"), None);
        assert_eq!(parse(vol_custom.def, "5"), None);
    }

    /// The only test of this module that switches `larp_core::i18n`.
    #[test]
    fn display_text_localizes_title_defaults() {
        let _lock = test_globals();
        struct RestoreEnglish;
        impl Drop for RestoreEnglish {
            fn drop(&mut self) {
                larp_core::i18n::set_language(Some("en"));
            }
        }
        let _guard = RestoreEnglish;

        let vol_custom = opt_with_title("volumetrics_quality", 4.0);
        let vol_special = opt_with_title("volumetrics_quality", 5.0);
        let shadow_med = opt_with_title("directional_shadow_quality", 1.0);
        let blur_on = opt_with_title("motion_blur", 1.0);
        let ssro_four = opt_with_title("ssro_sample_count", 4.0);

        larp_core::i18n::set_language(Some("en"));
        assert_eq!(vol_custom.display_text(None), "Game default (custom)");
        assert_eq!(vol_special.display_text(None), "Game default (special)");
        assert_eq!(shadow_med.display_text(None), "Game default (medium)");
        assert_eq!(blur_on.display_text(None), "Game default (on)");
        assert_eq!(ssro_four.display_text(None), "Game default (4)");

        larp_core::i18n::set_language(Some("zh-CN"));
        assert_eq!(vol_custom.display_text(None), "游戏默认 (自定义)");
        assert_eq!(vol_special.display_text(None), "游戏默认 (特殊)");
        assert_eq!(shadow_med.display_text(None), "游戏默认 (中)");
        assert_eq!(blur_on.display_text(None), "游戏默认 (开)");
        assert_eq!(ssro_four.display_text(None), "游戏默认 (4)");
    }

    #[test]
    fn wire_default_unchanged_while_display_separates_auto_and_game_default() {
        let _lock = test_globals();
        larp_core::i18n::set_language(Some("en"));

        let opt_for = |key: &str, title: Option<f64>| {
            let def = SETTINGS.iter().find(|s| s.key == key).expect("setting exists");
            Opt { def, wanted: None, running: None, queued: None, title, env: None }
        };

        // Wire token "default" parses identically to None for both layer and title settings.
        let upscaler = opt_for("upscaler", None);
        let fg = opt_for("frame_generator", None);
        let mode = opt_for("upscaler_mode", None);
        let lang = opt_for("language", None);
        let peak = opt_for("hdr_peak_nits", None);
        let fov = opt_for("fov_third_on_foot", None);
        let shadows = opt_for("directional_shadow_quality", Some(1.0));
        let fps = opt_for("frame_rate", None);

        for o in [&upscaler, &fg, &mode, &lang, &peak, &fov, &shadows, &fps] {
            assert_eq!(parse(o.def, "default"), Some(None), "wire token 'default' must parse for {}", o.def.key);
        }

        // Layer-resolved display uses clean "Auto" (no "Default (Larp)", no "Auto (auto)").
        assert_eq!(upscaler.display_text(None), "Auto (DLSS/FSR/XeSS by GPU)");
        assert_eq!(fg.display_text(None), "Auto (XeSS/DLSS/FSR by GPU)");
        assert_eq!(mode.display_text(None), "Auto (performance)");
        assert_eq!(lang.display_text(None), "Auto");
        assert_eq!(peak.display_text(None), "Auto (display peak)");
        assert_eq!(fov.display_text(None), "Auto (Game default)");

        // Title-resolved display uses "Game default" with captured value when known.
        assert_eq!(shadows.display_text(None), "Game default (medium)");
        assert_eq!(fps.display_text(None), "Game default");

        // Fresh INI on disk keeps wire token "default".
        let fresh = file::default_text();
        assert!(fresh.contains("upscaler = default\n"));
        assert!(fresh.contains("frame_rate = default\n"));
    }

    #[test]
    fn dynamic_when_matrix_tracks_xefg_boundary_and_inactive_hud() {
        use larp_game::settings::When;

        let make_opt = |key: &str, choice: Option<&str>| {
            let def = SETTINGS.iter().find(|s| s.key == key).expect("setting exists");
            let wanted = choice.map(|text| {
                def.choices
                    .iter()
                    .position(|c| c.text == text)
                    .unwrap_or_else(|| panic!("choice {text} for {key}"))
            });
            Opt { def, wanted, running: None, queued: None, title: None, env: None }
        };

        let base_ctx = super::DynamicWhenCtx {
            live: true,
            dlss_live: true,
            hud_virtual: false,
            hud_live: false,
            hud_native_available: true,
            xefg_presents: false,
            xefg_installed: false,
            xess_chosen: false,
            slfg_ready: false,
            is_intel: false,
        };

        // frame_generator: when XeFG owns the swap chain, switching requires next start.
        let xefg_active_ctx = super::DynamicWhenCtx {
            xefg_presents: true,
            xefg_installed: true,
            xess_chosen: true,
            ..base_ctx
        };
        for pick in [None, Some("xess"), Some("fsr"), Some("mvfg"), Some("dlss"), Some("ditto")] {
            let opt = make_opt("frame_generator", pick);
            assert!(
                matches!(opt.when_with(xefg_active_ctx), When::Start(_)),
                "xefg_presents=true must yield When::Start for {pick:?}"
            );
        }

        // frame_generation: running XeFG 4-buffer swap chain changes 2x/3x/4x/off live.
        for pick in [None, Some("off"), Some("2x"), Some("3x"), Some("4x")] {
            let opt = make_opt("frame_generation", pick);
            assert_eq!(
                opt.when_with(xefg_active_ctx),
                When::Now,
                "xefg_presents=true must keep frame_generation live for {pick:?}"
            );
        }

        // frame_generator: XeFG installed but does not own swap chain yet ->
        // crossing into XeFG (auto or xess) is Start; switching among non-XeFG stays Now.
        let xefg_installed_only = super::DynamicWhenCtx {
            xefg_presents: false,
            xefg_installed: true,
            xess_chosen: true,
            ..base_ctx
        };
        for pick in [None, Some("xess")] {
            let opt = make_opt("frame_generator", pick);
            assert!(
                matches!(opt.when_with(xefg_installed_only), When::Start(_)),
                "entering XeFG from non-XeFG chain must yield When::Start for {pick:?}"
            );
        }
        for pick in [Some("dlss"), Some("fsr"), Some("mvfg"), Some("ditto")] {
            let opt = make_opt("frame_generator", pick);
            assert_eq!(
                opt.when_with(xefg_installed_only),
                When::Now,
                "non-XeFG switch without XeFG chain must stay When::Now for {pick:?}"
            );
        }

        // frame_generation: starting XeFG from a 2-buffer swap chain requires restart;
        // staying off or choosing another generator stays live; RTX 5060 slfg::ready()
        // always takes precedence as live.
        for pick in [Some("2x"), Some("3x"), Some("4x")] {
            let opt = make_opt("frame_generation", pick);
            assert!(
                matches!(opt.when_with(xefg_installed_only), When::Start(_)),
                "enabling XeFG from off must yield When::Start for {pick:?}"
            );
        }
        for pick in [None, Some("off")] {
            let opt = make_opt("frame_generation", pick);
            assert_eq!(
                opt.when_with(xefg_installed_only),
                When::Now,
                "keeping XeFG off stays When::Now for {pick:?}"
            );
        }
        let non_xess_installed = super::DynamicWhenCtx {
            xess_chosen: false,
            ..xefg_installed_only
        };
        assert_eq!(make_opt("frame_generation", Some("2x")).when_with(non_xess_installed), When::Now);
        let slfg_ctx = super::DynamicWhenCtx {
            slfg_ready: true,
            ..xefg_installed_only
        };
        assert_eq!(make_opt("frame_generation", Some("2x")).when_with(slfg_ctx), When::Now);
        assert_eq!(make_opt("frame_generator", Some("xess")).when_with(slfg_ctx), When::Now);

        // frame_generator: XeFG not installed -> all choices stay When::Now.
        for pick in [None, Some("dlss"), Some("fsr"), Some("mvfg"), Some("ditto"), Some("xess")] {
            let opt = make_opt("frame_generator", pick);
            assert_eq!(opt.when_with(base_ctx), When::Now);
        }

        // hud_placement & hud_scale: inactive on non-ultrawide -> Start; active on native ultrawide -> Now.
        let non_uw_ctx = super::DynamicWhenCtx { hud_native_available: false, ..base_ctx };
        for key in ["hud_placement", "hud_scale"] {
            let opt = make_opt(key, None);
            assert!(
                matches!(opt.when_with(non_uw_ctx), When::Start(_)),
                "{key} must downgrade to When::Start when native ultrawide is inactive"
            );
            assert_eq!(opt.when_with(base_ctx), When::Now, "{key} is When::Now on native ultrawide");

            let vhud_live = super::DynamicWhenCtx { hud_virtual: true, hud_live: true, ..non_uw_ctx };
            let vhud_dead = super::DynamicWhenCtx { hud_virtual: true, hud_live: false, ..non_uw_ctx };
            assert_eq!(opt.when_with(vhud_live), When::Reset);
            assert!(matches!(opt.when_with(vhud_dead), When::Start(_)));
        }

        // Intel Arc: title-owned When::Reset settings defer to next start (avoids live renderer
        // reset shadow/VRAM glitches), while non-Intel stays When::Reset and layer-owned live
        // controls (including running XeFG frame_generation) stay When::Now.
        let intel_ctx = super::DynamicWhenCtx { is_intel: true, ..base_ctx };
        // `resolution` is already `When::Start(_)` on all GPUs; verify it stays `When::Start(_)` on Intel.
        assert!(matches!(make_opt("resolution", None).when_with(intel_ctx), When::Start(_)));
        for key in [
            "motion_blur",
            "directional_shadow_quality",
            "global_illumination_quality",
            "reflection_quality",
        ] {
            let opt = make_opt(key, None);
            assert_eq!(
                opt.when_with(base_ctx),
                When::Reset,
                "{key} must stay When::Reset on non-Intel"
            );
            assert_eq!(
                opt.when_with(intel_ctx),
                When::Start("takes effect at the next start on Intel Arc (avoids live renderer reset shadow/VRAM glitches)"),
                "{key} must downgrade to When::Start on Intel Arc"
            );
        }
        let intel_xefg = super::DynamicWhenCtx { is_intel: true, ..xefg_active_ctx };
        for pick in [None, Some("off"), Some("2x"), Some("3x"), Some("4x")] {
            assert_eq!(
                make_opt("frame_generation", pick).when_with(intel_xefg),
                When::Now,
                "frame_generation must remain When::Now on Intel Arc with active XeFG for {pick:?}"
            );
        }
        for key in ["frame_rate", "upscaler_sharpening", "exposure", "gamma", "vignette", "language"] {
            assert_eq!(
                make_opt(key, None).when_with(intel_ctx),
                When::Now,
                "layer-owned {key} must stay When::Now on Intel Arc"
            );
        }

        // C3: `sync_interval` applies live on the host DXGI presenter with zero title renderer
        // reset on ALL GPUs (both non-Intel and Intel Arc, live and non-live).
        let no_live_ctx = super::DynamicWhenCtx { live: false, ..base_ctx };
        let intel_no_live_ctx = super::DynamicWhenCtx { live: false, is_intel: true, ..base_ctx };
        for pick in [None, Some("1"), Some("2"), Some("3"), Some("4")] {
            let opt = make_opt("sync_interval", pick);
            assert_eq!(opt.when_with(base_ctx), When::Now, "sync_interval={pick:?} must be When::Now on non-Intel");
            assert_eq!(opt.when_with(intel_ctx), When::Now, "sync_interval={pick:?} must be When::Now on Intel Arc");
            assert_eq!(opt.when_with(no_live_ctx), When::Now, "sync_interval={pick:?} must be When::Now without live hook");
            assert_eq!(opt.when_with(intel_no_live_ctx), When::Now, "sync_interval={pick:?} must be When::Now on Intel without live hook");
        }
    }

    #[test]
    fn a_reset_waits_for_the_menu_to_rest() {
        let t = std::time::Instant::now();
        assert!(!super::resting(None, t));
        assert!(super::resting(Some(t), t));
        assert!(super::resting(Some(t), t + super::RESET_REST / 2));
        assert!(!super::resting(Some(t), t + super::RESET_REST));
    }

    #[test]
    fn clarity_defaults_and_restart_roundtrip() {
        use larp_game::settings::{LAYOUT, Page, SETTINGS, Target, When};

        let find = |key: &str| SETTINGS.iter().find(|s| s.key == key).expect("clarity setting");

        // 1. Metadata, defaults, Page::Picture, in_block == false, env == None, and single LAYOUT placement.
        let expected = [
            ("depth_of_field", Target::DepthOfField, "on", false),
            ("heat_haze", Target::HeatHaze, "on", true),
            ("full_reflections", Target::FullReflections, "off", false),
            ("sun_shadow_sharpness", Target::SunShadowSharpness, "100%", true),
        ];
        for (key, target, def_text, is_now) in expected {
            let s = find(key);
            assert_eq!(s.page, Page::Picture);
            assert_eq!(s.target, target);
            assert!(!s.target.in_block());
            assert_eq!(s.env, None);
            assert_eq!(s.target.layer_default(), Some(def_text));
            if is_now {
                assert_eq!(s.when, When::Now);
            } else {
                assert_eq!(
                    s.when,
                    When::Start("the hook is placed once, before the title starts")
                );
            }

            let occurrences: usize = LAYOUT
                .iter()
                .flat_map(|(_, sections)| sections.iter())
                .flat_map(|(_, keys)| keys.iter())
                .filter(|&&k| k == key)
                .count();
            assert_eq!(occurrences, 1, "{key} must appear in LAYOUT exactly once");
        }

        // 2. Parse default/on/off/invalid and percent text vs bare factor.
        let dof = find("depth_of_field");
        assert_eq!(super::parse(dof, "default"), Some(None));
        assert_eq!(super::parse(dof, "on"), Some(Some(1)));
        assert_eq!(super::parse(dof, "off"), Some(Some(0)));
        assert_eq!(super::parse(dof, "maybe"), None);

        let haze = find("heat_haze");
        assert_eq!(super::parse(haze, "default"), Some(None));
        assert_eq!(super::parse(haze, "on"), Some(Some(1)));
        assert_eq!(super::parse(haze, "off"), Some(Some(0)));
        assert_eq!(super::parse(haze, "2"), None);

        let refl = find("full_reflections");
        assert_eq!(super::parse(refl, "default"), Some(None));
        assert_eq!(super::parse(refl, "on"), Some(Some(1)));
        assert_eq!(super::parse(refl, "off"), Some(Some(0)));
        assert_eq!(super::parse(refl, "ultra"), None);

        let sun = find("sun_shadow_sharpness");
        assert_eq!(super::parse(sun, "default"), Some(None));
        assert_eq!(super::parse(sun, "100%"), Some(Some(0)));
        assert_eq!(super::parse(sun, "100"), Some(Some(0)));
        assert_eq!(super::parse(sun, "150%"), Some(Some(1)));
        assert_eq!(super::parse(sun, "150"), Some(Some(1)));
        assert_eq!(super::parse(sun, "2000%"), Some(Some(8)));
        assert_eq!(super::parse(sun, "2000"), Some(Some(8)));
        // Bare factor (e.g. "1.5") and out-of-range values must not be confused with percent.
        assert_eq!(super::parse(sun, "1.5"), None);
        assert_eq!(super::parse(sun, "50"), None);
        assert_eq!(super::parse(sun, "2500%"), None);

        // 3. F10 save / share import / restart preservation: Start picks save to INI without mutating `running`.
        let dir = std::env::temp_dir().join(format!(
            "larp-clarity-roundtrip-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let ini_path = dir.join("settings.ini");
        let default_ini = super::file::default_text();
        std::fs::write(&ini_path, &default_ini).expect("write temp settings.ini");

        let mut state = super::State {
            path: ini_path.clone(),
            file: super::file::File::parse(&default_ini),
            opts: SETTINGS
                .iter()
                .map(|def| super::Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            manager: None,
            live: true,
            applied: true,
            menu: super::menu::Menu::default(),
        };

        let idx_of = |key: &str| SETTINGS.iter().position(|s| s.key == key).unwrap();
        let dof_i = idx_of("depth_of_field");
        let haze_i = idx_of("heat_haze");
        let refl_i = idx_of("full_reflections");
        let sun_i = idx_of("sun_shadow_sharpness");

        // Change Start options via F10 menu: wanted updates and saves, running stays untouched!
        super::menu::change(&mut state, dof_i, Some(0)); // off
        super::menu::change(&mut state, refl_i, Some(1)); // on
        assert_eq!(state.opts[dof_i].wanted, Some(0));
        assert_eq!(state.opts[dof_i].running, None, "Start option must not mutate running state");
        assert_eq!(state.opts[refl_i].wanted, Some(1));
        assert_eq!(state.opts[refl_i].running, None, "Start option must not mutate running state");

        // Change Now options via F10 menu: both wanted and running update immediately.
        super::menu::change(&mut state, haze_i, Some(0)); // off
        super::menu::change(&mut state, sun_i, Some(3)); // 300%
        assert_eq!(state.opts[haze_i].running, Some(0));
        assert_eq!(state.opts[sun_i].running, Some(3));

        // Verify persisted INI contains the saved values and round-trips through share export/import.
        let saved_text = std::fs::read_to_string(&ini_path).expect("read saved settings.ini");
        let parsed = super::file::File::parse(&saved_text);
        let map: std::collections::HashMap<_, _> =
            parsed.entries().map(|e| (e.key, e.value)).collect();
        assert_eq!(map.get("depth_of_field").copied(), Some("off"));
        assert_eq!(map.get("heat_haze").copied(), Some("off"));
        assert_eq!(map.get("full_reflections").copied(), Some("on"));
        assert_eq!(map.get("sun_shadow_sharpness").copied(), Some("300%"));

        // Export and re-import into a fresh state: verifies restart flag is raised for Start options.
        let exported = super::share::render(&super::share::snapshot(&state));
        let lines = super::share::parse(&exported).expect("parse exported ini");
        let plan = super::share::plan(&lines);
        let mut fresh_state = super::State {
            path: ini_path.clone(),
            file: super::file::File::parse(&default_ini),
            opts: SETTINGS
                .iter()
                .map(|def| super::Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            manager: None,
            live: true,
            applied: true,
            menu: super::menu::Menu::default(),
        };
        let outcome = super::share::apply(&mut fresh_state, plan);
        assert!(outcome.restart, "importing changed Start clarity options must signal restart");
        assert_eq!(fresh_state.opts[dof_i].wanted, Some(0));
        assert_eq!(fresh_state.opts[dof_i].running, None);
        assert_eq!(fresh_state.opts[refl_i].wanted, Some(1));
        assert_eq!(fresh_state.opts[refl_i].running, None);
        assert_eq!(fresh_state.opts[haze_i].running, Some(0));
        assert_eq!(fresh_state.opts[sun_i].running, Some(3));

        // 4. All 4 settings + start_reason.title_hook exist in the active locale catalog.
        let _lock = super::test_globals();
        larp_core::i18n::set_language(Some("en"));
        for key in [
            "setting.depth_of_field.label",
            "setting.depth_of_field.about",
            "setting.heat_haze.label",
            "setting.heat_haze.about",
            "setting.full_reflections.label",
            "setting.full_reflections.about",
            "setting.sun_shadow_sharpness.label",
            "setting.sun_shadow_sharpness.about",
            "setting.start_reason.title_hook",
        ] {
            assert!(
                larp_core::i18n::lookup(key).is_some(),
                "missing locale key {key}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_texture_upgrades_scales_with_texture_detail_and_preserves_full() {
        let _lock = super::test_globals();
        assert_eq!(super::auto_texture_upgrades_for_drop(0), None);
        assert_eq!(super::auto_texture_upgrades_for_drop(1), Some(10.0));
        assert_eq!(super::auto_texture_upgrades_for_drop(2), Some(20.0));
        assert_eq!(super::auto_texture_upgrades_for_drop(3), Some(20.0));

        let td = SETTINGS
            .iter()
            .find(|s| s.target == Target::TextureDetail)
            .expect("texture_detail exists");
        let up = SETTINGS
            .iter()
            .find(|s| s.key == "texture_upgrades_a_frame")
            .expect("texture_upgrades_a_frame exists");
        let idx_drop = |want: f64| td.choices.iter().position(|c| (c.value - want).abs() < 1e-6);
        let idx_up = |want: f64| up.choices.iter().position(|c| (c.value - want).abs() < 1e-6);

        let run = |td_pick: Pick, up_pick: Pick| {
            let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
            let block = copy.as_mut_ptr().cast::<u8>();
            *super::state() = Some(State {
                path: PathBuf::new(),
                file: super::file::File::parse(""),
                opts: vec![
                    Opt { def: td, wanted: td_pick, running: td_pick, queued: None, title: None, env: None },
                    Opt { def: up, wanted: up_pick, running: up_pick, queued: None, title: None, env: None },
                ],
                menu: super::menu::Menu::default(),
                manager: None,
                live: false,
                applied: false,
            });
            let after = unsafe {
                super::put(block, up.target, 5.0);
                applying(block);
                super::get(block, up.target)
            };
            let title = super::state().take().and_then(|s| s.opts[1].title);
            (after, title)
        };

        assert_eq!(run(None, None), (Some(5.0), Some(5.0)));
        assert_eq!(run(idx_drop(0.0), None), (Some(5.0), Some(5.0)));
        assert_eq!(run(idx_drop(1.0), None), (Some(10.0), Some(5.0)));
        assert_eq!(run(idx_drop(2.0), None), (Some(20.0), Some(5.0)));
        assert_eq!(run(idx_drop(2.0), idx_up(5.0)), (Some(5.0), Some(5.0)));
        assert_eq!(run(idx_drop(2.0), idx_up(40.0)), (Some(40.0), Some(5.0)));
    }
}
