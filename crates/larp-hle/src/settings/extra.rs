//! The new look's rows for what the layer reads at its start from
//! elsewhere than the settings file: the start options kept in the menu's
//! own file (read by `larp run` before the title starts, the environment
//! and the command line going first), the mouse and camera lines of
//! `controls.ini` (read by `crate::modules::gameinput`), and NVIDIA's
//! shader heap (read at the start, set by `larp nv-profile` as
//! Administrator).

use std::sync::Mutex;

use crate::modules::gameinput::mouse;

use super::State;
use super::menu;

pub(super) use larp_game::settings::{STARTS, Start, Store, default_start_index};

pub(super) fn start(key: &str) -> Option<usize> {
    STARTS.iter().position(|s| s.key == key)
}

/// A value's name as shown.
pub(super) fn name(text: &'static str) -> &'static str {
    larp_core::i18n::lookup(text).unwrap_or(text)
}

/// `key`'s value in the `controls.ini` at `path`, decoded as the game reads
/// it (UTF-16 or a code page too).
#[cfg(test)]
fn controls_value_at(path: &std::path::Path, key: &str) -> Option<String> {
    controls_value_in(&mouse::decode_controls(&std::fs::read(path).ok()?), key)
}

/// `key`'s value in a `controls.ini` text as the game reads it
/// (`crate::modules::gameinput::mouse`): its last line, empty values and a
/// byte order mark skipped.
#[cfg(test)]
fn controls_value_in(text: &str, key: &str) -> Option<String> {
    mouse::parse_ini_text(text).remove(&key.to_ascii_lowercase())
}

/// `key = to` in the `controls.ini` at `path`, decoded as the game reads it
/// (UTF-16 or a code page too). A file that is there but cannot be read is
/// left as it is: written from nothing, it would lose every other line.
#[cfg(test)]
fn set_controls_value_at(path: &std::path::Path, key: &str, to: &str) -> std::io::Result<()> {
    let text = match std::fs::read(path) {
        Ok(bytes) => mouse::decode_controls(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), %e, "controls.ini not read, so not written");
            return Err(e);
        }
    };
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            let k = l.split([';', '#']).next().unwrap_or("").split_once('=').map(|(k, _)| k.trim().to_owned());
            // (A byte order mark before the first key is kept, not taken as part of it.)
            if k.is_some_and(|k| k.trim_start_matches('\u{FEFF}').eq_ignore_ascii_case(key)) {
                found = true;
                let bom = if l.starts_with('\u{FEFF}') { "\u{FEFF}" } else { "" };
                format!("{bom}{key} = {to}")
            } else {
                l.to_owned()
            }
        })
        .collect();
    if !found {
        out.push(format!("{key} = {to}"));
    }
    std::fs::write(path, out.join("\r\n") + "\r\n")
}

/// Matches a numeric sensitivity (e.g. `1.50` from `mouse::look_sensitivity()`)
/// against `Start::values` (e.g. `"1.5"`), returning the closest option index.
fn sensitivity_value_index(values: &[(&str, &str)], sens: f32) -> usize {
    values
        .iter()
        .enumerate()
        .filter_map(|(idx, (v, _))| v.parse::<f32>().ok().map(|n| (idx, (n - sens).abs())))
        .min_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map_or(0, |(idx, _)| idx)
}

fn current_controls_index(o: &Start) -> usize {
    match o.key {
        "sensitivity" => sensitivity_value_index(o.values, mouse::look_sensitivity()),
        "invert_y" => {
            let wanted = if mouse::look_invert_y() { "1" } else { "0" };
            o.values.iter().position(|(v, _)| *v == wanted).unwrap_or(0)
        }
        "wheel_invert" => {
            let wanted = if mouse::wheel_invert() { "1" } else { "0" };
            o.values.iter().position(|(v, _)| *v == wanted).unwrap_or(0)
        }
        "vehicle_auto_center" => {
            let wanted = mouse::vehicle_auto_center_mode().ini_value();
            o.values.iter().position(|(v, _)| *v == wanted).unwrap_or(0)
        }
        _ => default_start_index(o),
    }
}

/// The index of a start option's value as kept (0, the default, when not kept).
pub(super) fn current(s: &State, i: usize) -> usize {
    if STARTS[i].key == "graphics_preset" {
        return usize::from(performance_preset_active(s));
    }
    let o = &STARTS[i];
    if o.key == "panel_shown" {
        // (What shows now: F9 changes it too.)
        return larp_gpu::overlay::perf::size() as usize;
    }
    match o.store {
        Store::Menu => menu::value(s, o.key)
            .and_then(|k| {
                if o.key == "perf_overlay" {
                    let lower = k.trim().to_ascii_lowercase();
                    let canon = match lower.as_str() {
                        "0" | "off" => "off",
                        "mini" | "small" | "minimal" => "minimal",
                        "bar" | "strip" | "horizontal" => "bar",
                        "1" | "medium" | "normal" | "compact" => "normal",
                        "dev" | "full" | "detailed" => "dev",
                        other => other,
                    };
                    o.values.iter().position(|(v, _)| *v == canon)
                } else {
                    o.values.iter().position(|(v, _)| *v == k)
                }
            })
            .unwrap_or_else(|| default_start_index(o)),
        Store::Controls => current_controls_index(o),
    }
}

/// Whether what goes first (the environment, the command line) fixes the option.
pub(super) fn fixed(i: usize) -> bool {
    match STARTS[i].first {
        Some(first) if first.starts_with("--") => std::env::args().any(|a| a == first || a.starts_with(&format!("{first}="))),
        Some(var) => env_chooses(std::env::var_os(var).as_deref()) && !SET_BY_MENU.lock().unwrap_or_else(|e| e.into_inner()).contains(&var),
        None => false,
    }
}

/// Whether a start option's variable, of the value `value`, chooses for it:
/// set and not blank. Every reader of these variables takes a blank value
/// (cmd keeps the space of `set LARP_CONTROLS= && ...`) as unset, so it
/// neither fixes the option here nor keeps `larp run` from taking the
/// menu's choice.
pub fn env_chooses(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

/// The variables `larp run` set from the menu's file (not fixed by the user).
static SET_BY_MENU: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Notes that `var` was set from the menu's file at the start.
pub fn set_by_menu(var: &'static str) {
    SET_BY_MENU.lock().unwrap_or_else(|e| e.into_inner()).push(var);
}

/// A start option set to its value `to` and kept.
pub(super) fn set(s: &mut State, i: usize, to: usize) {
    let o = &STARTS[i];
    let value = o.values[to].0;
    if o.key == "panel_shown" {
        // At once and not kept: the panel at the start is `perf_overlay`'s.
        larp_gpu::overlay::perf::set_size(larp_gpu::overlay::perf::Size::of(to as u32));
        larp_core::out::println!("settings       menu: panel_shown -> {}", name(o.values[to].1));
        return;
    }
    match o.store {
        Store::Menu => menu::set_value(s, o.key, (to != default_start_index(o) && !value.is_empty()).then_some(value)),
        Store::Controls => {
            let res = match o.key {
                "sensitivity" => value
                    .parse::<f32>()
                    .map_err(|e| e.to_string())
                    .and_then(mouse::set_sensitivity),
                "invert_y" => mouse::set_invert_y(value == "1"),
                "wheel_invert" => mouse::set_wheel_invert(value == "1"),
                "vehicle_auto_center" => mouse::AutoCenterMode::parse(value)
                    .ok_or_else(|| format!("invalid auto-center mode: {value}"))
                    .and_then(mouse::set_vehicle_auto_center_mode),
                other => Err(format!("unknown controls option: {other}")),
            };
            if let Err(e) = res {
                larp_core::out::println!("settings       menu: controls.ini not written ({e})");
            }
            let now = o.key != "vehicle_auto_center" || crate::vehicle::auto_center_hook_active();
            larp_core::out::println!(
                "settings       menu: {} -> {}{}",
                o.key,
                name(o.values[to].1),
                if now { "" } else { " at the next start" }
            );
            return;
        }
    }
    if o.key.starts_with("panel_") {
        // At once: the panels read it at their next painting.
        larp_gpu::overlay::panels::set(o.key, value);
        larp_core::out::println!("settings       menu: {} -> {}", o.key, name(o.values[to].1));
        return;
    }
    if o.key == "display_mode" {
        // Also at once, as Alt+Enter does.
        let now = larp_gpu::set_borderless(value == "borderless");
        larp_core::out::println!("settings       menu: display_mode -> {}{}", name(o.values[to].1), if now { "" } else { " at the next start" });
        return;
    }
    if o.key == "ds_trigger_strength" {
        crate::modules::gameinput::set_dualsense_trigger_intensity(value);
        larp_core::out::println!("settings       menu: ds_trigger_strength -> {}", name(o.values[to].1));
        return;
    }
    if o.key == "ds_lightbar" {
        crate::modules::gameinput::set_dualsense_lightbar((value != "dynamic").then_some(value));
        larp_core::out::println!("settings       menu: ds_lightbar -> {}", name(o.values[to].1));
        return;
    }
    if o.key == "ds_touchpad_click" {
        crate::modules::gameinput::set_touchpad_click_enabled(value != "0");
        larp_core::out::println!("settings       menu: ds_touchpad_click -> {}", name(o.values[to].1));
        return;
    }
    if o.key == "ds_haptics" {
        let now = crate::modules::gameinput::set_dualsense_haptics(value);
        larp_core::out::println!(
            "settings       menu: ds_haptics -> {}{}",
            name(o.values[to].1),
            if now { "" } else { " at the next start" }
        );
        return;
    }
    if o.key == "haptics_gain" {
        if let Ok(db) = value.parse::<f32>() {
            crate::modules::gameinput::set_dualsense_haptics_gain_db(db);
        }
        larp_core::out::println!("settings       menu: haptics_gain -> {}", name(o.values[to].1));
        return;
    }
    larp_core::out::println!("settings       menu: {} at the next start -> {}", o.key, name(o.values[to].1));
}

/// Alt+Enter switched the window (`larp_gpu::on_alt_enter`): the display
/// mode is kept as the menu's row keeps it, so the row shows what is on the
/// screen and the next start opens in it. Nothing is kept while the
/// environment or the command line fixes the option, as it goes first at the
/// next start anyway.
pub(super) fn alt_enter_switched(s: &mut State, borderless: bool) {
    let Some(i) = STARTS.iter().position(|o| o.key == "display_mode") else {
        return;
    };
    if fixed(i) {
        return;
    }
    let o = &STARTS[i];
    let wanted = if borderless { "borderless" } else { "windowed" };
    let to = o.values.iter().position(|(v, _)| *v == wanted).unwrap_or(0);
    if current(s, i) == to {
        return;
    }
    menu::set_value(s, o.key, (to != 0).then_some(o.values[to].0));
    larp_core::out::println!("settings       Alt+Enter: display_mode -> {} (kept for the next start)", name(o.values[to].1));
}

const PERFORMANCE_SETTINGS: &[(&str, &str)] = &[
    ("upscaler_mode", "ultra performance"),
    ("texture_detail", "2 levels down"),
];
const PERFORMANCE_BACKUP_MARKER: &str = "performance_preset_backup";

fn performance_backup_key(key: &str) -> String {
    format!("{PERFORMANCE_BACKUP_MARKER}_{key}")
}

pub(super) fn performance_backup_available(s: &State) -> bool {
    menu::value(s, PERFORMANCE_BACKUP_MARKER).as_deref() == Some("1")
}

fn performance_preset_active(s: &State) -> bool {
    if !performance_backup_available(s) {
        return false;
    }
    let mut any_checked = false;
    for &(key, value) in PERFORMANCE_SETTINGS {
        let Some(opt) = s.opts.iter().find(|o| o.def.key == key) else {
            return false;
        };
        if opt.env.is_some() {
            continue;
        }
        any_checked = true;
        if Some(opt.wanted) != super::parse(opt.def, value) {
            return false;
        }
    }
    any_checked
}

/// Apply only the two graphics options with a documented, direct performance
/// trade-off. Save their previous values in menu_style.ini for later restore.
pub(super) fn apply_performance_preset(s: &mut State) {
    let had_backup = performance_backup_available(s);
    let targets: Vec<(usize, &str, super::Pick)> = PERFORMANCE_SETTINGS
        .iter()
        .filter_map(|&(key, value)| {
            let index = s.opts.iter().position(|o| o.def.key == key)?;
            let opt = &s.opts[index];
            if opt.env.is_some() {
                return None;
            }
            Some((index, key, super::parse(opt.def, value)?))
        })
        .collect();

    if targets.is_empty() {
        s.menu.note = Some(larp_core::i18n::text("look.preset.performance.fixed").to_owned());
        return;
    }

    if !had_backup {
        for &(index, key, _) in &targets {
            let opt = &s.opts[index];
            let previous = opt.wanted.map_or_else(
                || "default".to_owned(),
                |i| opt.def.choices[i].text.to_owned(),
            );
            menu::set_value(s, &performance_backup_key(key), Some(&previous));
        }
        menu::set_value(s, PERFORMANCE_BACKUP_MARKER, Some("1"));
    }

    for (index, _, value) in targets {
        menu::change(s, index, value);
    }
    s.menu.note = Some(larp_core::i18n::text("look.preset.performance.applied").to_owned());
}

/// Restore the exact values captured before the first preset application.
pub(super) fn restore_performance_preset(s: &mut State) {
    if !performance_backup_available(s) {
        s.menu.note = Some(larp_core::i18n::text("look.preset.performance.no_backup").to_owned());
        return;
    }

    let previous: Vec<(usize, super::Pick)> = PERFORMANCE_SETTINGS
        .iter()
        .filter_map(|&(key, _)| {
            let value = menu::value(s, &performance_backup_key(key))?;
            let index = s.opts.iter().position(|o| o.def.key == key)?;
            if s.opts[index].env.is_some() {
                return None;
            }
            Some((index, super::parse(s.opts[index].def, &value)?))
        })
        .collect();

    for (index, value) in previous {
        menu::change(s, index, value);
    }
    for &(key, _) in PERFORMANCE_SETTINGS {
        menu::set_value(s, &performance_backup_key(key), None);
    }
    menu::set_value(s, PERFORMANCE_BACKUP_MARKER, None);
    s.menu.note = Some(larp_core::i18n::text("look.preset.performance.restored").to_owned());
}

pub(super) fn apply_graphics_preset(s: &mut State, to: usize) {
    match to {
        0 => apply_recommended_preset(s),
        1 => apply_performance_preset(s),
        _ => restore_performance_preset(s),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecVramTier {
    Vram6Gb,
    Vram8GbOrUnknown,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecommendedPlan {
    pub(super) settings: Vec<(&'static str, &'static str)>,
    pub(super) console: &'static str,
    pub(super) clear_stream_budget: bool,
}

fn is_uma_adapter(hw: &larp_gpu::hwinfo::Hardware, local_budget_mb: u64) -> bool {
    hw.vram_mb > 0
        && hw.vram_mb < 1024
        && (local_budget_mb > hw.vram_mb.saturating_mul(2) || hw.ram_gb >= 8)
}

fn effective_vram_mb(hw: &larp_gpu::hwinfo::Hardware, local_budget_mb: u64) -> u64 {
    if is_uma_adapter(hw, local_budget_mb) {
        if local_budget_mb > 0 {
            local_budget_mb
        } else if hw.ram_gb > 0 {
            hw.ram_gb.saturating_mul(1024) / 2
        } else {
            0
        }
    } else {
        hw.vram_mb
    }
}

fn rec_vram_tier(hw: &larp_gpu::hwinfo::Hardware, local_budget_mb: u64) -> RecVramTier {
    let mem_mb = effective_vram_mb(hw, local_budget_mb);
    if mem_mb == 0 {
        RecVramTier::Vram8GbOrUnknown
    } else if mem_mb <= 6656 {
        RecVramTier::Vram6Gb
    } else if mem_mb <= 9216 {
        RecVramTier::Vram8GbOrUnknown
    } else {
        RecVramTier::High
    }
}

fn is_low_ram(hw: &larp_gpu::hwinfo::Hardware) -> bool {
    hw.ram_gb > 0 && hw.ram_gb <= 18
}

fn safe_texture_detail(hw: &larp_gpu::hwinfo::Hardware, local_budget_mb: u64) -> &'static str {
    let base = match rec_vram_tier(hw, local_budget_mb) {
        RecVramTier::Vram6Gb => "2 levels down",
        RecVramTier::Vram8GbOrUnknown => "1 level down",
        RecVramTier::High => "full",
    };
    if base == "full" && is_low_ram(hw) {
        "1 level down"
    } else {
        base
    }
}

fn vendor_upscaler(vendor: larp_gpu::hwinfo::Vendor, xess_sr_installed: bool) -> &'static str {
    match vendor {
        larp_gpu::hwinfo::Vendor::Intel => {
            if xess_sr_installed {
                "xess"
            } else {
                "fsr"
            }
        }
        larp_gpu::hwinfo::Vendor::Nvidia => "dlss",
        larp_gpu::hwinfo::Vendor::Amd | larp_gpu::hwinfo::Vendor::Other => "fsr",
    }
}

fn set_plan_entry(
    settings: &mut Vec<(&'static str, &'static str)>,
    key: &'static str,
    value: &'static str,
) {
    if let Some((_, existing)) = settings.iter_mut().find(|(k, _)| *k == key) {
        *existing = value;
    } else {
        settings.push((key, value));
    }
}

fn push_quality_tier(settings: &mut Vec<(&'static str, &'static str)>, tier_id: &str) {
    if let Some(preset) = larp_game::settings::QUALITY_PRESETS
        .iter()
        .find(|p| p.id == tier_id)
    {
        for &(k, v) in preset.entries {
            set_plan_entry(settings, k, v);
        }
    }
}

/// Computes the hardware-aware Recommended preset matching the launcher's
/// `compute_preset_patch(PresetId::Recommended, ...)` tiers.
pub(super) fn compute_recommended_preset(
    hw: &larp_gpu::hwinfo::Hardware,
    local_budget_mb: u64,
    xess_sr_installed: bool,
    xess_fg_installed: bool,
) -> RecommendedPlan {
    use larp_gpu::hwinfo::Vendor;

    let mut settings: Vec<(&'static str, &'static str)> = Vec::new();
    let upscaler = vendor_upscaler(hw.vendor, xess_sr_installed);
    let tier = rec_vram_tier(hw, local_budget_mb);
    let tex_detail = safe_texture_detail(hw, local_budget_mb);
    let console;
    let clear_stream_budget;

    if is_uma_adapter(hw, local_budget_mb) {
        push_quality_tier(&mut settings, "low");
        if hw.vendor == Vendor::Intel {
            set_plan_entry(&mut settings, "global_illumination_quality", "medium");
        }
        console = "series-s";
        clear_stream_budget = false;
        set_plan_entry(&mut settings, "texture_detail", tex_detail);
        set_plan_entry(&mut settings, "upscaler", upscaler);
        set_plan_entry(&mut settings, "upscaler_mode", "balanced");
        set_plan_entry(&mut settings, "frame_generation", "off");
    } else if hw.vendor == Vendor::Intel && hw.vram_mb >= 9_500 {
        push_quality_tier(&mut settings, "low");
        for &(k, v) in &[
            ("global_illumination_quality", "medium"),
            ("directional_shadow_quality", "medium"),
            ("local_shadow_quality", "medium"),
            ("lighting_quality", "medium"),
            ("reflection_quality", "medium"),
            ("subsurface_scatter_quality", "medium"),
            ("volumetrics_quality", "medium"),
            ("volumetrics_lighting_quality", "medium"),
            ("water_quality", "medium"),
            ("water_lighting_quality", "medium"),
            ("water_reflection_ssr", "on"),
            ("hair_simulation_quality", "medium"),
            ("shadow_soft_shadows", "medium"),
            ("motion_blur", "off"),
            ("water_reflection_res_x", "1024"),
            ("water_reflection_res_y", "512"),
        ] {
            set_plan_entry(&mut settings, k, v);
        }
        console = "series-s";
        clear_stream_budget = true;
        set_plan_entry(&mut settings, "texture_detail", tex_detail);
        set_plan_entry(&mut settings, "upscaler", upscaler);
        set_plan_entry(&mut settings, "upscaler_mode", "balanced");
        set_plan_entry(&mut settings, "upscaler_sharpening", "0.5");
        set_plan_entry(
            &mut settings,
            "frame_generator",
            if xess_fg_installed { "xess" } else { "default" },
        );
        set_plan_entry(
            &mut settings,
            "frame_generation",
            if xess_fg_installed { "2x" } else { "off" },
        );
    } else if tier == RecVramTier::Vram6Gb {
        push_quality_tier(&mut settings, "low");
        console = "series-s";
        clear_stream_budget = true;
        set_plan_entry(&mut settings, "texture_detail", "2 levels down");
        set_plan_entry(&mut settings, "upscaler", upscaler);
        set_plan_entry(&mut settings, "upscaler_mode", "balanced");
        set_plan_entry(&mut settings, "frame_generation", "off");
    } else if tier == RecVramTier::Vram8GbOrUnknown {
        push_quality_tier(&mut settings, "medium");
        console = "series-s";
        clear_stream_budget = true;
        set_plan_entry(&mut settings, "texture_detail", "1 level down");
        set_plan_entry(&mut settings, "upscaler", upscaler);
        set_plan_entry(&mut settings, "upscaler_mode", "balanced");
        set_plan_entry(&mut settings, "frame_generation", "off");
    } else {
        if hw.vram_mb >= 15_000 {
            push_quality_tier(&mut settings, "high");
            console = "series-x";
        } else {
            push_quality_tier(&mut settings, "medium");
            console = "series-s";
        }
        clear_stream_budget = true;
        set_plan_entry(&mut settings, "upscaler", upscaler);
        set_plan_entry(&mut settings, "upscaler_mode", "quality");
        set_plan_entry(&mut settings, "texture_detail", tex_detail);
    }

    set_plan_entry(&mut settings, "frame_rate", "60");
    if hw.vendor == Vendor::Amd {
        set_plan_entry(&mut settings, "antilag2", "off");
    }

    RecommendedPlan {
        settings,
        console,
        clear_stream_budget,
    }
}

pub(super) fn apply_recommended_preset_with(
    s: &mut State,
    hw: &larp_gpu::hwinfo::Hardware,
    local_budget_mb: u64,
    xess_sr_installed: bool,
    xess_fg_installed: bool,
) {
    let plan = compute_recommended_preset(hw, local_budget_mb, xess_sr_installed, xess_fg_installed);
    let mut staged: Vec<(usize, super::Pick)> = Vec::new();
    for &(key, value) in &plan.settings {
        let Some(index) = s.opts.iter().position(|o| o.def.key == key) else {
            continue;
        };
        let opt = &s.opts[index];
        if opt.env.is_some() {
            continue;
        }
        let Some(pick) = super::parse(opt.def, value) else {
            continue;
        };
        if opt.wanted == pick {
            continue;
        }
        staged.push((index, pick));
    }

    for &(index, pick) in &staged {
        let opt = &mut s.opts[index];
        let def = opt.def;
        opt.wanted = pick;
        let text = pick.map_or("default", |i| def.choices[i].text);
        s.file.set(def.key, text, def.page);
    }

    let mut queued_any = false;
    let mut needs_restart = false;
    for &(index, pick) in &staged {
        let opt = &mut s.opts[index];
        let def = opt.def;
        match opt.when(s.live) {
            super::When::Now if def.key == super::SYNC_INTERVAL_KEY => {
                opt.running = pick;
                super::apply_host_sync_interval(opt.written());
            }
            super::When::Now | super::When::Reset if !def.target.in_block() => {
                opt.running = pick;
                super::ours(def.target, pick.map(|i| def.choices[i].value));
            }
            super::When::Now | super::When::Reset => {
                opt.queued = Some(pick);
                queued_any = true;
            }
            super::When::Start(_) => {
                needs_restart = true;
            }
        }
    }
    if queued_any {
        super::QUEUED.store(true, std::sync::atomic::Ordering::Release);
    }

    if !staged.is_empty() {
        let saved = match super::save(&s.path, &s.file.text()) {
            Ok(()) => format!("written to {}", s.path.display()),
            Err(e) => format!("not written to {} ({e})", s.path.display()),
        };
        larp_core::out::println!(
            "settings       menu: preset recommended ({} options); {saved}",
            staged.len()
        );
    }

    let mut changed_count = staged.len();
    if !menu::console_fixed() && menu::value(s, "console").as_deref() != Some(plan.console) {
        menu::set_value(s, "console", Some(plan.console));
        changed_count += 1;
        needs_restart = true;
    } else if !menu::console_fixed() {
        let running_s = crate::console::current() == crate::console::Console::SeriesS;
        let target_s = plan.console == "series-s";
        if running_s != target_s {
            needs_restart = true;
        }
    }
    if plan.clear_stream_budget && menu::value(s, "stream_budget").is_some() {
        menu::set_value(s, "stream_budget", None);
        changed_count += 1;
        needs_restart = true;
    }

    let count_str = changed_count.to_string();
    let note_key = if needs_restart {
        "look.preset.recommended.applied_restart"
    } else {
        "look.preset.recommended.applied"
    };
    s.menu.note = Some(larp_core::i18n::format(note_key, &[&count_str]));
}

pub(super) fn apply_recommended_preset(s: &mut State) {
    let (_, vram) = larp_gpu::overlay::perf::live_summary();
    let local_budget_mb = vram.map_or(0, |(_, budget)| budget >> 20);
    let hw = super::recommend::hardware();
    let xess_sr_installed = larp_gpu::xess::ready() || larp_gpu::xess::prepare().is_ok();
    let xess_fg_installed = larp_gpu::xefg::installed();
    apply_recommended_preset_with(s, hw, local_budget_mb, xess_sr_installed, xess_fg_installed);
}

/// Returns the index into `larp_game::settings::QUALITY_PRESETS` whose non-env-locked
/// entries all match the current `State`, or `None` when settings are custom/default.
pub(super) fn active_quality_preset(s: &State) -> Option<usize> {
    larp_game::settings::QUALITY_PRESETS.iter().position(|preset| {
        let mut checked = 0usize;
        for &(key, expected) in preset.entries {
            let Some(opt) = s.opts.iter().find(|o| o.def.key == key) else {
                return false;
            };
            if opt.env.is_some() {
                continue;
            }
            checked += 1;
            let current = opt.wanted.map(|i| opt.def.choices[i].text);
            if current != Some(expected) {
                return false;
            }
        }
        checked > 0
    })
}

/// Applies one of the shared `larp_game::settings::QUALITY_PRESETS` (`Low`/`Medium`/`High`/`Ultra`)
/// in one transactional batch: stage all non-env-locked options -> apply live -> single file save.
pub(super) fn apply_quality_preset(s: &mut State, preset_idx: usize) {
    let Some(preset) = larp_game::settings::QUALITY_PRESETS.get(preset_idx) else {
        return;
    };
    // 1. Stage all non-env-locked target changes into State + in-memory INI document.
    let mut staged: Vec<(usize, super::Pick)> = Vec::new();
    for &(key, value) in preset.entries {
        let Some(index) = s.opts.iter().position(|o| o.def.key == key) else {
            continue;
        };
        let opt = &s.opts[index];
        if opt.env.is_some() {
            continue;
        }
        let Some(pick) = super::parse(opt.def, value) else {
            continue;
        };
        if opt.wanted == pick {
            continue;
        }
        staged.push((index, pick));
    }
    for &(index, pick) in &staged {
        let opt = &mut s.opts[index];
        let def = opt.def;
        opt.wanted = pick;
        let text = pick.map_or("default", |i| def.choices[i].text);
        s.file.set(def.key, text, def.page);
    }
    // 2. Apply live (layer-owned options immediately, block options queued for frame tick).
    let mut queued_any = false;
    for &(index, pick) in &staged {
        let opt = &mut s.opts[index];
        let def = opt.def;
        match opt.when(s.live) {
            super::When::Now if def.key == super::SYNC_INTERVAL_KEY => {
                opt.running = pick;
                super::apply_host_sync_interval(opt.written());
            }
            super::When::Now | super::When::Reset if !def.target.in_block() => {
                opt.running = pick;
                super::ours(def.target, pick.map(|i| def.choices[i].value));
            }
            super::When::Now | super::When::Reset => {
                opt.queued = Some(pick);
                queued_any = true;
            }
            super::When::Start(_) => {}
        }
    }
    if queued_any {
        super::QUEUED.store(true, std::sync::atomic::Ordering::Release);
    }
    // 3. Single file save for the entire preset batch.
    if !staged.is_empty() {
        let saved = match super::save(&s.path, &s.file.text()) {
            Ok(()) => format!("written to {}", s.path.display()),
            Err(e) => format!("not written to {} ({e})", s.path.display()),
        };
        larp_core::out::println!(
            "settings       menu: preset {} ({} options); {saved}",
            preset.id,
            staged.len()
        );
    }
    let label = larp_core::i18n::text(preset.label_key);
    s.menu.note = Some(larp_core::i18n::format("look.preset.applied", &[&label]));
}

/// Resets every option covered by the shared `QUALITY_PRESETS` back to default (`None`).
pub(super) fn reset_quality_preset(s: &mut State) {
    let Some(first) = larp_game::settings::QUALITY_PRESETS.first() else {
        return;
    };
    let indices: Vec<usize> = first
        .entries
        .iter()
        .filter_map(|&(key, _)| {
            let index = s.opts.iter().position(|o| o.def.key == key)?;
            s.opts[index].env.is_none().then_some(index)
        })
        .collect();
    for index in indices {
        menu::change(s, index, None);
    }
    s.menu.note = Some(larp_core::i18n::text("look.preset.reset").to_owned());
}

// ---------------------------------------------------------------- restart

/// Starts larp again with the same command line and ends this run. The
/// variables `larp run` set from the menu's file are left out, so the new
/// run reads that file again. False if the new run could not be started.
pub(super) fn restart() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1));
    for var in SET_BY_MENU.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        cmd.env_remove(var);
    }
    match cmd.spawn() {
        Ok(_) => {
            larp_core::out::println!("settings       menu: restarting");
            crate::modules::gameinput::shutdown();
            std::process::exit(0);
        }
        Err(e) => {
            larp_core::out::println!("settings       menu: restart not started ({e})");
            false
        }
    }
}

// ------------------------------------------------------------ shader heap

/// NVIDIA's shader heap for larp.exe as read at the start: none if it
/// could not be read (no NVIDIA driver), else the profile's size in MiB
/// (none: the driver's default, 512).
static HEAP: Mutex<Option<Option<u32>>> = Mutex::new(None);

/// The shader heap as `larp run` read it at the start; said in the log, as
/// device-removed reports need it (the driver's 512 MiB default is a known
/// cause of 0x887A0005, #2925).
pub fn shader_heap_is(read: Option<Option<u32>>) {
    if let Some(line) = heap_line(read) {
        larp_core::out::println!("nvidia         {line}");
    }
    *HEAP.lock().unwrap_or_else(|e| e.into_inner()) = read;
}

/// The log's line for the heap read at the start (`None`: no NVIDIA driver,
/// nothing to say).
fn heap_line(read: Option<Option<u32>>) -> Option<String> {
    Some(match read? {
        None => "shader heap: 512 MiB, the driver's default".to_owned(),
        Some(mb) => format!("shader heap: {mb} MiB, from the driver profile"),
    })
}

pub(super) fn heap() -> Option<Option<u32>> {
    *HEAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// The sizes `larp nv-profile` sets.
pub(super) const HEAPS: [u32; 2] = [1024, 2048];

/// The heap's size asked of `larp nv-profile` in this run, if any.
static ASKED: Mutex<Option<u32>> = Mutex::new(None);

pub(super) fn asked() -> Option<u32> {
    *ASKED.lock().unwrap_or_else(|e| e.into_inner())
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: *mut std::ffi::c_void,
        verb: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> isize;
}

/// Runs `larp nv-profile --mb <mb>` as Administrator (Windows asks first)
/// for larp.exe and the title's executable. True if it was started.
pub(super) fn set_heap(mb: u32) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut params = format!("nv-profile --mb {mb}");
    // `larp run <title exe> ...`: the title's executable by its name.
    if let Some(title) = std::env::args().nth(2).as_deref().and_then(|a| std::path::Path::new(a).file_name().map(|n| n.to_string_lossy().into_owned()))
        && title.to_ascii_lowercase().ends_with(".exe")
    {
        params.push_str(&format!(" --exe \"{title}\""));
    }
    let wide = |t: &str| t.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, file, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(&params));
    // SAFETY: zero-ended strings that live through the call; no window.
    let r = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), 0) };
    let started = r > 32;
    if started {
        *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = Some(mb);
    }
    larp_core::out::println!("settings       menu: shader heap {mb} MiB {}", if started { "asked as Administrator" } else { "not asked (refused)" });
    started
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty or blank variable chooses nothing, as its readers take it:
    /// the menu's choice is used at the start and the row is not shown as
    /// fixed by the environment.
    #[test]
    fn a_blank_variable_leaves_the_choice_to_the_menu() {
        use std::ffi::OsStr;
        for value in [None, Some(""), Some(" "), Some("\t"), Some(" \r")] {
            assert!(!env_chooses(value.map(OsStr::new)), "{value:?}");
        }
        for value in ["pad", " mnk ", "0"] {
            assert!(env_chooses(Some(OsStr::new(value))), "{value:?}");
        }
    }

    /// The heap's size reaches the log at the start (#2925), and nothing is
    /// said without an NVIDIA driver.
    #[test]
    fn heap_line_says_the_size_and_nothing_without_an_nvidia_driver() {
        assert_eq!(heap_line(None), None);
        assert_eq!(
            heap_line(Some(None)).as_deref(),
            Some("shader heap: 512 MiB, the driver's default")
        );
        assert_eq!(heap_line(Some(Some(2048))).as_deref(), Some("shader heap: 2048 MiB, from the driver profile"));
    }

    /// A start option toggled in a UTF-16 controls.ini (PowerShell 5's `>`)
    /// changes its line and keeps the others, instead of writing a file of
    /// that one line.
    #[test]
    fn a_toggle_in_a_utf16_controls_ini_keeps_its_other_lines() {
        let dir = std::env::temp_dir().join(format!("larp-extra-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let path = dir.join("controls.ini");
        let text = "jump = E\r\nkeyboard_driving = 0\r\nsensitivity = 2\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&path, bytes).expect("the file written");
        set_controls_value_at(&path, "keyboard_driving", "1").expect("written");
        let after = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            after,
            "jump = E\r\nkeyboard_driving = 1\r\nsensitivity = 2\r\n"
        );
    }

    /// A start option's row reads a UTF-16 controls.ini, and a first key
    /// after a UTF-8 byte order mark, as the game does: the value in the
    /// file, not the default.
    #[test]
    fn a_row_reads_its_value_from_a_utf16_or_bom_controls_ini() {
        let dir = std::env::temp_dir().join(format!("larp-extra-read16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let wide = dir.join("wide.ini");
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("jump = E\r\nsensitivity = 2\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&wide, bytes).expect("the file written");
        let bom = dir.join("bom.ini");
        std::fs::write(&bom, "\u{FEFF}sensitivity = 1.5\r\njump = E\r\n").expect("the file written");
        let (from_wide, from_bom) = (controls_value_at(&wide, "sensitivity"), controls_value_at(&bom, "sensitivity"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(from_wide.as_deref(), Some("2"));
        assert_eq!(from_bom.as_deref(), Some("1.5"));
    }

    /// A key on the first line of a controls.ini saved as UTF-8 with a byte
    /// order mark is changed in place, not written a second time at the end.
    #[test]
    fn a_toggle_of_the_first_key_after_a_bom_changes_that_line() {
        let dir = std::env::temp_dir().join(format!("larp-extra-bom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let path = dir.join("controls.ini");
        std::fs::write(&path, "\u{FEFF}sensitivity = 2\r\njump = E\r\n").expect("the file written");
        set_controls_value_at(&path, "sensitivity", "3").expect("written");
        let after = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after, "\u{FEFF}sensitivity = 3\r\njump = E\r\n");
    }

    /// A missing controls.ini is made with the one line; one that is there
    /// but cannot be read (here a folder by that name) is not written over.
    #[test]
    fn a_controls_ini_that_cannot_be_read_is_not_written_over() {
        let dir = std::env::temp_dir().join(format!("larp-extra-unread-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder.ini")).expect("a scratch folder");
        let missing = dir.join("missing.ini");
        set_controls_value_at(&missing, "keyboard_driving", "1").expect("made");
        let made = std::fs::read_to_string(&missing).unwrap_or_default();
        let refused = set_controls_value_at(&dir.join("folder.ini"), "keyboard_driving", "1");
        let still_a_folder = dir.join("folder.ini").is_dir();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(made, "keyboard_driving = 1\r\n");
        assert!(refused.is_err());
        assert!(still_a_folder);
    }

    #[test]
    fn performance_preset_only_uses_known_picture_settings() {
        for &(key, value) in PERFORMANCE_SETTINGS {
            let setting = larp_game::settings::SETTINGS
                .iter()
                .find(|setting| setting.key == key)
                .unwrap();
            assert_eq!(
                setting.page,
                larp_game::settings::Page::Picture,
                "{key} must remain a tested picture setting"
            );
            assert!(super::super::parse(setting, value).is_some(), "{key} must offer {value}");
        }
    }

    /// Alt+Enter keeps the mode it switched to in the menu's file, the way
    /// the menu's row does: borderless written, windowed (the default) taken
    /// out, and a switch to what is already kept writes nothing.
    #[test]
    fn alt_enter_keeps_the_display_mode_for_the_next_start() {
        if fixed(STARTS.iter().position(|o| o.key == "display_mode").expect("display_mode")) {
            return; // LARP_DISPLAY_MODE set where the tests run: the option is fixed
        }
        let dir = std::env::temp_dir().join(format!("larp-extra-alt-enter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let mut s = State {
            path: dir.join("settings.ini"),
            file: super::super::file::File::parse(""),
            opts: Vec::new(),
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };
        let kept = |s: &State| menu::value(s, "display_mode");
        alt_enter_switched(&mut s, true);
        let after_on = kept(&s);
        let file_on = std::fs::read_to_string(dir.join("menu_style.ini")).unwrap_or_default();
        alt_enter_switched(&mut s, true);
        let after_again = kept(&s);
        alt_enter_switched(&mut s, false);
        let after_off = kept(&s);
        let file_off = std::fs::read_to_string(dir.join("menu_style.ini")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after_on.as_deref(), Some("borderless"));
        assert!(file_on.contains("display_mode = borderless"), "{file_on:?}");
        assert_eq!(after_again.as_deref(), Some("borderless"));
        assert_eq!(after_off, None);
        assert!(!file_off.contains("display_mode"), "{file_off:?}");
    }

    #[test]
    fn a_controls_row_shows_the_value_the_game_reads() {
        // `crate::modules::gameinput::mouse` takes a key's last line, skips
        // empty values and a byte order mark; the row must show the same.
        let text = "\u{FEFF}sensitivity = 2\ninvert_y = 1\nINVERT_Y = 0\nwheel_invert = 1\nwheel_invert =\n";
        assert_eq!(controls_value_in(text, "sensitivity").as_deref(), Some("2"));
        assert_eq!(controls_value_in(text, "invert_y").as_deref(), Some("0"));
        assert_eq!(controls_value_in(text, "wheel_invert").as_deref(), Some("1"));
        assert_eq!(controls_value_in(text, "vehicle_auto_center"), None);
    }

    #[test]
    fn every_start_option_has_a_default_first_and_distinct_values() {
        for o in STARTS {
            let mut seen: Vec<&str> = Vec::new();
            for (v, _) in o.values {
                assert!(!seen.contains(v), "{}: {v} twice", o.key);
                seen.push(v);
            }
        }
    }

    #[test]
    fn store_controls_matches_numeric_sensitivity_and_updates_live_store() {
        let sens_idx = start("sensitivity").expect("sensitivity start");
        let inv_idx = start("invert_y").expect("invert_y start");
        let wheel_idx = start("wheel_invert").expect("wheel_invert start");
        let ac_idx = start("vehicle_auto_center").expect("vehicle_auto_center start");

        // `1.50` written by `mouse::set_sensitivity` must match `"1.5"` in STARTS.
        assert_eq!(
            STARTS[sens_idx].values[sensitivity_value_index(STARTS[sens_idx].values, 1.50)].0,
            "1.5"
        );
        assert_eq!(
            STARTS[sens_idx].values[sensitivity_value_index(STARTS[sens_idx].values, 1.00)].0,
            "1"
        );

        let _guard = mouse::isolate_store_for_test("extra-live");
        let mut s = State {
            path: std::env::temp_dir().join("larp-extra-live-dummy.ini"),
            file: super::super::file::File::parse(""),
            opts: Vec::new(),
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };

        let pick_15 = STARTS[sens_idx].values.iter().position(|(v, _)| *v == "1.5").unwrap();
        set(&mut s, sens_idx, pick_15);
        assert!((mouse::look_sensitivity() - 1.5).abs() < 1e-4);
        assert_eq!(current(&s, sens_idx), pick_15);

        set(&mut s, inv_idx, 1);
        assert!(mouse::look_invert_y());
        assert_eq!(current(&s, inv_idx), 1);

        set(&mut s, wheel_idx, 1);
        assert!(mouse::wheel_invert());
        assert_eq!(current(&s, wheel_idx), 1);

        let pick_auto = STARTS[ac_idx].values.iter().position(|(v, _)| *v == "auto").unwrap();
        set(&mut s, ac_idx, pick_auto);
        assert_eq!(mouse::vehicle_auto_center_mode(), mouse::AutoCenterMode::Auto);
        assert_eq!(current(&s, ac_idx), pick_auto);
    }

    #[test]
    fn perf_overlay_legacy_values_resolve_to_new_presets() {
        let dir = std::env::temp_dir().join(format!("larp-extra-perf-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let idx = start("perf_overlay").expect("perf_overlay start");
        let mut s = State {
            path: dir.join("settings.ini"),
            file: super::super::file::File::parse(""),
            opts: Vec::new(),
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };
        for (raw, expected) in [
            ("0", "off"),
            ("off", "off"),
            ("mini", "minimal"),
            ("small", "minimal"),
            ("minimal", "minimal"),
            ("bar", "bar"),
            ("strip", "bar"),
            ("horizontal", "bar"),
            ("1", "normal"),
            ("medium", "normal"),
            ("normal", "normal"),
            ("compact", "normal"),
            ("COMPACT", "normal"),
            ("dev", "dev"),
            ("full", "dev"),
            ("detailed", "dev"),
        ] {
            menu::set_value(&mut s, "perf_overlay", Some(raw));
            let got = STARTS[idx].values[current(&s, idx)].0;
            assert_eq!(got, expected, "raw={raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_quality_preset_batches_stage_apply_and_single_file_save() {
        let dir = std::env::temp_dir().join(format!(
            "larp-extra-preset-batch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("settings.ini");
        let mut s = State {
            path: path.clone(),
            file: super::super::file::File::parse(""),
            opts: larp_game::settings::SETTINGS
                .iter()
                .map(|def| super::super::Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: true,
            applied: true,
        };

        // Env-lock texture_detail so batch apply skips it cleanly.
        let tex_idx = s.opts.iter().position(|o| o.def.key == "texture_detail").unwrap();
        s.opts[tex_idx].env = Some(("2 levels down".to_owned(), 2.0));

        // Apply Low preset (index 0): must stage, apply/queue, and persist all entries in one write.
        apply_quality_preset(&mut s, 0);
        assert!(path.is_file(), "preset apply must write settings.ini");
        assert!(!path.with_extension("ini.new").exists(), "temp file must be renamed cleanly");

        let saved_text = std::fs::read_to_string(&path).expect("read saved settings.ini");
        let low = &larp_game::settings::QUALITY_PRESETS[0];
        for &(key, expected) in low.entries {
            if key == "texture_detail" {
                assert_eq!(s.opts[tex_idx].wanted, None);
                assert!(!saved_text.contains("texture_detail = 1 level down"));
                continue;
            }
            let opt = s.opts.iter().find(|o| o.def.key == key).unwrap();
            assert_eq!(opt.wanted.map(|i| opt.def.choices[i].text), Some(expected));
            assert!(
                saved_text.contains(&format!("{key} = {expected}")),
                "missing {key} = {expected} in saved settings.ini"
            );
            match opt.when(s.live) {
                super::super::When::Now | super::super::When::Reset if opt.def.target.in_block() => {
                    assert_eq!(
                        opt.queued,
                        Some(opt.wanted),
                        "live block option {key} should be queued"
                    );
                }
                super::super::When::Start(_) => {
                    assert_eq!(
                        opt.queued, None,
                        "start-only option {key} must not be queued"
                    );
                }
                _ => {}
            }
        }
        assert!(
            saved_text.contains("global_illumination_quality = medium"),
            "Low preset must preserve GI >= medium floor"
        );

        // Re-applying the already-active preset is a no-op and must not rewrite settings.ini.
        std::fs::remove_file(&path).unwrap();
        apply_quality_preset(&mut s, 0);
        assert!(
            !path.exists(),
            "re-applying an unchanged preset must perform 0 disk writes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recommended_preset_matches_hardware_tiers() {
        use larp_gpu::hwinfo::{Hardware, Os, Vendor};

        let mk_hw = |gpu: &str, vendor: Vendor, vram_mb: u64, ram_gb: u64| Hardware {
            gpu: gpu.to_owned(),
            vendor,
            vram_mb,
            ram_gb,
            threads: 16,
            os: Os::Windows11,
            display: None,
        };
        let get = |plan: &RecommendedPlan, key: &str| -> Option<&str> {
            plan.settings.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        };

        let b580 = mk_hw("Intel(R) Arc(TM) B580 Graphics", Vendor::Intel, 12288, 32);
        let b580_plan = compute_recommended_preset(&b580, 11800, true, true);
        assert_eq!(b580_plan.console, "series-s");
        assert!(b580_plan.clear_stream_budget);
        assert_eq!(get(&b580_plan, "texture_detail"), Some("full"));
        assert_eq!(get(&b580_plan, "upscaler"), Some("xess"));
        assert_eq!(get(&b580_plan, "upscaler_mode"), Some("balanced"));
        assert_eq!(get(&b580_plan, "upscaler_sharpening"), Some("0.5"));
        assert_eq!(get(&b580_plan, "frame_generator"), Some("xess"));
        assert_eq!(get(&b580_plan, "frame_generation"), Some("2x"));
        assert_eq!(get(&b580_plan, "global_illumination_quality"), Some("medium"));
        assert_eq!(get(&b580_plan, "water_reflection_ssr"), Some("on"));
        assert_eq!(get(&b580_plan, "motion_blur"), Some("off"));

        let b580_low_ram = mk_hw("Intel(R) Arc(TM) B580 Graphics", Vendor::Intel, 12288, 16);
        let b580_low_ram_plan = compute_recommended_preset(&b580_low_ram, 11800, false, false);
        assert_eq!(b580_low_ram_plan.console, "series-s");
        assert!(b580_low_ram_plan.clear_stream_budget);
        assert_eq!(get(&b580_low_ram_plan, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&b580_low_ram_plan, "upscaler"), Some("fsr"));
        assert_eq!(get(&b580_low_ram_plan, "frame_generator"), Some("default"));
        assert_eq!(get(&b580_low_ram_plan, "frame_generation"), Some("off"));

        let uma = mk_hw("Intel(R) Arc(TM) 130V GPU", Vendor::Intel, 128, 16);
        let uma_plan = compute_recommended_preset(&uma, 8300, true, true);
        assert_eq!(uma_plan.console, "series-s");
        assert!(!uma_plan.clear_stream_budget);
        assert_eq!(get(&uma_plan, "frame_generation"), Some("off"));
        assert_eq!(get(&uma_plan, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&uma_plan, "global_illumination_quality"), Some("medium"));

        let rtx5060 = mk_hw("NVIDIA GeForce RTX 5060", Vendor::Nvidia, 8192, 32);
        let rtx5060_plan = compute_recommended_preset(&rtx5060, 7800, false, false);
        assert_eq!(rtx5060_plan.console, "series-s");
        assert!(rtx5060_plan.clear_stream_budget);
        assert_eq!(get(&rtx5060_plan, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&rtx5060_plan, "upscaler"), Some("dlss"));
        assert_eq!(get(&rtx5060_plan, "upscaler_mode"), Some("balanced"));
        assert_eq!(get(&rtx5060_plan, "frame_generation"), Some("off"));

        let amd12 = mk_hw("AMD Radeon RX 7700 XT", Vendor::Amd, 12288, 32);
        let amd12_plan = compute_recommended_preset(&amd12, 11800, false, false);
        assert_eq!(amd12_plan.console, "series-s");
        assert!(amd12_plan.clear_stream_budget);
        assert_eq!(get(&amd12_plan, "texture_detail"), Some("full"));
        assert_eq!(get(&amd12_plan, "upscaler"), Some("fsr"));
        assert_eq!(get(&amd12_plan, "upscaler_mode"), Some("quality"));
        assert_eq!(get(&amd12_plan, "antilag2"), Some("off"));

        for plan in [&b580_plan, &b580_low_ram_plan, &uma_plan, &rtx5060_plan, &amd12_plan] {
            assert_eq!(get(plan, "frame_rate"), Some("60"));
            assert_ne!(get(plan, "frame_rate"), Some("30"));
            assert_eq!(get(plan, "rt_local_shadows"), Some("low"));
            for &(key, val) in &plan.settings {
                assert!(
                    !larp_game::settings::is_unused_by_title(key),
                    "dead key {key} must not appear in Recommended preset"
                );
                let def = larp_game::settings::SETTINGS
                    .iter()
                    .find(|d| d.key == key)
                    .unwrap_or_else(|| panic!("unknown setting key {key}"));
                assert!(
                    super::super::parse(def, val).is_some(),
                    "invalid value {val} for {key}"
                );
            }
        }
    }

    #[test]
    fn apply_recommended_preset_saves_ini_and_respects_uma_stream_budget() {
        let dir = std::env::temp_dir().join(format!(
            "larp-recommended-apply-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.ini");

        let opts: Vec<super::super::Opt> = larp_game::settings::SETTINGS
            .iter()
            .map(|def| super::super::Opt {
                def,
                wanted: None,
                running: None,
                queued: None,
                title: None,
                env: None,
            })
            .collect();
        let mut s = State {
            path: path.clone(),
            file: super::super::file::File::parse(""),
            opts,
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: true,
            applied: false,
        };

        menu::set_value(&mut s, "stream_budget", Some("4096"));
        let uma = larp_gpu::hwinfo::Hardware {
            gpu: "Intel(R) Arc(TM) 130V GPU".to_owned(),
            vendor: larp_gpu::hwinfo::Vendor::Intel,
            vram_mb: 128,
            ram_gb: 16,
            threads: 8,
            os: larp_gpu::hwinfo::Os::Windows11,
            display: None,
        };
        apply_recommended_preset_with(&mut s, &uma, 8300, true, true);
        assert_eq!(menu::value(&s, "stream_budget").as_deref(), Some("4096"));
        assert!(s.menu.note.is_some());

        let b580 = larp_gpu::hwinfo::Hardware {
            gpu: "Intel(R) Arc(TM) B580 Graphics".to_owned(),
            vendor: larp_gpu::hwinfo::Vendor::Intel,
            vram_mb: 12288,
            ram_gb: 32,
            threads: 16,
            os: larp_gpu::hwinfo::Os::Windows11,
            display: None,
        };
        apply_recommended_preset_with(&mut s, &b580, 11800, true, true);
        assert_eq!(menu::value(&s, "stream_budget"), None);
        assert_eq!(menu::value(&s, "console").as_deref(), Some("series-s"));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("upscaler = xess"));
        assert!(saved.contains("frame_rate = 60"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn performance_preset_current_and_restore_respect_diverged_and_env_locked_opts() {
        let dir = std::env::temp_dir().join(format!("larp_extra_preset_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ini_path = dir.join("settings.ini");
        let mut s = State {
            path: ini_path,
            file: super::super::file::File::parse(""),
            opts: larp_game::settings::SETTINGS
                .iter()
                .map(|def| super::super::Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            menu: super::super::menu::Menu::default(),
            manager: None,
            live: false,
            applied: false,
        };

        let preset_idx = start("graphics_preset").expect("graphics_preset row");
        assert_eq!(current(&s, preset_idx), 0);

        apply_performance_preset(&mut s);
        assert_eq!(current(&s, preset_idx), 1);

        // Diverging one Performance option (e.g. manual edit or Recommended) drops current from 1 to 0.
        let upscaler_idx = s.opts.iter().position(|o| o.def.key == "upscaler_mode").unwrap();
        let orig_upscaler = s.opts[upscaler_idx].wanted;
        s.opts[upscaler_idx].wanted = None;
        assert_eq!(current(&s, preset_idx), 0);

        // Restore skips env-locked options without overwriting their wanted value.
        s.opts[upscaler_idx].wanted = orig_upscaler;
        s.opts[upscaler_idx].env = Some(("ultra performance".to_owned(), 0.0));
        restore_performance_preset(&mut s);
        assert_eq!(s.opts[upscaler_idx].wanted, orig_upscaler);
        assert_eq!(current(&s, preset_idx), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
