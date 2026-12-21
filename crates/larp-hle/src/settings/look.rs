//! The `F10` in-game settings menu: a 3-zone obsidian-glass interface built on
//! a 1920 × 1080 reference canvas with embedded `Open Sans` and `JetBrains Mono`
//! typography (plus automatic CJK fallback).
//!
//! - Top header bar: `BATTLEMAGE UNIFIED`, short DXGI GPU adapter pill,
//!   console profile pill, and F9-aligned live telemetry capsule.
//! - Left vertical sidebar (312 px): 3 grouped sections (`GRAPHICS`, `SYSTEM`,
//!   `EXPERIMENTAL ▲`) with quiet right-aligned modified counts.
//! - Center settings list (976 px): flat hairline rows with dynamic height
//!   scaling, toggle switches, width-measured segmented pills (auto-falling
//!   back to clean steppers), monotonic sliders with Default ticks, vector
//!   padlocks on locked rows, inline `[All | Modified]` filter pill, and live
//!   zero-restart `KEYBINDS` rebinding inside `Controls`.
//! - Right inspector panel (552 px): single-source timing pill, 4-pip impact
//!   card, compact state diff well, plain-English copy, contextual 12 GB /
//!   Arc B580 guardrails, and internal scroll fallback at `1.4×`.
//! - Bottom footer bar (52 px): modified/restart status on the left, priority-
//!   collapsing contextual Keyboard / Xbox prompts on the right.
//!
//! Painted on the CPU with GDI into an output-sized RGBA buffer only when
//! state changes, then blended over SDR or HDR10 frames by `larp_gpu::overlay`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use larp_game::settings::{
    LAYOUT, Page, QUALITY_PRESETS, UNTESTED_TABS, When, default_start_index, is_unused_by_title,
    untested_tab,
};

use crate::modules::gameinput::mouse;

use super::State;
use super::menu::{
    self, BACK, CONFIRM, DOWN, FILTER, LEFT, NEXT_PAGE, PREV_PAGE, RESET, RESET_ALL, RIGHT, UP,
};

/// Element currently hovered by the mouse cursor in the modern sidebar look.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum HoverTarget {
    Sidebar(usize),
    Row(usize),
    Choice(usize),
    FilterAll,
    FilterModified,
    ModalYes,
    ModalNo,
}

/// Where the cursor is in the modern sidebar F10 look.
#[derive(Default)]
pub(super) struct Place {
    tab: usize,
    /// Per tab: the row picked (an index into the visible tab rows).
    row: Vec<usize>,
    /// Per tab: the list's vertical offset in the 1920 × 1080 reference layout.
    scroll: Vec<f32>,
    /// Internal scroll offset for the right inspector panel (when content overflows).
    inspector_scroll: f32,
    /// Asking whether to reset the tab's options to their defaults.
    ask_reset: bool,
    /// Two-tap confirm armed on the `Reset keybinds` action row.
    ask_reset_binds: bool,
    /// Center list filter (`true` = Modified only; toggled via `F` or pill click).
    filter_modified: bool,
    /// Choosing a value of the row from its list modal (Enter opened it): the
    /// value index the cursor is on.
    pub(super) choosing: Option<usize>,
    /// Element currently hovered by the mouse cursor (cleared on keyboard/pad nav).
    pub(super) hover: Option<HoverTarget>,
    /// The last input came from a pad: its buttons are shown at the foot.
    pub(super) pad: bool,
}

/// A row of a tab: an option, quality preset, live keybind, or menu action.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Item {
    /// Shared AAA quality preset (`Low` / `Medium` / `High` / `Ultra`).
    QualityPreset,
    Opt(usize),
    Console,
    See,
    /// The size of the F10 look's text.
    Text,
    /// NVIDIA's shader heap.
    Heap,
    /// One of `super::extra::STARTS`.
    Start(usize),
    /// Writes every F10 setting to a shareable `.ini` (`super::share`).
    Export,
    /// Reads such a file, chosen in a dialog, and applies it.
    Import,
    /// Starts the game again (two presses).
    Restart,
    /// Keyboard driving.
    KeyboardDriving,
    /// Live zero-restart keybind row (`mouse::CONTROLS[idx]`).
    Keybind(usize),
    /// Two-tap live reset of all keyboard/mouse bindings.
    ResetKeybinds,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SidebarGroup {
    Graphics,
    System,
    Experimental,
}

impl SidebarGroup {
    fn label_key(self) -> &'static str {
        match self {
            SidebarGroup::Graphics => "look.group.graphics",
            SidebarGroup::System => "look.group.system",
            SidebarGroup::Experimental => "look.group.experimental",
        }
    }
}

struct Section {
    title: &'static str,
    items: Vec<Item>,
}

struct Tab {
    name: &'static str,
    group: SidebarGroup,
    sections: Vec<Section>,
    untested: bool,
}

/// Grouped sidebar order (`GRAPHICS`: Display, Upscaling, Frames; `SYSTEM`:
/// Controls, HUD & Stats, Memory; `EXPERIMENTAL ▲`: Quality, Shadows,
/// Textures, Water & Volumetrics).
fn tabs(s: &State) -> Vec<Tab> {
    let find = |key: &str| {
        if is_unused_by_title(key) {
            return None;
        }
        s.opts.iter().position(|o| o.def.key == key)
    };
    let mut placed = vec![false; s.opts.len()];
    let mut built_by_name: Vec<Tab> = LAYOUT
        .iter()
        .map(|(name, sections)| {
            let group = match *name {
                "look.tab.display" | "look.tab.upscaling" | "look.tab.frames" => {
                    SidebarGroup::Graphics
                }
                _ => SidebarGroup::System,
            };
            Tab {
                name,
                group,
                untested: false,
                sections: sections
                    .iter()
                    .map(|(title, keys)| Section {
                        title,
                        items: keys
                            .iter()
                            .filter_map(|&k| {
                                if k == "*see" {
                                    return Some(Item::See);
                                }
                                if k == "*text" {
                                    return Some(Item::Text);
                                }
                                if k == "*heap" {
                                    return Some(Item::Heap);
                                }
                                if k == "*restart" {
                                    return Some(Item::Restart);
                                }
                                if k == "*export" {
                                    return Some(Item::Export);
                                }
                                if k == "*import" {
                                    return Some(Item::Import);
                                }
                                if k == "*keyboard_driving" {
                                    return Some(Item::KeyboardDriving);
                                }
                                if let Some(key) = k.strip_prefix('+') {
                                    return super::extra::start(key).map(Item::Start);
                                }
                                if k == "*console" {
                                    return Some(Item::Console);
                                }
                                let o = find(k).filter(|&o| s.opts[o].def.page == Page::Picture)?;
                                placed[o] = true;
                                Some(Item::Opt(o))
                            })
                            .collect(),
                    })
                    .collect(),
            }
        })
        .collect();

    // Quality preset lives exclusively on Display (never duplicated on Quality).
    if let Some(display) = built_by_name.iter_mut().find(|t| t.name == "look.tab.display") {
        display.sections.insert(
            0,
            Section {
                title: "look.preset.section",
                items: vec![Item::QualityPreset],
            },
        );
    }

    // Any tested options not named in LAYOUT go under "Other" on Display.
    let other: Vec<Item> = (0..s.opts.len())
        .filter(|&o| {
            !placed[o]
                && s.opts[o].def.page == Page::Picture
                && !is_unused_by_title(s.opts[o].def.key)
        })
        .map(Item::Opt)
        .collect();
    if !other.is_empty()
        && let Some(display) = built_by_name.iter_mut().find(|t| t.name == "look.tab.display")
    {
        display.sections.push(Section { title: "look.section.other", items: other });
    }

    // Live zero-restart keybinds section appended inside Controls.
    if let Some(controls) = built_by_name.iter_mut().find(|t| t.name == "look.tab.controls") {
        let mut items: Vec<Item> = (0..mouse::CONTROLS.len()).map(Item::Keybind).collect();
        items.push(Item::ResetKeybinds);
        controls.sections.push(Section {
            title: "look.section.keybinds",
            items,
        });
    }

    // Reorder primary tabs into GRAPHICS -> SYSTEM.
    const ORDER: [&str; 6] = [
        "look.tab.display",
        "look.tab.upscaling",
        "look.tab.frames",
        "look.tab.controls",
        "look.tab.hud",
        "look.tab.memory",
    ];
    let mut tabs = Vec::with_capacity(ORDER.len() + UNTESTED_TABS.len());
    for wanted in ORDER {
        if let Some(pos) = built_by_name.iter().position(|t| t.name == wanted) {
            tabs.push(built_by_name.remove(pos));
        }
    }
    tabs.extend(built_by_name);

    // Append EXPERIMENTAL ▲ tabs.
    let mut untested: Vec<Vec<Item>> = vec![Vec::new(); UNTESTED_TABS.len()];
    for (o, opt) in s.opts.iter().enumerate() {
        if opt.def.page == Page::Untested && !is_unused_by_title(opt.def.key) {
            untested[untested_tab(opt.def.key)].push(Item::Opt(o));
        }
    }
    for (name, items) in UNTESTED_TABS.iter().zip(untested) {
        tabs.push(Tab {
            name,
            group: SidebarGroup::Experimental,
            sections: vec![Section { title: "look.section.untested", items }],
            untested: true,
        });
    }

    for tab in &mut tabs {
        tab.sections.retain(|sec| !sec.items.is_empty());
    }
    tabs.retain(|tab| !tab.sections.is_empty());
    tabs
}

fn rows(tab: &Tab) -> Vec<Item> {
    tab.sections.iter().flat_map(|s| s.items.iter().copied()).collect()
}

fn filtered_sections(s: &State, tab: &Tab, filter_modified: bool) -> Vec<( &'static str, Vec<Item> )> {
    let mut out = Vec::new();
    for sec in &tab.sections {
        let items: Vec<Item> = if filter_modified {
            sec.items.iter().copied().filter(|&it| item_modified(s, it)).collect()
        } else {
            sec.items.clone()
        };
        if !items.is_empty() {
            out.push((sec.title, items));
        }
    }
    out
}

fn visible_rows(s: &State, tab: &Tab, filter_modified: bool) -> Vec<Item> {
    filtered_sections(s, tab, filter_modified)
        .into_iter()
        .flat_map(|(_, items)| items)
        .collect()
}

fn t(key: &str) -> &str {
    larp_core::i18n::text(key)
}

/// Replaces any `"Game default"` phrasing with concise `"Default"` inside F10.
fn clean_default_display(raw: &str) -> String {
    let title_word = t("menu.value.title");
    let default_word = t("look.default.title_name");
    let auto_word = t("menu.value.default");
    if raw == title_word {
        return default_word.to_owned();
    }
    let replaced = if !title_word.is_empty() && title_word != default_word {
        raw.replace(title_word, default_word)
    } else {
        raw.to_owned()
    };
    let auto_default = format!("{auto_word} ({default_word})");
    if replaced == auto_default {
        default_word.to_owned()
    } else {
        replaced
    }
}

/// Whether `item` currently differs from its default value.
fn item_modified(s: &State, item: Item) -> bool {
    match item {
        Item::QualityPreset => super::extra::active_quality_preset(s).is_some(),
        Item::Opt(o) if s.opts[o].def.key == "unlock_broken_settings" => s.opts[o].wanted == Some(1),
        Item::Opt(o) => s.opts[o].env.is_none() && s.opts[o].wanted.is_some(),
        Item::See => menu::see(s) != menu::SEE_DEFAULT,
        Item::Text => text_size(s).0 != TEXTS[0].0,
        Item::Heap => super::extra::asked().is_some(),
        Item::Start(i) => {
            let def = &super::extra::STARTS[i];
            if def.key == "graphics_preset" {
                super::extra::performance_backup_available(s)
            } else {
                !super::extra::fixed(i) && super::extra::current(s, i) != default_start_index(def)
            }
        }
        Item::Console => {
            let chosen = menu::series_s(s);
            let running = crate::console::current() == crate::console::Console::SeriesS;
            !menu::console_fixed() && chosen != running
        }
        Item::KeyboardDriving => mouse::keyboard_driving_wanted(),
        Item::Keybind(idx) => mouse::CONTROLS
            .get(idx)
            .is_some_and(|m| mouse::binding_is_modified(m.key)),
        Item::Export | Item::Import | Item::Restart | Item::ResetKeybinds => false,
    }
}

/// Count of non-default settings in a tab (for the sidebar modified count).
fn tab_modified_count(s: &State, tab: &Tab) -> usize {
    tab.sections
        .iter()
        .flat_map(|sec| sec.items.iter().copied())
        .filter(|&item| !matches!(item, Item::QualityPreset) && item_modified(s, item))
        .count()
}

/// Count of settings across all tabs waiting for a restart.
fn total_pending_restart_count(s: &State, all_tabs: &[Tab]) -> usize {
    let mut count = 0usize;
    for tab in all_tabs {
        for item in rows(tab) {
            match item {
                Item::Opt(o) => {
                    let opt = &s.opts[o];
                    if opt.env.is_none()
                        && opt.wanted != opt.running
                        && matches!(opt.when(s.live), When::Start(_))
                    {
                        count += 1;
                    }
                }
                Item::Heap => {
                    if super::extra::asked().is_some_and(|a| Some(Some(a)) != super::extra::heap()) {
                        count += 1;
                    }
                }
                Item::Console => {
                    let chosen = menu::series_s(s);
                    let running = crate::console::current() == crate::console::Console::SeriesS;
                    if !menu::console_fixed() && chosen != running {
                        count += 1;
                    }
                }
                _ => {}
            }
        }
    }
    count
}

/// How many values a row has and the index of the one it has, in the order
/// the picker lists them; none for a row whose value is not chosen in a list.
fn values_of(s: &State, item: &Item) -> Option<(usize, usize)> {
    match *item {
        Item::QualityPreset => {
            Some((QUALITY_PRESETS.len(), super::extra::active_quality_preset(s).unwrap_or(2)))
        }
        Item::Opt(o) if s.opts[o].env.is_none() => {
            Some((s.opts[o].def.choices.len() + 1, menu::index(s.opts[o].wanted)))
        }
        Item::Text => {
            Some((TEXTS.len(), TEXTS.iter().position(|t| t.0 == text_size(s).0).unwrap_or(0)))
        }
        Item::Heap => {
            let now = super::extra::asked().or(super::extra::heap().flatten());
            Some((
                super::extra::HEAPS.len(),
                super::extra::HEAPS.iter().position(|&mb| Some(mb) == now).unwrap_or(0),
            ))
        }
        Item::Start(i) if !super::extra::fixed(i) => {
            Some((super::extra::STARTS[i].values.len(), super::extra::current(s, i)))
        }
        Item::See => {
            Some((menu::SEES.len(), menu::SEES.iter().position(|&v| v == menu::see(s)).unwrap_or(0)))
        }
        Item::Console if !menu::console_fixed() => Some((2, usize::from(menu::series_s(s)))),
        Item::KeyboardDriving => Some((2, usize::from(mouse::keyboard_driving_wanted()))),
        _ => None,
    }
}

/// The row given its value `to`, an index as [`values_of`] counts.
fn set_to(s: &mut State, item: Item, to: usize) {
    match item {
        Item::QualityPreset => {
            super::extra::apply_quality_preset(s, to);
        }
        Item::Opt(o) => {
            if menu::index(s.opts[o].wanted) != to {
                menu::change(s, o, menu::pick(to));
            }
        }
        Item::Text => menu::set_value(s, "text", (to != 0).then_some(TEXTS[to].0)),
        Item::Heap => {
            let mb = super::extra::HEAPS[to];
            let now = super::extra::asked().or(super::extra::heap().flatten());
            if Some(mb) != now && !super::extra::set_heap(mb) {
                s.menu.note = Some(t("look.heap.refused").to_owned());
            }
        }
        Item::Start(i) if super::extra::STARTS[i].key == "graphics_preset" => {
            super::extra::apply_graphics_preset(s, to);
        }
        Item::Start(i) => {
            if super::extra::current(s, i) != to {
                super::extra::set(s, i, to);
            }
        }
        Item::See => menu::set_see(s, menu::SEES[to]),
        Item::Console => {
            if (to == 1) != menu::series_s(s) {
                menu::switch_console(s);
            }
        }
        Item::KeyboardDriving => menu::set_keyboard_driving(s, to != 0),
        Item::Restart | Item::Export | Item::Import | Item::Keybind(_) | Item::ResetKeybinds => {}
    }
}

/// Whether `item` is an `off`/`on` toggle (Enter toggles directly instead of opening modal).
fn is_toggle_item(s: &State, item: Item) -> bool {
    match item {
        Item::KeyboardDriving => true,
        Item::Start(i) => {
            let o = &super::extra::STARTS[i];
            o.values.len() == 2 && o.values.iter().all(|v| v.1.starts_with("menu.choice.o"))
        }
        Item::Opt(o) => {
            let opt = &s.opts[o];
            let texts: Vec<&str> = opt.def.choices.iter().map(|c| c.text).collect();
            opt.def.key == "unlock_broken_settings"
                || (opt.env.is_none() && opt.wanted.is_some() && texts == ["off", "on"])
        }
        _ => false,
    }
}

/// The modern sidebar F10 look's input handler:
/// - `PREV_PAGE` / `NEXT_PAGE` (`Q`/`E`, `LB`/`RB`) switch the vertical sidebar category.
/// - `UP` / `DOWN` move rows in the active category.
/// - `LEFT` / `RIGHT` step the selected row's value.
/// - `FILTER` (`F`) toggles `[All | Modified]`.
/// - `RESET` (`Backspace` / `X`) resets the focused row (including single keybinds).
/// - `RESET_ALL` (`R` / `Y`) opens 2-tap confirm Tab Reset modal.
pub(super) fn act_on(s: &mut State, act: u32) {
    s.menu.look.hover = None;
    let all_tabs = tabs(s);
    let n = all_tabs.len();
    if n == 0 {
        return;
    }
    s.menu.look.row.resize(n, 0);
    s.menu.look.scroll.resize(n, 0.0);
    s.menu.look.tab = s.menu.look.tab.min(n - 1);
    let tab = s.menu.look.tab;
    let list = visible_rows(s, &all_tabs[tab], s.menu.look.filter_modified);
    let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));
    let armed_restart = s.menu.note.as_deref() == Some(t("look.restart.again"));
    let armed_reset_binds = s.menu.look.ask_reset_binds;
    s.menu.note = None;

    // Reset the tab? Yes or no, nothing else.
    if s.menu.look.ask_reset {
        if act & CONFIRM != 0 {
            for item in rows(&all_tabs[tab]) {
                if let Item::Opt(o) = item
                    && s.opts[o].env.is_none()
                {
                    menu::change(s, o, None);
                }
            }
            s.menu.look.ask_reset = false;
            s.menu.look.row[tab] = 0;
        } else if act & BACK != 0 {
            s.menu.look.ask_reset = false;
        }
        return;
    }

    // Choosing from the row's centered picker modal.
    if let Some(k) = s.menu.look.choosing {
        let Some((count, _)) = list.get(at).and_then(|i| values_of(s, i)) else {
            s.menu.look.choosing = None;
            return;
        };
        if act & UP != 0 {
            s.menu.look.choosing = Some((k + count - 1) % count);
        } else if act & DOWN != 0 {
            s.menu.look.choosing = Some((k + 1) % count);
        } else if act & CONFIRM != 0 {
            s.menu.look.choosing = None;
            set_to(s, list[at], k);
        } else if act & BACK != 0 {
            s.menu.look.choosing = None;
        }
        return;
    }

    if act & FILTER != 0 {
        s.menu.look.filter_modified = !s.menu.look.filter_modified;
        s.menu.look.row[tab] = 0;
        s.menu.look.scroll[tab] = 0.0;
        s.menu.look.inspector_scroll = 0.0;
        s.menu.look.ask_reset_binds = false;
        return;
    }

    if act & UP != 0 {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.inspector_scroll = 0.0;
        if !list.is_empty() {
            s.menu.look.row[tab] = (at + list.len() - 1) % list.len();
        }
    } else if act & DOWN != 0 {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.inspector_scroll = 0.0;
        if !list.is_empty() {
            s.menu.look.row[tab] = (at + 1) % list.len();
        }
    } else if act & PREV_PAGE != 0 {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.inspector_scroll = 0.0;
        s.menu.look.tab = (tab + n - 1) % n;
    } else if act & NEXT_PAGE != 0 {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.inspector_scroll = 0.0;
        s.menu.look.tab = (tab + 1) % n;
    } else if act & RESET_ALL != 0 {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.ask_reset = true;
    } else if act & CONFIRM != 0
        && let Some(&cur_item) = list.get(at)
        && !is_toggle_item(s, cur_item)
        && let Some((count, now)) = values_of(s, &cur_item)
        && count > 2
    {
        s.menu.look.ask_reset_binds = false;
        s.menu.look.choosing = Some(now);
    } else if act & (LEFT | RIGHT | CONFIRM | RESET) != 0 {
        let back = act & LEFT != 0;
        match list.get(at) {
            Some(Item::QualityPreset) => {
                s.menu.look.ask_reset_binds = false;
                if act & RESET != 0 {
                    super::extra::reset_quality_preset(s);
                } else {
                    let count = QUALITY_PRESETS.len();
                    let next = match super::extra::active_quality_preset(s) {
                        Some(idx) => {
                            if back {
                                (idx + count - 1) % count
                            } else {
                                (idx + 1) % count
                            }
                        }
                        None => {
                            if back {
                                count - 1
                            } else {
                                0
                            }
                        }
                    };
                    super::extra::apply_quality_preset(s, next);
                }
            }
            Some(&Item::Keybind(idx)) => {
                s.menu.look.ask_reset_binds = false;
                if act & RESET != 0 {
                    menu::reset_single_control(s, idx);
                } else if act & CONFIRM != 0 {
                    menu::start_rebind(s, idx);
                }
            }
            Some(Item::ResetKeybinds) => {
                if act & CONFIRM != 0 {
                    if !armed_reset_binds {
                        s.menu.look.ask_reset_binds = true;
                        s.menu.note = Some(t("look.keybinds.reset_confirm").to_owned());
                    } else {
                        s.menu.look.ask_reset_binds = false;
                        menu::reset_all_controls(s);
                    }
                }
            }
            Some(Item::Export) => {
                s.menu.look.ask_reset_binds = false;
                if act & CONFIRM != 0 {
                    s.menu.note = Some(super::share::export(s));
                }
            }
            Some(Item::Import) => {
                s.menu.look.ask_reset_binds = false;
                if act & CONFIRM != 0 {
                    s.menu.note = Some(super::share::start_import(s));
                }
            }
            Some(Item::Restart) => {
                s.menu.look.ask_reset_binds = false;
                if act & CONFIRM != 0 {
                    if !armed_restart {
                        s.menu.note = Some(t("look.restart.again").to_owned());
                    } else if !super::extra::restart() {
                        s.menu.note = Some(t("look.restart.failed").to_owned());
                    }
                }
            }
            Some(Item::Text) => {
                s.menu.look.ask_reset_binds = false;
                let now = TEXTS.iter().position(|t| t.0 == text_size(s).0).unwrap_or(0);
                let count = TEXTS.len();
                let to = if act & RESET != 0 {
                    0
                } else if back {
                    (now + count - 1) % count
                } else {
                    (now + 1) % count
                };
                menu::set_value(s, "text", (to != 0).then_some(TEXTS[to].0));
            }
            Some(Item::Heap) => {
                s.menu.look.ask_reset_binds = false;
                if act & RESET == 0 {
                    let now = super::extra::asked().or(super::extra::heap().flatten());
                    let to = match now {
                        Some(1024) if !back => 2048,
                        Some(2048) if back => 1024,
                        Some(mb @ (1024 | 2048)) => mb,
                        _ => {
                            if back {
                                2048
                            } else {
                                1024
                            }
                        }
                    };
                    if Some(to) != now && !super::extra::set_heap(to) {
                        s.menu.note = Some(t("look.heap.refused").to_owned());
                    }
                }
            }
            Some(&Item::Start(i)) if super::extra::STARTS[i].key == "graphics_preset" => {
                s.menu.look.ask_reset_binds = false;
                if act & RESET != 0 {
                    super::extra::restore_performance_preset(s);
                } else if act & (LEFT | RIGHT) != 0 {
                    let count = super::extra::STARTS[i].values.len();
                    let now = super::extra::current(s, i);
                    let to = if back { (now + count - 1) % count } else { (now + 1) % count };
                    super::extra::apply_graphics_preset(s, to);
                }
            }
            Some(&Item::Start(i)) if super::extra::fixed(i) => {
                s.menu.look.ask_reset_binds = false;
                s.menu.note = Some(t("look.start.fixed").to_owned());
            }
            Some(&Item::Start(i)) => {
                s.menu.look.ask_reset_binds = false;
                let def = &super::extra::STARTS[i];
                let count = def.values.len();
                let now = super::extra::current(s, i);
                let to = if act & RESET != 0 {
                    default_start_index(def)
                } else if back {
                    (now + count - 1) % count
                } else {
                    (now + 1) % count
                };
                super::extra::set(s, i, to);
            }
            Some(Item::See) => {
                s.menu.look.ask_reset_binds = false;
                let now = menu::SEES.iter().position(|&v| v == menu::see(s)).unwrap_or(2);
                let count = menu::SEES.len();
                let to = if act & RESET != 0 {
                    menu::SEE_DEFAULT
                } else {
                    menu::SEES[if back { (now + count - 1) % count } else { (now + 1) % count }]
                };
                menu::set_see(s, to);
            }
            Some(Item::Console) if menu::console_fixed() => {
                s.menu.look.ask_reset_binds = false;
                s.menu.note = Some(t("look.console.cli").to_owned());
            }
            Some(Item::Console) => {
                s.menu.look.ask_reset_binds = false;
                let target_series_s = crate::console::current() == crate::console::Console::SeriesS;
                if act & RESET == 0 || menu::series_s(s) != target_series_s {
                    menu::switch_console(s);
                }
            }
            Some(Item::KeyboardDriving) => {
                s.menu.look.ask_reset_binds = false;
                let now = usize::from(mouse::keyboard_driving_wanted());
                let to = if act & RESET != 0 { 0 } else { 1 - now };
                if to != now {
                    menu::set_keyboard_driving(s, to != 0);
                }
            }
            Some(&Item::Opt(o)) => {
                s.menu.look.ask_reset_binds = false;
                match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
                    Some(var) => {
                        s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]))
                    }
                    None if s.opts[o].def.key == "unlock_broken_settings" => {
                        let enable = act & RESET == 0 && s.opts[o].wanted != Some(1);
                        menu::change(s, o, Some(usize::from(enable)));
                    }
                    None if act & RESET != 0 => menu::change(s, o, None),
                    None => {
                        let count = s.opts[o].def.choices.len() + 1;
                        let now = menu::index(s.opts[o].wanted);
                        let next = if back { (now + count - 1) % count } else { (now + 1) % count };
                        menu::change(s, o, menu::pick(next));
                    }
                }
            }
            None => {}
        }
    } else if act & BACK != 0 {
        s.menu.look.ask_reset_binds = false;
        menu::close(s);
    }
}

// ---------------------------------------------------------------- impact metadata

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SettingImpact {
    gpu: u8,
    vram: u8,
    latency: Option<u8>,
}

fn impact_for(item: Item, s: &State, tab_group: SidebarGroup, tab_name: &str) -> Option<SettingImpact> {
    if matches!(tab_name, "look.tab.controls" | "look.tab.hud") {
        return None;
    }
    let key = match item {
        Item::QualityPreset => return Some(SettingImpact { gpu: 4, vram: 3, latency: Some(2) }),
        Item::Opt(o) => s.opts[o].def.key,
        Item::Start(i) => super::extra::STARTS[i].key,
        Item::Console => return Some(SettingImpact { gpu: 3, vram: 4, latency: None }),
        Item::Heap => return Some(SettingImpact { gpu: 0, vram: 2, latency: None }),
        _ => return None,
    };
    let impact = match key {
        "resolution" => SettingImpact { gpu: 4, vram: 4, latency: Some(3) },
        "upscaler" => SettingImpact { gpu: 3, vram: 2, latency: Some(2) },
        "upscaler_mode" | "scaling_mode" => SettingImpact { gpu: 4, vram: 2, latency: Some(2) },
        "upscaler_sharpening" => SettingImpact { gpu: 1, vram: 0, latency: None },
        "frame_generation" => SettingImpact { gpu: 2, vram: 2, latency: Some(4) },
        "frame_generator" => SettingImpact { gpu: 2, vram: 2, latency: Some(3) },
        "reflex" | "antilag2" => SettingImpact { gpu: 0, vram: 0, latency: Some(4) },
        "texture_detail" => SettingImpact { gpu: 1, vram: 4, latency: None },
        "stream_budget" | "card_budget" => SettingImpact { gpu: 1, vram: 4, latency: None },
        "global_illumination_quality" => SettingImpact { gpu: 4, vram: 2, latency: None },
        "directional_shadow_quality" | "local_shadow_quality" | "rt_local_shadows"
        | "shadow_soft_shadows" | "directional_screen_space_shadow_quality" => {
            SettingImpact { gpu: 3, vram: 2, latency: None }
        }
        "reflection_quality" | "mirror_quality" => SettingImpact { gpu: 3, vram: 2, latency: None },
        "volumetrics_quality" | "water_quality" => SettingImpact { gpu: 3, vram: 2, latency: None },
        "lighting_quality" | "tessellation" => SettingImpact { gpu: 3, vram: 1, latency: None },
        "hdr" => SettingImpact { gpu: 1, vram: 1, latency: None },
        "motion_blur" | "motion_blur_limit" | "motion_blur_scale" => {
            SettingImpact { gpu: 1, vram: 0, latency: None }
        }
        "taa" => SettingImpact { gpu: 1, vram: 1, latency: Some(1) },
        "sync_interval" | "frame_rate" => SettingImpact { gpu: 0, vram: 0, latency: Some(3) },
        "nvapi_cvv" => SettingImpact { gpu: 1, vram: 2, latency: None },
        _ if tab_group == SidebarGroup::Experimental => {
            SettingImpact { gpu: 2, vram: 1, latency: None }
        }
        _ => return None,
    };
    Some(impact)
}

// ---------------------------------------------------------------- view model

/// A row's visual control rendered at the right side.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Control {
    /// Two-state rounded toggle switch.
    Switch(bool),
    /// Segmented pill strip for 2..=4 short discrete choices (auto-falls back
    /// to Clean Stepper when measured GDI width exceeds 380 px).
    Segmented { active: Option<usize> },
    /// Progress slider track + optional Default tick + tabular readout.
    Slider { fraction: f32, default_frac: Option<f32> },
    /// Clean Stepper (no index fraction; subtle pips for 2..=6 choices).
    Choice { active: Option<usize>, locked: bool, action: bool },
    /// Crisp keycap pill for live keybind rows.
    Keycap { capturing: bool, modified: bool },
}

/// Semantic tone for timing / guardrail pills (strictly independent of GPU theme).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EffectTone {
    None,
    Now,
    Reset,
    Later,
    Locked,
}

#[derive(Clone)]
struct EffectBadge {
    label: String,
    tone: EffectTone,
}

#[derive(Clone)]
struct GuardrailBox {
    title: String,
    body: String,
    danger: bool,
}

#[derive(Clone)]
struct DiffWell {
    /// Single clean line when at default & not pending restart.
    single_line: Option<String>,
    left_label: String,
    left_value: String,
    right_label: String,
    right_value: String,
    pending_restart: bool,
    modified: bool,
}

/// A line in the center settings list.
#[derive(Clone)]
enum Line {
    Heading(String),
    Row {
        label: String,
        value: String,
        values: Vec<String>,
        control: Control,
        dim: bool,
        pending: bool,
        modified: bool,
        tag: Option<String>,
    },
}

#[derive(Clone)]
struct SidebarTab {
    name: String,
    group: SidebarGroup,
    modified: usize,
    untested: bool,
}

// 1920 × 1080 exact Phase 1 canvas geometry constants.
const HEADER_H: f32 = 72.0;
const BODY_TOP: f32 = 88.0;
const BODY_BOTTOM: f32 = 1016.0;
const SIDEBAR_X0: f32 = 24.0;
const SIDEBAR_X1: f32 = 336.0; // 312 px
const LIST_CARD_X0: f32 = 352.0; // 16 px gap
const LIST_CARD_X1: f32 = 1328.0; // 976 px
const INSPECTOR_X0: f32 = 1344.0; // 16 px gap
const INSPECTOR_X1: f32 = 1896.0; // 552 px
const FOOTER_Y0: f32 = 1028.0; // 52 px footer

const CENTER_HDR_H: f32 = 54.0;
const LIST_TOP: f32 = BODY_TOP + CENTER_HDR_H + 8.0; // 150.0
const LIST_BOTTOM: f32 = BODY_BOTTOM - 10.0; // 1006.0

const HEADING_H: f32 = 38.0;
const HEADING_GAP: f32 = 12.0;
/// Reference X threshold where a center row transitions from label to control.
const ROW_CONTROL_HIT_X0: f32 = LIST_CARD_X0 + 490.0;

/// Dynamic center row height (`56 px @ 1.0x` -> `68 px @ 1.4x`).
fn row_h(text_scale: f32) -> f32 {
    (56.0 + (text_scale - 1.0) * 30.0).round()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RefRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl RefRect {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

struct ChoiceModalGeom {
    modal: RefRect,
    start: usize,
    end: usize,
    rows: Vec<(usize, RefRect)>,
}

/// Shared 1920 × 1080 hitboxes for the sidebar tabs across 3 grouped sections.
fn sidebar_tab_rects(groups: impl IntoIterator<Item = SidebarGroup>) -> Vec<RefRect> {
    let mut out = Vec::new();
    let mut sy = BODY_TOP + 18.0;
    let mut last_group: Option<SidebarGroup> = None;
    for group in groups {
        if last_group != Some(group) {
            if last_group.is_some() {
                sy += 12.0 + 1.0 + 14.0;
            }
            sy += 28.0; // group header row
            last_group = Some(group);
        }
        let item_h = 48.0;
        out.push(RefRect {
            x0: SIDEBAR_X0 + 12.0,
            y0: sy,
            x1: SIDEBAR_X1 - 12.0,
            y1: sy + item_h - 4.0,
        });
        sy += item_h;
    }
    out
}

/// Centered `460 px`-wide modal geometry (`draw_modal_shell`) for picker lists.
fn choice_modal_geom(option_count: usize, cursor: usize) -> Option<ChoiceModalGeom> {
    if option_count == 0 {
        return None;
    }
    let modal_w = 460.0;
    let x0 = (1920.0 - modal_w) * 0.5;
    let x1 = x0 + modal_w;
    let max_vis = 12usize;
    let shown_count = option_count.min(max_vis);
    let row_pitch = 44.0;
    let modal_h = (114.0 + shown_count as f32 * row_pitch).min(BODY_BOTTOM - BODY_TOP - 40.0);
    let modal_y0 = (1080.0 - modal_h) * 0.5;
    let modal_y1 = modal_y0 + modal_h;
    let modal = RefRect { x0, y0: modal_y0, x1, y1: modal_y1 };
    let start = if option_count <= max_vis {
        0
    } else {
        cursor.saturating_sub(max_vis / 2).min(option_count - max_vis)
    };
    let end = (start + max_vis).min(option_count);
    let mx0 = modal.x0 + 18.0;
    let mx1 = modal.x1 - 18.0;
    let mut my = modal_y0 + 62.0;
    let mut rows = Vec::with_capacity(end - start);
    for idx in start..end {
        rows.push((
            idx,
            RefRect {
                x0: mx0,
                y0: my,
                x1: mx1,
                y1: my + row_pitch - 4.0,
            },
        ));
        my += row_pitch;
    }
    Some(ChoiceModalGeom { modal, start, end, rows })
}

/// Centered `460 px` Reset Tab confirmation modal bounds + Yes/No button rects.
fn reset_modal_geom() -> (RefRect, RefRect, RefRect) {
    let modal = RefRect { x0: 730.0, y0: 410.0, x1: 1190.0, y1: 670.0 };
    let no = RefRect { x0: modal.x1 - 146.0, y0: modal.y1 - 58.0, x1: modal.x1 - 24.0, y1: modal.y1 - 20.0 };
    let yes = RefRect { x0: no.x0 - 134.0, y0: no.y0, x1: no.x0 - 12.0, y1: no.y1 };
    (modal, yes, no)
}

/// `[All | Modified (N)]` filter pill hitboxes in the center header utility bar.
fn filter_pill_rects() -> (RefRect, RefRect) {
    let y0 = BODY_TOP + 13.0;
    let y1 = BODY_TOP + 41.0;
    let mod_rect = RefRect { x0: LIST_CARD_X1 - 206.0, y0, x1: LIST_CARD_X1 - 88.0, y1 };
    let all_rect = RefRect { x0: mod_rect.x0 - 62.0, y0, x1: mod_rect.x0 - 2.0, y1 };
    (all_rect, mod_rect)
}

fn tab_line_kinds(
    sections: &[(&'static str, Vec<Item>)],
    picked_row: usize,
) -> (Vec<bool>, usize, Vec<(usize, usize)>) {
    let mut is_heading = Vec::new();
    let mut picked_line = 0usize;
    let mut row_lines = Vec::new();
    let mut row_idx = 0usize;
    for (_, items) in sections {
        is_heading.push(true);
        for _ in items {
            let line_idx = is_heading.len();
            if row_idx == picked_row {
                picked_line = line_idx;
            }
            row_lines.push((row_idx, line_idx));
            is_heading.push(false);
            row_idx += 1;
        }
    }
    (is_heading, picked_line, row_lines)
}

fn visible_row_rects(layout: &ListLayout, row_lines: &[(usize, usize)]) -> Vec<(usize, RefRect)> {
    let mut out = Vec::new();
    for &(row_idx, line_idx) in row_lines {
        let Some(&(y0, y1)) = layout.bounds.get(line_idx) else {
            continue;
        };
        let (ry0, ry1) = (y0 - layout.scroll, y1 - layout.scroll);
        if ry0 < LIST_TOP - 0.5 || ry1 > LIST_BOTTOM + 0.5 {
            continue;
        }
        out.push((
            row_idx,
            RefRect {
                x0: LIST_CARD_X0 + 16.0,
                y0: ry0,
                x1: LIST_CARD_X1 - 22.0,
                y1: ry1,
            },
        ));
    }
    out
}

#[derive(Clone)]
struct ListLayout {
    bounds: Vec<(f32, f32)>,
    scroll: f32,
}

impl ListLayout {
    fn from_kinds(is_heading: &[bool], picked: usize, previous: f32, text_scale: f32) -> Self {
        let rh = row_h(text_scale);
        let mut y = LIST_TOP;
        let mut bounds = Vec::with_capacity(is_heading.len());
        for (i, &heading) in is_heading.iter().enumerate() {
            if heading {
                if i > 0 {
                    y += HEADING_GAP;
                }
                bounds.push((y, y + HEADING_H));
                y += HEADING_H;
            } else {
                bounds.push((y, y + rh));
                y += rh;
            }
        }
        let mut scroll = previous.clamp(0.0, (y - LIST_BOTTOM).max(0.0));
        if let Some(&(start, end)) = bounds.get(picked) {
            let start = if picked > 0 && is_heading[picked - 1] {
                bounds[picked - 1].0
            } else {
                start
            };
            scroll = scroll.clamp(end - LIST_BOTTOM, start - LIST_TOP);
        }
        Self { bounds, scroll }
    }

    fn new(lines: &[Line], picked: usize, previous: f32, text_scale: f32) -> Self {
        let is_heading: Vec<bool> = lines.iter().map(|l| matches!(l, Line::Heading(_))).collect();
        Self::from_kinds(&is_heading, picked, previous, text_scale)
    }
}

fn hit_test_ref(s: &State, all_tabs: &[Tab], rx: f32, ry: f32) -> Option<HoverTarget> {
    if all_tabs.is_empty() {
        return None;
    }
    if s.menu.look.ask_reset {
        let (_, yes, no) = reset_modal_geom();
        if yes.contains(rx, ry) {
            return Some(HoverTarget::ModalYes);
        }
        if no.contains(rx, ry) {
            return Some(HoverTarget::ModalNo);
        }
        return None;
    }
    let tab = s.menu.look.tab.min(all_tabs.len() - 1);
    let sections = filtered_sections(s, &all_tabs[tab], s.menu.look.filter_modified);
    let list: Vec<Item> = sections.iter().flat_map(|(_, items)| items.iter().copied()).collect();
    let at = s.menu.look.row.get(tab).copied().unwrap_or(0).min(list.len().saturating_sub(1));

    if let Some(cursor) = s.menu.look.choosing {
        let (count, _) = list.get(at).and_then(|i| values_of(s, i))?;
        let geom = choice_modal_geom(count, cursor)?;
        for (idx, rect) in geom.rows {
            if rect.contains(rx, ry) {
                return Some(HoverTarget::Choice(idx));
            }
        }
        return None;
    }

    let (all_rect, mod_rect) = filter_pill_rects();
    if all_rect.contains(rx, ry) {
        return Some(HoverTarget::FilterAll);
    }
    if mod_rect.contains(rx, ry) {
        return Some(HoverTarget::FilterModified);
    }

    for (i, rect) in sidebar_tab_rects(all_tabs.iter().map(|t| t.group)).into_iter().enumerate() {
        if rect.contains(rx, ry) {
            return Some(HoverTarget::Sidebar(i));
        }
    }

    let prev_scroll = s.menu.look.scroll.get(tab).copied().unwrap_or(0.0);
    let (is_heading, picked_line, row_lines) = tab_line_kinds(&sections, at);
    let layout = ListLayout::from_kinds(&is_heading, picked_line, prev_scroll, text_size(s).2);
    for (row_idx, rect) in visible_row_rects(&layout, &row_lines) {
        if rect.contains(rx, ry) {
            return Some(HoverTarget::Row(row_idx));
        }
    }
    None
}

fn wheel_scroll(s: &mut State, all_tabs: &[Tab], notches: i32) -> bool {
    if notches == 0 || all_tabs.is_empty() || s.menu.look.ask_reset {
        return false;
    }
    let n = all_tabs.len();
    s.menu.look.row.resize(n, 0);
    s.menu.look.scroll.resize(n, 0.0);
    s.menu.look.tab = s.menu.look.tab.min(n - 1);
    let tab = s.menu.look.tab;
    let sections = filtered_sections(s, &all_tabs[tab], s.menu.look.filter_modified);
    let list: Vec<Item> = sections.iter().flat_map(|(_, items)| items.iter().copied()).collect();
    if list.is_empty() {
        return false;
    }
    let at = s.menu.look.row[tab].min(list.len() - 1);

    if let Some(cursor) = s.menu.look.choosing {
        let Some((count, _)) = list.get(at).and_then(|i| values_of(s, i)) else {
            s.menu.look.choosing = None;
            return true;
        };
        let next = if notches > 0 {
            cursor.saturating_sub(notches as usize)
        } else {
            (cursor + (-notches) as usize).min(count.saturating_sub(1))
        };
        if next != cursor {
            s.menu.look.choosing = Some(next);
            return true;
        }
        return false;
    }

    let rh = row_h(text_size(s).2);
    let (is_heading, picked_line, row_lines) = tab_line_kinds(&sections, at);
    let layout = ListLayout::from_kinds(&is_heading, picked_line, s.menu.look.scroll[tab], text_size(s).2);
    let content_end = layout.bounds.last().map_or(LIST_TOP, |&(_, e)| e);
    let max_scroll = (content_end - LIST_BOTTOM).max(0.0);
    let delta_px = -(notches as f32) * rh;
    let target_scroll = (layout.scroll + delta_px).clamp(0.0, max_scroll);

    if (target_scroll - layout.scroll).abs() > 0.5 {
        let eff_start = |line_idx: usize| -> f32 {
            if line_idx > 0 && is_heading[line_idx - 1] {
                layout.bounds[line_idx - 1].0
            } else {
                layout.bounds[line_idx].0
            }
        };
        let compatible = |line_idx: usize| -> bool {
            let start = eff_start(line_idx);
            let end = layout.bounds[line_idx].1;
            target_scroll >= end - LIST_BOTTOM - 0.5 && target_scroll <= start - LIST_TOP + 0.5
        };
        if !compatible(picked_line) {
            let next_row = if delta_px > 0.0 {
                row_lines
                    .iter()
                    .find(|&&(_, li)| compatible(li))
                    .map_or(list.len() - 1, |&(ri, _)| ri)
            } else {
                row_lines
                    .iter()
                    .rev()
                    .find(|&&(_, li)| compatible(li))
                    .map_or(0, |&(ri, _)| ri)
            };
            s.menu.look.row[tab] = next_row;
        }
        s.menu.look.scroll[tab] = target_scroll;
        return true;
    }

    let next_row = if notches > 0 {
        at.saturating_sub(notches as usize)
    } else {
        (at + (-notches) as usize).min(list.len() - 1)
    };
    if next_row != at {
        s.menu.look.row[tab] = next_row;
        return true;
    }
    false
}

/// Applies queued mouse move, wheel, and click events to the modern sidebar F10 look.
/// Returns `true` when state or hover highlight changed and the overlay should repaint.
pub(super) fn handle_mouse(s: &mut State, events: &[mouse::MenuMouseEvent]) -> bool {
    let all_tabs = tabs(s);
    if all_tabs.is_empty() {
        return false;
    }
    let n = all_tabs.len();
    s.menu.look.row.resize(n, 0);
    s.menu.look.scroll.resize(n, 0.0);
    s.menu.look.tab = s.menu.look.tab.min(n - 1);

    let mut dirty = false;
    for &event in events {
        match event {
            mouse::MenuMouseEvent::Move(cur) => {
                let next_hover = Geo::for_size(cur.width, cur.height, 1.0)
                    .to_ref(cur.x as f32, cur.y as f32)
                    .and_then(|(rx, ry)| hit_test_ref(s, &all_tabs, rx, ry));
                if next_hover != s.menu.look.hover {
                    s.menu.look.hover = next_hover;
                    dirty = true;
                }
            }
            mouse::MenuMouseEvent::Wheel(notches) => {
                s.menu.look.pad = false;
                if wheel_scroll(s, &all_tabs, notches) {
                    dirty = true;
                }
            }
            mouse::MenuMouseEvent::RightClick(_) => {
                s.menu.look.pad = false;
                if s.menu.look.ask_reset {
                    s.menu.look.ask_reset = false;
                    s.menu.look.hover = None;
                    dirty = true;
                } else if s.menu.look.choosing.is_some() {
                    s.menu.look.choosing = None;
                    s.menu.look.hover = None;
                    dirty = true;
                }
            }
            mouse::MenuMouseEvent::LeftClick(cur) => {
                s.menu.look.pad = false;
                let Some((rx, ry)) = Geo::for_size(cur.width, cur.height, 1.0)
                    .to_ref(cur.x as f32, cur.y as f32)
                else {
                    continue;
                };
                if s.menu.look.ask_reset {
                    let (dialog, yes, no) = reset_modal_geom();
                    if yes.contains(rx, ry) {
                        act_on(s, CONFIRM);
                        dirty = true;
                    } else if no.contains(rx, ry) || !dialog.contains(rx, ry) {
                        s.menu.look.ask_reset = false;
                        s.menu.look.hover = hit_test_ref(s, &all_tabs, rx, ry);
                        dirty = true;
                    }
                    continue;
                }

                let tab = s.menu.look.tab.min(n - 1);
                let sections = filtered_sections(s, &all_tabs[tab], s.menu.look.filter_modified);
                let list: Vec<Item> =
                    sections.iter().flat_map(|(_, items)| items.iter().copied()).collect();
                let at = s.menu.look.row[tab].min(list.len().saturating_sub(1));

                if let Some(cursor) = s.menu.look.choosing {
                    if let Some((count, _)) = list.get(at).and_then(|i| values_of(s, i))
                        && let Some(geom) = choice_modal_geom(count, cursor)
                    {
                        if let Some((idx, _)) =
                            geom.rows.iter().find(|&&(_, rect)| rect.contains(rx, ry))
                        {
                            s.menu.look.choosing = None;
                            set_to(s, list[at], *idx);
                            s.menu.look.hover = hit_test_ref(s, &all_tabs, rx, ry);
                            dirty = true;
                        } else if !geom.modal.contains(rx, ry) {
                            s.menu.look.choosing = None;
                            s.menu.look.hover = hit_test_ref(s, &all_tabs, rx, ry);
                            dirty = true;
                        }
                    } else {
                        s.menu.look.choosing = None;
                        dirty = true;
                    }
                    continue;
                }

                // 1. Center filter pills
                let (all_rect, mod_rect) = filter_pill_rects();
                if all_rect.contains(rx, ry) && s.menu.look.filter_modified {
                    s.menu.look.filter_modified = false;
                    s.menu.look.row[tab] = 0;
                    s.menu.look.scroll[tab] = 0.0;
                    dirty = true;
                    continue;
                }
                if mod_rect.contains(rx, ry) && !s.menu.look.filter_modified {
                    s.menu.look.filter_modified = true;
                    s.menu.look.row[tab] = 0;
                    s.menu.look.scroll[tab] = 0.0;
                    dirty = true;
                    continue;
                }

                // 2. Sidebar category click
                if let Some(clicked_tab) = sidebar_tab_rects(all_tabs.iter().map(|t| t.group))
                    .into_iter()
                    .position(|rect| rect.contains(rx, ry))
                {
                    if s.menu.look.tab != clicked_tab {
                        s.menu.look.tab = clicked_tab;
                        s.menu.look.ask_reset_binds = false;
                        s.menu.look.inspector_scroll = 0.0;
                        s.menu.note = None;
                        s.menu.look.hover = Some(HoverTarget::Sidebar(clicked_tab));
                        dirty = true;
                    }
                    continue;
                }

                // 3. Center option list row click
                let (is_heading, picked_line, row_lines) = tab_line_kinds(&sections, at);
                let layout =
                    ListLayout::from_kinds(&is_heading, picked_line, s.menu.look.scroll[tab], text_size(s).2);
                if let Some((row_idx, _)) = visible_row_rects(&layout, &row_lines)
                    .into_iter()
                    .find(|(_, rect)| rect.contains(rx, ry))
                {
                    let was_active = at == row_idx;
                    let on_control = rx >= ROW_CONTROL_HIT_X0;
                    s.menu.look.row[tab] = row_idx;
                    if was_active || on_control {
                        act_on(s, CONFIRM);
                    }
                    s.menu.look.hover = hit_test_ref(s, &all_tabs, rx, ry);
                    dirty = true;
                }
            }
        }
    }
    dirty
}

/// Pure snapshot read from `State` under its lock so painting needs no lock.
#[derive(Clone)]
struct View {
    chinese: bool,
    adapter_pill: Option<String>,
    profile_pill: String,
    telemetry_fps: Option<String>,
    telemetry_gpu: Option<String>,
    telemetry_vram: Option<String>,
    telemetry_vram_frac: Option<f32>,
    telemetry_shared: Option<String>,
    modified_total: usize,
    pending_count: usize,
    tabs: Vec<SidebarTab>,
    tab: usize,
    filter_modified: bool,
    tab_modified: usize,
    lines: Vec<Line>,
    layout: ListLayout,
    picked: usize,
    active_row_action: &'static str,
    capturing_rebind: bool,
    help_title: String,
    xbox_badge: Option<String>,
    help_text: String,
    effect: EffectBadge,
    impact: Option<SettingImpact>,
    diff: Option<DiffWell>,
    guardrail: Option<GuardrailBox>,
    status_lines: Vec<String>,
    options: Vec<(String, bool)>,
    pub(super) choosing: Option<usize>,
    hover: Option<HoverTarget>,
    foot_note: Option<(String, bool)>,
    pad: bool,
    ask_reset: bool,
    see: u8,
    text: f32,
    inspector_scroll: f32,
    words: Words,
}

#[derive(Clone)]
struct Words {
    options: String,
    reset_title: String,
    reset_text: String,
    yes: String,
    no: String,
    on: String,
    off: String,
    filter_all: String,
    filter_modified: String,
    filter_empty: String,
    filter_empty_hint: String,
    experimental: String,
}

fn upper(text: &str, chinese: bool) -> String {
    if chinese {
        text.to_owned()
    } else {
        text.to_uppercase()
    }
}

/// The sizes of the F10 look's text: kept value, message key, scale.
const TEXTS: [(&str, &str, f32); 4] = [
    ("small", "look.text.small", 1.0),
    ("medium", "look.text.medium", 1.12),
    ("large", "look.text.large", 1.25),
    ("xlarge", "look.text.xlarge", 1.4),
];

fn text_size(s: &State) -> (&'static str, &'static str, f32) {
    let kept = menu::value(s, "text");
    TEXTS.iter().copied().find(|t| Some(t.0) == kept.as_deref()).unwrap_or(TEXTS[0])
}

/// The text size kept in the menu's file, by its name (`small` when none).
pub(super) fn text_name(s: &State) -> &'static str {
    text_size(s).0
}

/// The names of the text sizes, the default first.
pub(super) fn text_names() -> Vec<&'static str> {
    TEXTS.iter().map(|t| t.0).collect()
}

fn heap_name(mb: Option<u32>) -> String {
    match mb {
        Some(mb) => format!("{mb} MB"),
        None => format!("512 MB ({})", t("look.default.title_name")),
    }
}

fn console_name(series_s: bool) -> &'static str {
    if series_s {
        "Xbox Series S"
    } else {
        "Xbox Series X"
    }
}

fn console_choice_pills(
    console_words: &[String],
    chosen: bool,
    running: bool,
    fixed: bool,
) -> Vec<(String, bool)> {
    let shown = if fixed { running } else { chosen };
    vec![
        (console_words[0].clone(), !shown),
        (console_words[1].clone(), shown),
    ]
}

fn console_short(series_s: bool) -> &'static str {
    if series_s {
        "Series S"
    } else {
        "Series X"
    }
}

/// Formats a DXGI adapter name + dedicated VRAM into a short pill (`ARC B580 · 12 GB`).
fn short_gpu_label(raw_name: Option<&str>, dedicated_bytes: u64) -> Option<String> {
    let name = raw_name?.trim();
    if name.is_empty() {
        return None;
    }
    let cleaned = name
        .replace("Intel(R)", "")
        .replace("NVIDIA GeForce", "")
        .replace("NVIDIA", "")
        .replace("AMD Radeon(TM)", "")
        .replace("AMD Radeon", "")
        .replace(" Graphics", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let base = if cleaned.is_empty() { name.to_owned() } else { cleaned.to_uppercase() };
    if dedicated_bytes >= (1u64 << 30) {
        let gb = ((dedicated_bytes as f64) / (1u64 << 30) as f64).round() as u64;
        Some(format!("{base} · {gb} GB"))
    } else {
        Some(base)
    }
}

/// Extracts an optional Xbox button badge (e.g. `"(A)"`, `"(LB)"`) from a control label.
fn split_xbox_badge(label: &str) -> (String, Option<String>) {
    if let Some((base, rest)) = label.rsplit_once(" (")
        && let Some(inner) = rest.strip_suffix(')')
        && !inner.is_empty()
        && inner.len() <= 14
    {
        return (base.trim().to_owned(), Some(inner.to_owned()));
    }
    (label.to_owned(), None)
}

/// Parses a leading numeric value from a choice string (e.g. `"+0.5"`, `"100%"`, `"80 %"`).
fn numeric_choice(text: &str) -> Option<f32> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(0.0);
    }
    let stripped = trimmed
        .trim_end_matches(" nits")
        .trim_end_matches(" MB")
        .trim_end_matches(" MiB")
        .trim_end_matches(" dB")
        .trim_end_matches(" EV")
        .trim_end_matches(" %")
        .trim_end_matches('%')
        .trim_end_matches('x')
        .trim();
    stripped.parse::<f32>().ok()
}

fn fits_segmented_chars(values: &[String]) -> bool {
    if !(2..=4).contains(&values.len()) {
        return false;
    }
    let total_chars: usize = values.iter().map(|v| v.chars().count()).sum();
    values.iter().all(|v| !v.is_empty() && v.chars().count() <= 14) && total_chars <= 34
}

fn numeric_slider(
    values: &[String],
    active_idx: Option<usize>,
    default_idx: Option<usize>,
    skip_first: bool,
) -> Option<Control> {
    let start = usize::from(skip_first);
    if values.len() < start + 4 {
        return None;
    }
    let slice = &values[start..];
    if !slice.iter().all(|v| numeric_choice(v).is_some()) {
        return None;
    }
    let n = slice.len();
    let denom = (n - 1).max(1) as f32;
    let default_frac = default_idx.map(|d| (d as f32 / denom).clamp(0.0, 1.0));
    let fraction = match active_idx {
        Some(i) if i >= start => ((i - start) as f32 / denom).clamp(0.0, 1.0),
        _ => default_frac.unwrap_or(0.0),
    };
    Some(Control::Slider { fraction, default_frac })
}

fn pick_control_for_choices(
    values: &[String],
    active_idx: Option<usize>,
    default_idx: Option<usize>,
    skip_first_for_slider: bool,
) -> Control {
    if let Some(slider) = numeric_slider(values, active_idx, default_idx, skip_first_for_slider) {
        return slider;
    }
    if fits_segmented_chars(values) {
        return Control::Segmented { active: active_idx };
    }
    Control::Choice { active: active_idx, locked: false, action: false }
}

/// Real default choice index inside `opt.def.choices` for discrete numeric sliders
/// whose `Default` thumb should sit at the actual numeric default.
fn real_default_choice_idx(opt: &super::Opt) -> Option<usize> {
    if let Some(tv) = opt.title {
        return opt.def.choices.iter().position(|c| (c.value - tv).abs() < 1e-4);
    }
    let target = match opt.def.key {
        "gamma" => 15.0,
        "motion_blur_limit" => 16.0,
        "motion_blur_scale" => 1.0,
        "exposure" => 0.0,
        "hdr_paper_white" => 150.0,
        _ => return None,
    };
    opt.def.choices.iter().position(|c| (c.value - target).abs() < 1e-4)
}

fn is_forced_stepper(key: &str) -> bool {
    matches!(
        key,
        "texture_detail"
            | "sync_interval"
            | "directional_screen_space_shadow_quality"
            | "frame_generation"
    )
}

fn view(s: &mut State) -> View {
    let chinese = larp_core::i18n::language().starts_with("zh");
    let tele = larp_gpu::overlay::perf::live_telemetry();
    let all_tabs = tabs(s);
    let tab = s.menu.look.tab.min(all_tabs.len().saturating_sub(1));
    let tab_def = &all_tabs[tab];
    let sections = filtered_sections(s, tab_def, s.menu.look.filter_modified);
    let list: Vec<Item> = sections.iter().flat_map(|(_, items)| items.iter().copied()).collect();
    let at = s.menu.look.row.get(tab).copied().unwrap_or(0).min(list.len().saturating_sub(1));
    let console_words = [console_name(false).to_owned(), console_name(true).to_owned()];
    let preset_labels: Vec<String> =
        QUALITY_PRESETS.iter().map(|p| t(p.label_key).to_owned()).collect();
    let rebind_idx = menu::rebind_active_control(s);
    let capture_prompt = t("look.keybinds.capture_prompt").to_owned();

    let mut lines = Vec::new();
    let mut picked = 0;
    let mut n = 0;

    for (sec_title, items) in &sections {
        lines.push(Line::Heading(upper(t(sec_title), chinese)));
        for item in items {
            if n == at {
                picked = lines.len();
            }
            n += 1;
            let modified = item_modified(s, *item);
            lines.push(match *item {
                Item::QualityPreset => {
                    let active = super::extra::active_quality_preset(s);
                    let value = active
                        .map(|idx| preset_labels[idx].clone())
                        .unwrap_or_else(|| t("look.preset.custom").to_owned());
                    let tag = active.is_none().then(|| t("look.preset.custom").to_owned());
                    Line::Row {
                        label: t("look.preset.label").to_owned(),
                        value,
                        values: preset_labels.clone(),
                        control: Control::Segmented { active },
                        dim: false,
                        pending: false,
                        modified,
                        tag,
                    }
                }
                Item::Keybind(idx) => {
                    let meta = mouse::CONTROLS[idx];
                    let (clean_label, _) = split_xbox_badge(meta.label);
                    let capturing = rebind_idx == Some(idx);
                    let bound = mouse::format_binding(meta.key);
                    let shown = if capturing {
                        capture_prompt.clone()
                    } else if bound == "(unbound)" {
                        "UNBOUND".to_owned()
                    } else {
                        bound.to_ascii_uppercase()
                    };
                    Line::Row {
                        label: clean_label,
                        value: shown,
                        values: Vec::new(),
                        control: Control::Keycap { capturing, modified },
                        dim: false,
                        pending: false,
                        modified,
                        tag: None,
                    }
                }
                Item::ResetKeybinds => Line::Row {
                    label: t("look.keybinds.reset_label").to_owned(),
                    value: if s.menu.look.ask_reset_binds {
                        t("look.keybinds.reset_confirm").to_owned()
                    } else {
                        t("look.keybinds.reset_value").to_owned()
                    },
                    values: Vec::new(),
                    control: Control::Choice { active: None, locked: false, action: true },
                    dim: false,
                    pending: s.menu.look.ask_reset_binds,
                    modified: false,
                    tag: None,
                },
                Item::Export => Line::Row {
                    label: t("look.share.export.label").to_owned(),
                    value: t("look.share.export.value").to_owned(),
                    values: Vec::new(),
                    control: Control::Choice { active: None, locked: false, action: true },
                    dim: false,
                    pending: false,
                    modified: false,
                    tag: None,
                },
                Item::Import => Line::Row {
                    label: t("look.share.import.label").to_owned(),
                    value: t("look.share.import.value").to_owned(),
                    values: Vec::new(),
                    control: Control::Choice { active: None, locked: false, action: true },
                    dim: false,
                    pending: false,
                    modified: false,
                    tag: None,
                },
                Item::Restart => Line::Row {
                    label: t("look.restart.label").to_owned(),
                    value: t("look.restart.value").to_owned(),
                    values: Vec::new(),
                    control: Control::Choice { active: None, locked: false, action: true },
                    dim: false,
                    pending: false,
                    modified: false,
                    tag: None,
                },
                Item::KeyboardDriving => {
                    let on = mouse::keyboard_driving_wanted();
                    Line::Row {
                        label: t("controls.keyboard_driving.label").to_owned(),
                        value: t(if on { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
                        values: vec![t("menu.choice.off").to_owned(), t("menu.choice.on").to_owned()],
                        control: Control::Switch(on),
                        dim: false,
                        pending: false,
                        modified,
                        tag: None,
                    }
                }
                Item::Text => {
                    let cur = text_size(s);
                    let idx = TEXTS.iter().position(|x| x.0 == cur.0).unwrap_or(0);
                    let vals: Vec<String> = TEXTS.iter().map(|x| t(x.1).to_owned()).collect();
                    let control = pick_control_for_choices(&vals, Some(idx), Some(0), false);
                    Line::Row {
                        label: t("look.text.label").to_owned(),
                        value: t(cur.1).to_owned(),
                        values: vals,
                        control,
                        dim: false,
                        pending: false,
                        modified,
                        tag: None,
                    }
                }
                Item::Heap => {
                    let read = super::extra::heap();
                    let pending = super::extra::asked().is_some_and(|a| Some(Some(a)) != read);
                    let shown = super::extra::asked().map(Some).or(read);
                    Line::Row {
                        label: t("look.heap.label").to_owned(),
                        value: shown.map_or_else(|| t("look.heap.unknown").to_owned(), heap_name),
                        values: super::extra::HEAPS.iter().map(|&mb| heap_name(Some(mb))).collect(),
                        control: Control::Choice {
                            active: shown.flatten().and_then(|mb| {
                                super::extra::HEAPS.iter().position(|&h| h == mb)
                            }),
                            locked: read.is_none(),
                            action: false,
                        },
                        dim: read.is_none(),
                        pending,
                        modified,
                        tag: None,
                    }
                }
                Item::Start(i) => {
                    let o = &super::extra::STARTS[i];
                    let cur_idx = super::extra::current(s, i);
                    let def_idx = default_start_index(o);
                    let fixed = super::extra::fixed(i);
                    let values: Vec<String> =
                        o.values.iter().map(|v| super::extra::name(v.1).to_owned()).collect();
                    let off_on = o.values.len() == 2
                        && o.values.iter().all(|v| v.1.starts_with("menu.choice.o"));
                    let control = if fixed {
                        Control::Choice { active: Some(cur_idx), locked: true, action: false }
                    } else if off_on {
                        Control::Switch(o.values[cur_idx].0 == "1")
                    } else {
                        pick_control_for_choices(&values, Some(cur_idx), Some(def_idx), false)
                    };
                    Line::Row {
                        label: t(&format!("look.start.{}.label", o.key)).to_owned(),
                        value: values[cur_idx].clone(),
                        values,
                        control,
                        dim: fixed,
                        pending: false,
                        modified,
                        tag: None,
                    }
                }
                Item::See => {
                    let cur = menu::see(s);
                    let idx = menu::SEES.iter().position(|&v| v == cur).unwrap_or(2);
                    let def_idx =
                        menu::SEES.iter().position(|&v| v == menu::SEE_DEFAULT).unwrap_or(2);
                    let vals: Vec<String> = menu::SEES.iter().map(|v| format!("{v} %")).collect();
                    let control = pick_control_for_choices(&vals, Some(idx), Some(def_idx), false);
                    Line::Row {
                        label: t("look.see.label").to_owned(),
                        value: format!("{cur} %"),
                        values: vals,
                        control,
                        dim: false,
                        pending: false,
                        modified,
                        tag: None,
                    }
                }
                Item::Console => {
                    let chosen = menu::series_s(s);
                    let running = crate::console::current() == crate::console::Console::SeriesS;
                    let fixed = menu::console_fixed();
                    let pending = !fixed && chosen != running;
                    Line::Row {
                        label: t("look.console.label").to_owned(),
                        value: console_words[usize::from(chosen)].clone(),
                        values: console_words.to_vec(),
                        control: Control::Choice {
                            active: Some(usize::from(chosen)),
                            locked: fixed,
                            action: false,
                        },
                        dim: fixed,
                        pending,
                        modified,
                        tag: None,
                    }
                }
                Item::Opt(o) => {
                    let opt = &s.opts[o];
                    let label = menu::setting_label(opt.def).to_owned();
                    match &opt.env {
                        Some((text, _)) => Line::Row {
                            label,
                            value: clean_default_display(text),
                            values: vec![clean_default_display(text)],
                            control: Control::Choice { active: None, locked: true, action: false },
                            dim: true,
                            pending: false,
                            modified: false,
                            tag: None,
                        },
                        None => {
                            let raw_values: Vec<String> =
                                std::iter::once(clean_default_display(&opt.display_text(None)))
                                    .chain((0..opt.def.choices.len()).map(|i| {
                                        clean_default_display(&opt.display_text(Some(i)))
                                    }))
                                    .collect();
                            let texts: Vec<&str> = opt.def.choices.iter().map(|c| c.text).collect();
                            let active_idx = menu::index(opt.wanted);
                            let control = match opt.wanted {
                                pick if opt.def.key == "unlock_broken_settings" => Control::Switch(pick == Some(1)),
                                Some(i) if texts == ["off", "on"] => Control::Switch(i == 1),
                                _ if is_forced_stepper(opt.def.key) => Control::Choice {
                                    active: Some(active_idx),
                                    locked: false,
                                    action: false,
                                },
                                _ => {
                                    let def_choice = real_default_choice_idx(opt);
                                    if opt.wanted.is_none() && def_choice.is_none() {
                                        Control::Choice {
                                            active: Some(active_idx),
                                            locked: false,
                                            action: false,
                                        }
                                    } else if let Some(slider) = numeric_slider(
                                        &raw_values,
                                        Some(active_idx),
                                        def_choice,
                                        true,
                                    ) {
                                        slider
                                    } else {
                                        Control::Choice {
                                            active: Some(active_idx),
                                            locked: false,
                                            action: false,
                                        }
                                    }
                                }
                            };
                            let pending = opt.wanted != opt.running
                                && matches!(opt.when(s.live), When::Start(_));
                            let values: Vec<String> = raw_values
                                .into_iter()
                                .enumerate()
                                .map(|(j, v)| with_size(s, opt, j.checked_sub(1), v))
                                .collect();
                            let mut value = with_size(
                                s,
                                opt,
                                opt.wanted,
                                clean_default_display(&opt.display_text(opt.wanted)),
                            );
                            if opt.wanted.is_none()
                                && let Some(didx) = real_default_choice_idx(opt)
                                && value == t("look.default.title_name")
                            {
                                value = format!(
                                    "{} ({})",
                                    t("look.default.title_name"),
                                    opt.def.choices[didx].text
                                );
                            }
                            Line::Row {
                                label,
                                value,
                                values,
                                control,
                                dim: unused(s, opt),
                                pending,
                                modified,
                                tag: None,
                            }
                        }
                    }
                }
            });
        }
    }

    // Build right-side inspector details for the focused row.
    let selected_item = list.get(at).copied();
    let selected_modified = selected_item.is_some_and(|it| item_modified(s, it));
    let low_vram_card = tele.dedicated_bytes == 0
        || tele.dedicated_bytes <= 13 * (1u64 << 30)
        || (tele.vram_budget > 0 && tele.vram_used as f64 / tele.vram_budget as f64 >= 0.75);

    let active_row_action = match selected_item {
        Some(Item::Keybind(_)) => "Rebind",
        Some(Item::ResetKeybinds) => "Reset",
        Some(Item::Export | Item::Import | Item::Restart) => "Run",
        Some(it) if is_toggle_item(s, it) => "Toggle",
        Some(_) => "Choose",
        None => "Select",
    };

    let (
        help_title,
        xbox_badge,
        help_text,
        effect,
        diff,
        mut guardrail,
        status_lines,
        options,
    ) = match selected_item {
        Some(Item::QualityPreset) => {
            let active = super::extra::active_quality_preset(s);
            let cur_text = active
                .map(|idx| preset_labels[idx].clone())
                .unwrap_or_else(|| t("look.preset.custom").to_owned());
            let about = active
                .map(|idx| t(QUALITY_PRESETS[idx].about_key).to_owned())
                .unwrap_or_else(|| t("look.preset.about").to_owned());
            let opts = QUALITY_PRESETS
                .iter()
                .enumerate()
                .map(|(i, p)| (t(p.label_key).to_owned(), active == Some(i)))
                .collect();
            let diff = DiffWell {
                single_line: active.is_none().then(|| cur_text.clone()),
                left_label: "DEFAULT".to_owned(),
                left_value: t("look.preset.custom").to_owned(),
                right_label: "CURRENT".to_owned(),
                right_value: cur_text,
                pending_restart: false,
                modified: selected_modified,
            };
            (
                t("look.preset.label").to_owned(),
                None,
                about,
                EffectBadge { label: t("look.when.reset").to_owned(), tone: EffectTone::Reset },
                Some(diff),
                None,
                Vec::new(),
                opts,
            )
        }
        Some(Item::Keybind(idx)) => {
            let meta = mouse::CONTROLS[idx];
            let (clean_label, badge) = split_xbox_badge(meta.label);
            let def_key = mouse::default_binding_display(meta.key).to_ascii_uppercase();
            let cur_key = mouse::format_binding(meta.key).to_ascii_uppercase();
            let def_shown = if def_key == "(UNBOUND)" { "UNBOUND".to_owned() } else { def_key };
            let cur_shown = if cur_key == "(UNBOUND)" { "UNBOUND".to_owned() } else { cur_key };
            let is_mod = mouse::binding_is_modified(meta.key);
            let diff = DiffWell {
                single_line: (!is_mod).then(|| format!("Default · [ {cur_shown} ]")),
                left_label: "DEFAULT".to_owned(),
                left_value: format!("[ {def_shown} ]"),
                right_label: "CURRENT".to_owned(),
                right_value: format!("[ {cur_shown} ]"),
                pending_restart: false,
                modified: is_mod,
            };
            (
                clean_label,
                badge,
                meta.about.to_owned(),
                EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
                Some(diff),
                None,
                Vec::new(),
                Vec::new(),
            )
        }
        Some(Item::ResetKeybinds) => (
            t("look.keybinds.reset_label").to_owned(),
            None,
            t("look.keybinds.reset_about").to_owned(),
            EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
            None,
            None,
            Vec::new(),
            Vec::new(),
        ),
        Some(Item::Export) => (
            t("look.share.export.label").to_owned(),
            None,
            larp_core::i18n::format("look.share.export.about", &[&super::share::FILE_NAME]),
            EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
            None,
            None,
            Vec::new(),
            Vec::new(),
        ),
        Some(Item::Import) => (
            t("look.share.import.label").to_owned(),
            None,
            t("look.share.import.about").to_owned(),
            EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
            None,
            None,
            vec![t("look.share.effect").to_owned()],
            Vec::new(),
        ),
        Some(Item::Restart) => (
            t("look.restart.label").to_owned(),
            None,
            t("look.restart.about").to_owned(),
            EffectBadge { label: t("look.when.start").to_owned(), tone: EffectTone::Later },
            None,
            None,
            Vec::new(),
            Vec::new(),
        ),
        Some(Item::KeyboardDriving) => {
            let on = mouse::keyboard_driving_wanted();
            let cur = t(if on { "menu.choice.on" } else { "menu.choice.off" }).to_owned();
            let def = t("menu.choice.off").to_owned();
            (
                t("controls.keyboard_driving.label").to_owned(),
                None,
                t("controls.about.keyboard_driving").to_owned(),
                EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
                Some(DiffWell {
                    single_line: (!on).then(|| format!("Default · {def}")),
                    left_label: "DEFAULT".to_owned(),
                    left_value: def,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur,
                    pending_restart: false,
                    modified: on,
                }),
                None,
                Vec::new(),
                vec![
                    (t("menu.choice.off").to_owned(), !on),
                    (t("menu.choice.on").to_owned(), on),
                ],
            )
        }
        Some(Item::Text) => {
            let cur = t(text_size(s).1).to_owned();
            let def = t(TEXTS[0].1).to_owned();
            (
                t("look.text.label").to_owned(),
                None,
                t("look.text.about").to_owned(),
                EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
                Some(DiffWell {
                    single_line: (!selected_modified).then(|| format!("Default · {def}")),
                    left_label: "DEFAULT".to_owned(),
                    left_value: def,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur,
                    pending_restart: false,
                    modified: selected_modified,
                }),
                None,
                Vec::new(),
                TEXTS.iter().map(|x| (t(x.1).to_owned(), x.0 == text_size(s).0)).collect(),
            )
        }
        Some(Item::Heap) => {
            let read = super::extra::heap();
            let shown = super::extra::asked().map(Some).or(read);
            let cur = shown.map_or_else(|| t("look.heap.unknown").to_owned(), heap_name);
            let def = heap_name(None);
            let gr = read.is_none().then(|| GuardrailBox {
                title: t("look.guardrail.locked_title").to_owned(),
                body: t("look.heap.unknown").to_owned(),
                danger: false,
            });
            let mut st = vec![t("look.heap.admin").to_owned()];
            if let Some(a) = super::extra::asked() {
                st.push(larp_core::i18n::format("look.heap.asked", &[&heap_name(Some(a))]));
            }
            (
                t("look.heap.label").to_owned(),
                None,
                t("look.heap.about").to_owned(),
                EffectBadge { label: t("look.when.start").to_owned(), tone: EffectTone::Later },
                Some(DiffWell {
                    single_line: (!selected_modified).then(|| format!("Default · {def}")),
                    left_label: "DEFAULT".to_owned(),
                    left_value: def,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur,
                    pending_restart: super::extra::asked().is_some_and(|a| Some(Some(a)) != read),
                    modified: selected_modified,
                }),
                gr,
                st,
                super::extra::HEAPS
                    .iter()
                    .map(|&mb| (heap_name(Some(mb)), read == Some(Some(mb))))
                    .collect(),
            )
        }
        Some(Item::Start(i)) => {
            let o = &super::extra::STARTS[i];
            let cur_idx = super::extra::current(s, i);
            let def_idx = default_start_index(o);
            let live_now = matches!(
                o.key,
                "display_mode"
                    | "graphics_preset"
                    | "ds_trigger_strength"
                    | "ds_lightbar"
                    | "ds_touchpad_click"
                    | "haptics_gain"
                    | "sensitivity"
                    | "invert_y"
                    | "wheel_invert"
            ) || o.key.starts_with("panel_")
                || (o.key == "ds_haptics" && crate::modules::gameinput::dualsense_haptics_live())
                || (o.key == "vehicle_auto_center" && crate::vehicle::auto_center_hook_active());
            let fixed = super::extra::fixed(i);
            let effect = if fixed {
                EffectBadge {
                    label: t("look.when.locked").to_owned(),
                    tone: EffectTone::Locked,
                }
            } else if live_now {
                EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now }
            } else {
                EffectBadge { label: t("look.when.start").to_owned(), tone: EffectTone::Later }
            };
            let gr = if fixed {
                Some(GuardrailBox {
                    title: t("look.guardrail.locked_title").to_owned(),
                    body: larp_core::i18n::format("look.start.fixed_by", &[&o.first.unwrap_or("")]),
                    danger: false,
                })
            } else if o.key == "stream_budget" {
                Some(GuardrailBox {
                    title: t("look.guardrail.stream_title").to_owned(),
                    body: t("look.guardrail.stream_body").to_owned(),
                    danger: false,
                })
            } else {
                None
            };
            let cur = super::extra::name(o.values[cur_idx].1).to_owned();
            let def = super::extra::name(o.values[def_idx].1).to_owned();
            (
                t(&format!("look.start.{}.label", o.key)).to_owned(),
                None,
                t(&format!("look.start.{}.about", o.key)).to_owned(),
                effect,
                Some(DiffWell {
                    single_line: (!selected_modified).then(|| format!("Default · {def}")),
                    left_label: "DEFAULT".to_owned(),
                    left_value: def,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur,
                    pending_restart: false,
                    modified: selected_modified,
                }),
                gr,
                Vec::new(),
                o.values
                    .iter()
                    .enumerate()
                    .map(|(j, v)| (super::extra::name(v.1).to_owned(), j == cur_idx))
                    .collect(),
            )
        }
        Some(Item::See) => {
            let cur = format!("{} %", menu::see(s));
            let def = format!("{} %", menu::SEE_DEFAULT);
            (
                t("look.see.label").to_owned(),
                None,
                t("look.see.about").to_owned(),
                EffectBadge { label: t("look.when.now").to_owned(), tone: EffectTone::Now },
                Some(DiffWell {
                    single_line: (!selected_modified).then(|| format!("Default · {def}")),
                    left_label: "DEFAULT".to_owned(),
                    left_value: def,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur,
                    pending_restart: false,
                    modified: selected_modified,
                }),
                None,
                Vec::new(),
                menu::SEES
                    .iter()
                    .map(|&v| (format!("{v} %"), v == menu::see(s)))
                    .collect(),
            )
        }
        Some(Item::Console) => {
            let chosen = menu::series_s(s);
            let running = crate::console::current() == crate::console::Console::SeriesS;
            let fixed = menu::console_fixed();
            let pending = !fixed && chosen != running;
            let gr = fixed.then(|| GuardrailBox {
                title: t("look.guardrail.locked_title").to_owned(),
                body: t("look.console.cli").to_owned(),
                danger: false,
            });
            (
                t("look.console.label").to_owned(),
                None,
                t("look.console.about").to_owned(),
                EffectBadge {
                    label: if fixed {
                        t("look.when.locked").to_owned()
                    } else {
                        t("look.when.start").to_owned()
                    },
                    tone: if fixed { EffectTone::Locked } else { EffectTone::Later },
                },
                Some(DiffWell {
                    single_line: (!pending).then(|| format!("Active · {}", console_name(running))),
                    left_label: "ACTIVE NOW".to_owned(),
                    left_value: console_name(running).to_owned(),
                    right_label: "NEXT START".to_owned(),
                    right_value: console_words[usize::from(chosen)].clone(),
                    pending_restart: pending,
                    modified: pending,
                }),
                gr,
                Vec::new(),
                console_choice_pills(&console_words, chosen, running, fixed),
            )
        }
        Some(Item::Opt(o)) => {
            let opt = &s.opts[o];
            let raw_def = clean_default_display(&opt.display_text(None));
            let default_text = if let Some(didx) = real_default_choice_idx(opt)
                && raw_def == t("look.default.title_name")
            {
                format!("{} ({})", t("look.default.title_name"), opt.def.choices[didx].text)
            } else {
                raw_def
            };
            let mut options =
                vec![(with_size(s, opt, None, default_text.clone()), opt.wanted.is_none())];
            options.extend((0..opt.def.choices.len()).map(|i| {
                (
                    with_size(s, opt, Some(i), clean_default_display(&opt.display_text(Some(i)))),
                    opt.wanted == Some(i),
                )
            }));
            let mut st = Vec::new();
            if matches!(opt.def.key, "scaling_mode" | "upscaler_mode") {
                let (w, h) = output_size(s);
                st.push(larp_core::i18n::format("look.res.output", &[&format!("{w} × {h}")]));
                if unused(s, opt) {
                    st.push(
                        t(if opt.def.key == "scaling_mode" {
                            "look.res.unused_upscaler"
                        } else {
                            "look.res.needs_upscaler"
                        })
                        .to_owned(),
                    );
                }
            }
            let when = opt.when(s.live);
            let pending_restart = opt.wanted != opt.running && matches!(when, When::Start(_));
            let mut gr = None;
            let mut effect = match (&opt.env, opt.def.env) {
                (Some((text, _)), Some(var)) => {
                    gr = Some(GuardrailBox {
                        title: t("look.guardrail.locked_title").to_owned(),
                        body: larp_core::i18n::format("menu.effect.env", &[&var, text]),
                        danger: false,
                    });
                    EffectBadge {
                        label: t("look.when.locked").to_owned(),
                        tone: EffectTone::Locked,
                    }
                }
                _ => {
                    let ours = super::ours_status(opt.def.target);
                    if !ours.is_empty() {
                        st.push(ours);
                    }
                    match when {
                        When::Now => EffectBadge {
                            label: t("look.when.now").to_owned(),
                            tone: EffectTone::Now,
                        },
                        When::Reset => EffectBadge {
                            label: t("look.when.reset").to_owned(),
                            tone: EffectTone::Reset,
                        },
                        When::Start(_) => EffectBadge {
                            label: t("look.when.start").to_owned(),
                            tone: EffectTone::Later,
                        },
                    }
                }
            };
            let held = opt.written().or(opt.title).and_then(|value| {
                let applied = super::guarded(
                    opt.def.key, value, opt.title.unwrap_or(value), super::unlocked(&s.opts),
                    super::RT_LOCAL_BOOT.load(std::sync::atomic::Ordering::Relaxed),
                );
                (applied != value).then(|| opt.number(applied))
            });
            if opt.def.key == "rt_local_shadows" && matches!(when, When::Start(_)) {
                effect.label = "Requires restart".to_owned();
            } else if let Some(value) = &held {
                effect.label = format!("Held at {value}");
                st.push(format!("Your saved choice is unchanged. The title uses {value}."));
            }
            if gr.is_none() {
                if opt.def.key == "global_illumination_quality" {
                    gr = Some(GuardrailBox {
                        title: t("look.guardrail.gi_title").to_owned(),
                        body: t("look.guardrail.gi_body").to_owned(),
                        danger: false,
                    });
                } else if low_vram_card
                    && (matches!(
                        opt.def.key,
                        "resolution" | "upscaler" | "upscaler_mode" | "texture_detail"
                    ) || matches!(when, When::Reset))
                {
                    gr = Some(GuardrailBox {
                        title: t("look.guardrail.vram_title").to_owned(),
                        body: t("look.guardrail.vram_body").to_owned(),
                        danger: tele.vram_budget > 0
                            && tele.vram_used as f64 / tele.vram_budget as f64 >= 0.90,
                    });
                } else if tab_def.untested {
                    gr = Some(GuardrailBox {
                        title: t("look.guardrail.experimental_title").to_owned(),
                        body: t("look.guardrail.experimental_body").to_owned(),
                        danger: false,
                    });
                }
            }
            if s.manager.is_none() && opt.def.target.in_block() {
                st.push(t("menu.status.no_hooks").to_owned());
            }
            let cur_val = match &opt.env {
                Some((text, _)) => clean_default_display(text),
                None => with_size(
                    s,
                    opt,
                    opt.wanted,
                    clean_default_display(&opt.display_text(opt.wanted)),
                ),
            };
            let diff = if let Some(value) = held {
                DiffWell {
                    single_line: None,
                    left_label: "ACTIVE NOW".to_owned(),
                    left_value: value,
                    right_label: "SAVED".to_owned(),
                    right_value: cur_val,
                    pending_restart: false,
                    modified: selected_modified,
                }
            } else if pending_restart {
                DiffWell {
                    single_line: None,
                    left_label: "ACTIVE NOW".to_owned(),
                    left_value: with_size(
                        s,
                        opt,
                        opt.running,
                        clean_default_display(&opt.display_text(opt.running)),
                    ),
                    right_label: "NEXT START".to_owned(),
                    right_value: cur_val,
                    pending_restart: true,
                    modified: true,
                }
            } else {
                DiffWell {
                    single_line: (!selected_modified).then(|| default_text.clone()),
                    left_label: "DEFAULT".to_owned(),
                    left_value: default_text,
                    right_label: "CURRENT".to_owned(),
                    right_value: cur_val,
                    pending_restart: false,
                    modified: selected_modified,
                }
            };
            (
                menu::setting_label(opt.def).to_owned(),
                None,
                menu::setting_about(opt.def).to_owned(),
                effect,
                Some(diff),
                gr,
                st,
                options,
            )
        }
        None => (
            t("look.filter.empty").to_owned(),
            None,
            t("look.filter.empty_hint").to_owned(),
            EffectBadge { label: String::new(), tone: EffectTone::None },
            None,
            None,
            Vec::new(),
            Vec::new(),
        ),
    };

    if guardrail.is_none() && tab_def.untested && selected_item.is_some() {
        guardrail = Some(GuardrailBox {
            title: t("look.guardrail.experimental_title").to_owned(),
            body: t("look.guardrail.experimental_body").to_owned(),
            danger: false,
        });
    }

    let impact =
        selected_item.and_then(|it| impact_for(it, s, tab_def.group, tab_def.name));
    let pending_count = total_pending_restart_count(s, &all_tabs);
    let sidebar_tabs: Vec<SidebarTab> = all_tabs
        .iter()
        .map(|td| SidebarTab {
            name: t(td.name).to_owned(),
            group: td.group,
            modified: tab_modified_count(s, td),
            untested: td.untested,
        })
        .collect();
    let modified_total: usize = sidebar_tabs.iter().map(|t| t.modified).sum();
    let tab_modified = sidebar_tabs.get(tab).map_or(0, |t| t.modified);

    let foot_note = s.menu.note.as_ref().map(|note| {
        let is_warn = note.contains("cancel")
            || note.contains("confirm")
            || note.contains("also used by")
            || note.contains("Could not")
            || note.contains("not ")
            || note.contains("reserved");
        (note.clone(), is_warn)
    });

    s.menu.look.scroll.resize(all_tabs.len(), 0.0);
    let layout = ListLayout::new(&lines, picked, s.menu.look.scroll[tab], text_size(s).2);
    s.menu.look.scroll[tab] = layout.scroll;

    let gib = (1u64 << 30) as f64;
    let telemetry_fps = tele.fps.map(|f| format!("{:.0} FPS", f.round()));
    let telemetry_gpu = tele.gpu_busy.map(|g| format!("GPU {:.0}%", g.round()));
    let (telemetry_vram, telemetry_vram_frac) = if tele.vram_budget > 0 {
        let frac = (tele.vram_used as f32 / tele.vram_budget as f32).clamp(0.0, 1.0);
        (
            Some(format!("VRAM {:.1} / {:.1} GB", tele.vram_used as f64 / gib, tele.vram_budget as f64 / gib)),
            Some(frac),
        )
    } else {
        (None, None)
    };
    let telemetry_shared = (tele.shared_used as f64 / gib > 0.1)
        .then(|| format!("+{:.1} GB Shared", tele.shared_used as f64 / gib));

    View {
        chinese,
        adapter_pill: short_gpu_label(tele.adapter_name.as_deref(), tele.dedicated_bytes),
        profile_pill: console_short(crate::console::current() == crate::console::Console::SeriesS)
            .to_owned(),
        telemetry_fps,
        telemetry_gpu,
        telemetry_vram,
        telemetry_vram_frac,
        telemetry_shared,
        modified_total,
        pending_count,
        tabs: sidebar_tabs,
        tab,
        filter_modified: s.menu.look.filter_modified,
        tab_modified,
        lines,
        layout,
        picked,
        active_row_action,
        capturing_rebind: rebind_idx.is_some(),
        help_title,
        xbox_badge,
        help_text,
        effect,
        impact,
        diff,
        guardrail,
        status_lines,
        options,
        choosing: s.menu.look.choosing,
        hover: s.menu.look.hover,
        foot_note,
        pad: s.menu.look.pad,
        ask_reset: s.menu.look.ask_reset,
        see: menu::see(s),
        text: text_size(s).2,
        inspector_scroll: s.menu.look.inspector_scroll,
        words: Words {
            options: t("look.options").to_owned(),
            reset_title: t("look.reset.title").to_owned(),
            reset_text: t("look.reset.text").to_owned(),
            yes: t("look.reset.yes").to_owned(),
            no: t("look.reset.no").to_owned(),
            on: t("menu.choice.on").to_owned(),
            off: t("menu.choice.off").to_owned(),
            filter_all: t("look.filter.all").to_owned(),
            filter_modified: t("look.filter.modified").to_owned(),
            filter_empty: t("look.filter.empty").to_owned(),
            filter_empty_hint: t("look.filter.empty_hint").to_owned(),
            experimental: t("look.group.experimental").to_owned(),
        },
    }
}

fn opt_of<'a>(s: &'a State, key: &str) -> Option<&'a super::Opt> {
    s.opts.iter().find(|o| o.def.key == key)
}

fn value_of(opt: &super::Opt) -> Option<f64> {
    match &opt.env {
        Some((_, v)) => Some(*v),
        None => opt.wanted.map(|i| opt.def.choices[i].value),
    }
}

fn output_size(s: &State) -> (u32, u32) {
    match opt_of(s, "resolution").and_then(value_of) {
        Some(v) => larp_game::settings::size_of(v),
        None if crate::console::current() == crate::console::Console::SeriesS => (1920, 1080),
        None => (3840, 2160),
    }
}

fn upscaler_on(s: &State) -> bool {
    opt_of(s, "upscaler").and_then(value_of).is_none_or(|v| v != 0.0)
}

fn unused(s: &State, opt: &super::Opt) -> bool {
    match opt.def.key {
        "scaling_mode" => upscaler_on(s),
        "upscaler_mode" => !upscaler_on(s),
        _ => false,
    }
}

fn with_size(s: &State, opt: &super::Opt, pick: Option<usize>, text: String) -> String {
    let (w, h) = output_size(s);
    let size = match opt.def.key {
        "scaling_mode" => {
            let i = match pick {
                Some(i) => Some(i),
                None => opt.title.map(|v| v as usize),
            };
            i.and_then(|i| opt.def.choices.get(i)).and_then(|c| {
                let (a, b) = c.text.split_once('/')?;
                let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
                Some(((w as f64 * a / b).round() as u32, (h as f64 * a / b).round() as u32))
            })
        }
        "upscaler_mode" => {
            let r = match &opt.env {
                Some((_, v)) => *v,
                None => pick.map_or(0.5, |i| opt.def.choices[i].value),
            };
            let side = |x: u32| (((x as f64 * r) / 16.0).round() as u32 * 16).max(16);
            Some((side(w), side(h)))
        }
        _ => None,
    };
    match size {
        Some((a, b)) => format!("{text} · {a} × {b}"),
        None => text,
    }
}

/// Shows the menu as it stands in the redesigned sidebar look, from the next present on.
/// Returns `false` if GDI cannot paint (the caller falls back to the classic panel).
pub(super) fn show(s: &mut State) -> bool {
    if s.opts.is_empty() {
        return false;
    }
    let v = view(s);
    if paint(&v, 320, 180).is_none() {
        return false;
    }
    larp_gpu::overlay::show_painted(Arc::new(move |w, h| {
        paint(&v, w, h)
            .map(|(width, height, px)| Arc::new(larp_gpu::overlay::PaintedStrip::new(width, height, px)))
    }));
    true
}

// ---------------------------------------------------------------- design tokens & painting

type Rgb = (u8, u8, u8);

// Shared neutral obsidian surfaces across all 4 GPU themes.
const WHITE: Rgb = (0xFF, 0xFF, 0xFF);
const BLACK: Rgb = (0x00, 0x00, 0x00);
const BG_SCRIM: Rgb = (0x07, 0x09, 0x0F);
const SURFACE_BASE: Rgb = (0x0B, 0x0D, 0x14);
const SURFACE_PANEL: Rgb = (0x12, 0x15, 0x20);
const SURFACE_ELEVATED: Rgb = (0x19, 0x1D, 0x2B);
const SURFACE_HOVER_CTRL: Rgb = (0x22, 0x28, 0x3A);

// HDR10-safe text hierarchy.
const TEXT_PRIMARY: Rgb = (0xEE, 0xF2, 0xF7);
const TEXT_SECONDARY: Rgb = (0xA2, 0xAC, 0xBE);
const TEXT_MUTED: Rgb = (0x7D, 0x87, 0x9C);
const TEXT_DISABLED: Rgb = (0x58, 0x62, 0x77);

// Semantic status hues (strictly independent of GPU theme).
const SEM_GREEN: Rgb = (0x10, 0xB9, 0x81);
const SEM_GREEN_TXT: Rgb = (0x34, 0xD3, 0x99);
const SEM_CYAN: Rgb = (0x38, 0xBD, 0xF8);
const SEM_CYAN_TXT: Rgb = (0x7D, 0xD3, 0xFC);
const SEM_AMBER: Rgb = (0xF5, 0x9E, 0x0B);
const SEM_AMBER_TXT: Rgb = (0xFB, 0xBF, 0x24);
const SEM_RED: Rgb = (0xEF, 0x44, 0x44);
const SEM_RED_TXT: Rgb = (0xF8, 0x71, 0x71);

const BORDER_HAIRLINE_A: f32 = 0.07;
const BORDER_CONTROL_A: f32 = 0.12;
const SCROLL_TRACK_A: f32 = 0.04;
const SCROLL_THUMB_A: f32 = 0.18;

/// Dynamic GPU accent split (`accent_solid` vs readable `accent_text`).
#[derive(Clone, Copy, Debug)]
struct AccentTheme {
    accent_solid: Rgb,
    accent_text: Rgb,
    focus_fill: Rgb,
    focus_border: Rgb,
    focus_border_a: f32,
}

impl AccentTheme {
    fn for_key(key: &str) -> Self {
        match key {
            "emerald" => Self {
                accent_solid: (0x10, 0xB9, 0x81),
                accent_text: (0x34, 0xD3, 0x99),
                focus_fill: (0x13, 0x26, 0x24),
                focus_border: (0x10, 0xB9, 0x81),
                focus_border_a: 0.50,
            },
            "crimson" => Self {
                accent_solid: (0xE1, 0x1D, 0x48),
                accent_text: (0xFB, 0x71, 0x85),
                focus_fill: (0x29, 0x17, 0x22),
                focus_border: (0xF4, 0x3F, 0x5E),
                focus_border_a: 0.50,
            },
            "graphite" => Self {
                accent_solid: (0x64, 0x74, 0x8B),
                accent_text: (0xCB, 0xD5, 0xE1),
                focus_fill: (0x20, 0x25, 0x33),
                focus_border: (0x94, 0xA3, 0xB8),
                focus_border_a: 0.45,
            },
            _ => Self {
                // Cobalt (Intel Arc default)
                accent_solid: (0x25, 0x63, 0xEB),
                accent_text: (0x60, 0xA5, 0xFA),
                focus_fill: (0x19, 0x22, 0x38),
                focus_border: (0x3B, 0x82, 0xF6),
                focus_border_a: 0.55,
            },
        }
    }

    fn active() -> Self {
        Self::for_key(larp_gpu::overlay::panels::colour().key)
    }
}

/// Differential alpha schedule across `see` in `0..=80%`.
fn alphas_for_see(see: u8) -> (f32, f32, f32, f32) {
    let t = (f32::from(see.min(80)) / 80.0).clamp(0.0, 1.0);
    let lerp = |a: f32, b: f32| a + (b - a) * t;
    let a_scrim = lerp(0.86, 0.14);
    let a_chrome = lerp(0.98, 0.80);
    let a_panel = lerp(0.97, 0.74);
    let a_elev = (a_panel + 0.08).min(0.98);
    (a_scrim, a_chrome, a_panel, a_elev)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FontFamily {
    Ui,
    Mono,
}

type Font = (FontFamily, u32, i32);

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[repr(C)]
struct GdiSize {
    cx: i32,
    cy: i32,
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn DeleteDC(hdc: *mut c_void) -> i32;
    fn CreateDIBSection(
        hdc: *mut c_void,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, object: *mut c_void) -> *mut c_void;
    fn DeleteObject(object: *mut c_void) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face: *const u16,
    ) -> *mut c_void;
    fn SetBkMode(hdc: *mut c_void, mode: i32) -> i32;
    fn SetTextColor(hdc: *mut c_void, color: u32) -> u32;
    fn TextOutW(hdc: *mut c_void, x: i32, y: i32, text: *const u16, count: i32) -> i32;
    fn GetTextExtentPoint32W(hdc: *mut c_void, text: *const u16, count: i32, size: *mut GdiSize) -> i32;
    fn GdiFlush() -> i32;
}

const TRANSPARENT: i32 = 1;
const ANTIALIASED_QUALITY: u32 = 4;
const DEFAULT_CHARSET: u32 = 1;

struct Canvas {
    dc: *mut c_void,
    bitmap: *mut c_void,
    old: *mut c_void,
    bits: *mut u8,
    w: i32,
    h: i32,
    fonts: HashMap<(&'static str, u32, i32), *mut c_void>,
    chinese: bool,
    text_shadow: bool,
    shadow_buf: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32, chinese: bool, text_shadow: bool) -> Option<Canvas> {
        let _ = larp_gpu::overlay::fonts::ensure_loaded();
        let info = BitmapInfo {
            header: BitmapInfoHeader {
                size: size_of::<BitmapInfoHeader>() as u32,
                width: w as i32,
                height: -(h as i32),
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        // SAFETY: self-owned DC and DIB section, released in `Drop`.
        unsafe {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, std::ptr::null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT);
            Some(Canvas {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                w: w as i32,
                h: h as i32,
                fonts: HashMap::new(),
                chinese,
                text_shadow,
                shadow_buf: Vec::new(),
            })
        }
    }

    fn px(&mut self) -> &mut [u8] {
        // SAFETY: DIB pixel slice valid for canvas lifetime after GdiFlush.
        unsafe {
            GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize)
        }
    }

    fn font_for(&mut self, (family, px, weight): Font, text: &str) -> *mut c_void {
        let face = if self.chinese || larp_gpu::overlay::fonts::needs_cjk_fallback(text) {
            larp_gpu::overlay::fonts::cjk_face()
        } else {
            match family {
                FontFamily::Ui => larp_gpu::overlay::fonts::ui_face(),
                FontFamily::Mono => larp_gpu::overlay::fonts::mono_face(),
            }
        };
        *self.fonts.entry((face, px, weight)).or_insert_with(|| {
            let name: Vec<u16> = face.encode_utf16().chain([0]).collect();
            // SAFETY: self-owned HFONT, deleted in `Drop`.
            unsafe {
                CreateFontW(
                    -(px as i32),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    0,
                    0,
                    ANTIALIASED_QUALITY,
                    0,
                    name.as_ptr(),
                )
            }
        })
    }

    fn width(&mut self, text: &str, font: Font) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let f = self.font_for(font, text);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = GdiSize { cx: 0, cy: 0 };
        // SAFETY: valid DC, HFONT, and UTF-16 buffer.
        unsafe {
            SelectObject(self.dc, f);
            GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size);
        }
        size.cx as f32
    }

    /// Draws `text` starting at `x` with vertical center at `mid`, adding a
    /// 1 px `#000000 @ 55%` drop shadow when `see >= 45%`.
    fn text(&mut self, x: f32, mid: f32, text: &str, font: Font, (r, g, b): Rgb) {
        if text.is_empty() {
            return;
        }
        let f = self.font_for(font, text);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let offset = match font.0 {
            FontFamily::Ui => 0.66,
            FontFamily::Mono => 0.64,
        };
        let top = (mid - font.1 as f32 * offset).round() as i32;
        let xi = x.round() as i32;
        // SAFETY: valid DC, HFONT, and UTF-16 buffer.
        unsafe {
            SelectObject(self.dc, f);
            if self.text_shadow {
                let mut sz = GdiSize { cx: 0, cy: 0 };
                GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut sz);
                let x0 = (xi + 1).clamp(0, self.w);
                let y0 = (top + 1).clamp(0, self.h);
                let x1 = (xi + sz.cx + 3).clamp(x0, self.w);
                let y1 = (top + sz.cy + 3).clamp(y0, self.h);
                let bw = (x1 - x0) as usize;
                let bh = (y1 - y0) as usize;
                if bw > 0 && bh > 0 {
                    GdiFlush();
                    let stride = self.w as usize * 4;
                    let slice = std::slice::from_raw_parts_mut(self.bits, stride * self.h as usize);
                    self.shadow_buf.resize(bw * bh * 4, 0);
                    for row in 0..bh {
                        let src = (y0 as usize + row) * stride + x0 as usize * 4;
                        let dst = row * bw * 4;
                        self.shadow_buf[dst..dst + bw * 4].copy_from_slice(&slice[src..src + bw * 4]);
                    }
                    SetTextColor(self.dc, 0x0000_0000);
                    TextOutW(self.dc, xi + 1, top + 1, wide.as_ptr(), wide.len() as i32);
                    GdiFlush();
                    let slice = std::slice::from_raw_parts_mut(self.bits, stride * self.h as usize);
                    for row in 0..bh {
                        let src = (y0 as usize + row) * stride + x0 as usize * 4;
                        let dst = row * bw * 4;
                        for col in 0..(bw * 4) {
                            let orig = self.shadow_buf[dst + col];
                            let dark = slice[src + col];
                            // Keep original alpha intact; blend 55% black shadow on RGB.
                            if col % 4 == 3 {
                                slice[src + col] = orig;
                            } else {
                                slice[src + col] = mix(orig, dark, 0.55);
                            }
                        }
                    }
                }
            }
            SetTextColor(self.dc, u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16);
            TextOutW(self.dc, xi, top, wide.as_ptr(), wide.len() as i32);
        }
    }

    fn text_right(&mut self, right: f32, mid: f32, text: &str, font: Font, rgb: Rgb) {
        let w = self.width(text, font);
        self.text(right - w, mid, text, font, rgb);
    }

    fn text_center(&mut self, cx: f32, mid: f32, text: &str, font: Font, rgb: Rgb) {
        let w = self.width(text, font);
        self.text(cx - w / 2.0, mid, text, font, rgb);
    }

    fn fitted(&mut self, text: &str, font: Font, room: f32) -> String {
        if room <= 0.0 {
            return String::new();
        }
        if self.width(text, font) <= room {
            return text.to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        for n in (0..chars.len()).rev() {
            let cut = chars[..n].iter().collect::<String>().trim_end().to_owned() + "…";
            if self.width(&cut, font) <= room {
                return cut;
            }
        }
        String::new()
    }

    fn wrap(&mut self, text: &str, font: Font, room: f32) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = String::new();
        let cjk = text.chars().any(|c| larp_core::i18n::char_width(c) > 1);
        let pieces: Vec<String> = if cjk {
            text.chars().map(String::from).collect()
        } else {
            text.split_whitespace().map(|w| format!("{w} ")).collect()
        };
        for p in pieces {
            let next = format!("{line}{p}");
            if !line.is_empty() && self.width(next.trim_end(), font) > room {
                lines.push(line.trim_end().to_owned());
                line = p;
            } else {
                line = next;
            }
        }
        if !line.trim().is_empty() {
            lines.push(line.trim_end().to_owned());
        }
        lines
    }

    fn put(px: &mut [u8], w: i32, h: i32, x: i32, y: i32, (r, g, b): Rgb, a: f32, solid: bool) {
        if x < 0 || y < 0 || x >= w || y >= h || a <= 0.0 {
            return;
        }
        let a = a.min(1.0);
        let i = (y * w + x) as usize * 4;
        let p = &mut px[i..i + 4];
        p[0] = mix(p[0], b, a);
        p[1] = mix(p[1], g, a);
        p[2] = mix(p[2], r, a);
        if solid {
            let old = f32::from(p[3]);
            p[3] = (old + (255.0 - old) * a).round().clamp(1.0, 255.0) as u8;
        }
    }

    fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, rgb: Rgb, a: f32, solid: bool) {
        let (w, h) = (self.w, self.h);
        let px = self.px();
        for y in (y0.floor() as i32).max(0)..(y1.ceil() as i32).min(h) {
            let cy = (y1.min(y as f32 + 1.0) - y0.max(y as f32)).clamp(0.0, 1.0);
            for x in (x0.floor() as i32).max(0)..(x1.ceil() as i32).min(w) {
                let cx = (x1.min(x as f32 + 1.0) - x0.max(x as f32)).clamp(0.0, 1.0);
                Self::put(px, w, h, x, y, rgb, a * cx * cy, solid);
            }
        }
    }

    fn shape(
        &mut self,
        (x0, y0, x1, y1): (f32, f32, f32, f32),
        rgb: Rgb,
        a: f32,
        solid: bool,
        d: impl Fn(f32, f32) -> f32,
    ) {
        let (w, h) = (self.w, self.h);
        let px = self.px();
        for y in (y0.floor() as i32 - 1).max(0)..(y1.ceil() as i32 + 1).min(h) {
            for x in (x0.floor() as i32 - 1).max(0)..(x1.ceil() as i32 + 1).min(w) {
                let cover = (0.5 - d(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
                if cover > 0.0 {
                    Self::put(px, w, h, x, y, rgb, a * cover, solid);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn round_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, rgb: Rgb, a: f32, solid: bool) {
        let hw = ((x1 - x0) * 0.5).max(0.0);
        let hh = ((y1 - y0) * 0.5).max(0.0);
        let rad = r.min(hw).min(hh).max(0.0);
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let bx = hw - rad;
        let by = hh - rad;
        self.shape((x0, y0, x1, y1), rgb, a, solid, |px, py| {
            let qx = (px - cx).abs() - bx;
            let qy = (py - cy).abs() - by;
            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - rad
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn round_outline(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, t: f32, rgb: Rgb, a: f32) {
        let hw = ((x1 - x0) * 0.5).max(0.0);
        let hh = ((y1 - y0) * 0.5).max(0.0);
        let rad = r.min(hw).min(hh).max(0.0);
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let bx = hw - rad;
        let by = hh - rad;
        let half_t = (t * 0.5).max(0.5);
        self.shape(
            (x0 - half_t, y0 - half_t, x1 + half_t, y1 + half_t),
            rgb,
            a,
            true,
            |px, py| {
                let qx = (px - cx).abs() - bx;
                let qy = (py - cy).abs() - by;
                let ox = qx.max(0.0);
                let oy = qy.max(0.0);
                let sd = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - rad;
                sd.abs() - half_t
            },
        );
    }

    fn capsule(&mut self, x: f32, y: f32, w: f32, h: f32, rgb: Rgb) {
        let r = h / 2.0;
        let (ax, bx, cy) = (x + r, x + w - r, y + r);
        self.shape((x, y, x + w, y + h), rgb, 1.0, true, |px, py| {
            let qx = px.clamp(ax, bx);
            ((px - qx).powi(2) + (py - cy).powi(2)).sqrt() - r
        });
    }

    fn disc(&mut self, cx: f32, cy: f32, r: f32, rgb: Rgb) {
        self.shape((cx - r, cy - r, cx + r, cy + r), rgb, 1.0, true, |px, py| {
            ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r
        });
    }

    fn line(&mut self, (ax, ay): (f32, f32), (bx, by): (f32, f32), t: f32, rgb: Rgb) {
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(1e-6);
        let r = t / 2.0;
        let b = (ax.min(bx) - r, ay.min(by) - r, ax.max(bx) + r, ay.max(by) + r);
        self.shape(b, rgb, 1.0, true, |px, py| {
            let s = (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0);
            ((px - ax - s * dx).powi(2) + (py - ay - s * dy).powi(2)).sqrt() - r
        });
    }

    fn chevron(&mut self, x: f32, y: f32, h: f32, right: bool, rgb: Rgb) {
        let w = h * 0.45 * if right { 1.0 } else { -1.0 };
        let t = (h * 0.14).max(1.4);
        self.line((x - w / 2.0, y - h / 2.0), (x + w / 2.0, y), t, rgb);
        self.line((x + w / 2.0, y), (x - w / 2.0, y + h / 2.0), t, rgb);
    }

    /// Filled warning triangle (`▲`) drawn via pure SDF.
    fn triangle_up(&mut self, cx: f32, cy: f32, size: f32, rgb: Rgb) {
        let h = size * 0.88;
        let top_y = cy - h * 0.52;
        let bot_y = cy + h * 0.48;
        let half_w = size * 0.54;
        self.shape((cx - half_w - 1.0, top_y - 1.0, cx + half_w + 1.0, bot_y + 1.0), rgb, 1.0, true, |px, py| {
            let ty = (py - top_y) / (bot_y - top_y);
            let dy_top = top_y - py;
            let dy_bot = py - bot_y;
            let w_at = (ty * half_w).max(0.0);
            let dx = (px - cx).abs() - w_at;
            dx.max(dy_top).max(dy_bot)
        });
    }

    /// Crisp vector circular refresh/restart icon (no Unicode tofu risk).
    fn refresh_icon(&mut self, cx: f32, cy: f32, r: f32, rgb: Rgb) {
        let t = (r * 0.34).max(1.3);
        let pad = r + t;
        self.shape((cx - pad, cy - pad, cx + pad, cy + pad), rgb, 0.95, true, |px, py| {
            let dx = px - cx;
            let dy = py - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring = (dist - r).abs() - t * 0.5;
            // Open ~75° gap in top-right quadrant for an unmistakable arrow silhouette.
            let ang = dy.atan2(dx);
            if ang > -1.05 && ang < -0.10 {
                return 10.0;
            }
            ring
        });
        let tip_x = cx + r * (-1.05f32).cos();
        let tip_y = cy + r * (-1.05f32).sin();
        self.line((tip_x - r * 0.48, tip_y - r * 0.14), (tip_x + r * 0.08, tip_y + r * 0.04), t, rgb);
        self.line((tip_x - r * 0.12, tip_y + r * 0.48), (tip_x + r * 0.08, tip_y + r * 0.04), t, rgb);
    }

    /// Crisp vector padlock icon for env/CLI-locked rows (no font glyph dependency).
    fn padlock(&mut self, cx: f32, cy: f32, s: f32, rgb: Rgb) {
        let body_w = s * 10.5;
        let body_h = s * 7.8;
        let by0 = cy - body_h * 0.25;
        let bx0 = cx - body_w * 0.5;
        let sh_r = s * 3.1;
        let sh_cy = by0 - s * 1.1;
        self.round_outline(
            cx - sh_r,
            sh_cy - sh_r,
            cx + sh_r,
            by0 + s * 1.6,
            sh_r,
            (s * 1.5).max(1.2),
            rgb,
            0.90,
        );
        self.round_rect(bx0, by0, bx0 + body_w, by0 + body_h, s * 1.8, rgb, 0.90, true);
    }

    /// Converts BGRA DIB pixels into straight-alpha RGBA for the overlay blend pass.
    fn finish(mut self) -> Vec<[u8; 4]> {
        self.px()
            .chunks_exact(4)
            .map(|p| [p[2], p[1], p[0], if p[3] == 0 { 255 } else { p[3] }])
            .collect()
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: objects created by `new` and `font_for`, deselected before deletion.
        unsafe {
            SelectObject(self.dc, self.old);
            for &f in self.fonts.values() {
                DeleteObject(f);
            }
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn mix(a: u8, b: u8, t: f32) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round().clamp(0.0, 255.0) as u8
}

fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    (mix(a.0, b.0, t), mix(a.1, b.1, t), mix(a.2, b.2, t))
}

#[derive(Clone, Copy)]
struct Geo {
    k: f32,
    ox: f32,
    oy: f32,
    text: f32,
}

impl Geo {
    fn for_size(w: u32, h: u32, text: f32) -> Self {
        let k = (w as f32 / 1920.0).min(h as f32 / 1080.0);
        Self {
            k,
            ox: (w as f32 - 1920.0 * k) / 2.0,
            oy: (h as f32 - 1080.0 * k) / 2.0,
            text,
        }
    }
    fn x(&self, v: f32) -> f32 {
        self.ox + v * self.k
    }
    fn y(&self, v: f32) -> f32 {
        self.oy + v * self.k
    }
    fn s(&self, v: f32) -> f32 {
        v * self.k
    }
    fn to_ref(&self, px: f32, py: f32) -> Option<(f32, f32)> {
        if self.k <= 0.0 {
            return None;
        }
        Some(((px - self.ox) / self.k, (py - self.oy) / self.k))
    }
    fn px_capped(&self, v: f32, max_scale: f32) -> u32 {
        (v * self.k * self.text.min(max_scale)).round().max(8.0) as u32
    }
}

/// Returns `(fill_rgb, fill_alpha, border_rgb, border_alpha, text_rgb)` for semantic pills.
fn effect_style(tone: EffectTone) -> (Rgb, f32, Rgb, f32, Rgb) {
    match tone {
        EffectTone::Now => (SEM_GREEN, 0.13, SEM_GREEN, 0.32, SEM_GREEN_TXT),
        EffectTone::Reset => (SEM_CYAN, 0.13, SEM_CYAN, 0.34, SEM_CYAN_TXT),
        EffectTone::Later => (SEM_AMBER, 0.14, SEM_AMBER, 0.38, SEM_AMBER_TXT),
        EffectTone::Locked => (SEM_RED, 0.14, SEM_RED, 0.38, SEM_RED_TXT),
        EffectTone::None => (SURFACE_ELEVATED, 0.90, WHITE, 0.12, TEXT_SECONDARY),
    }
}

/// Shared centered `460 px`-wide modal shell (`SURFACE_ELEVATED #191D2B`).
#[allow(clippy::too_many_arguments)]
fn draw_modal_shell(
    c: &mut Canvas,
    geo: Geo,
    w: u32,
    h: u32,
    rect: RefRect,
    border_rgb: Rgb,
    border_a: f32,
) {
    c.rect(0.0, 0.0, w as f32, h as f32, BLACK, 0.55, false);
    let x0 = geo.x(rect.x0);
    let y0 = geo.y(rect.y0);
    let x1 = geo.x(rect.x1);
    let y1 = geo.y(rect.y1);
    let r = geo.s(12.0);
    c.round_rect(x0, y0, x1, y1, r, SURFACE_ELEVATED, 0.98, true);
    c.round_outline(x0, y0, x1, y1, r, geo.s(1.2).max(1.0), border_rgb, border_a);
}

/// Measures actual GDI width of segmented choices; returns `false` when it exceeds `380 px`.
fn segmented_fits_width(c: &mut Canvas, geo: Geo, values: &[String], font: Font, avail: f32) -> bool {
    if !(2..=4).contains(&values.len()) {
        return false;
    }
    let cap = geo.s(380.0).min(avail);
    let pad_each = geo.s(22.0);
    let total: f32 = values.iter().map(|v| c.width(v, font) + pad_each).sum::<f32>() + geo.s(8.0);
    total <= cap
}

#[allow(clippy::too_many_arguments)]
fn draw_stepper(
    c: &mut Canvas,
    geo: Geo,
    theme: AccentTheme,
    value: &str,
    count: usize,
    active: Option<usize>,
    mid: f32,
    right_edge: f32,
    label_end: f32,
    picked: bool,
    dim: bool,
    pending: bool,
    locked: bool,
    action: bool,
) {
    let ui_val: Font = (FontFamily::Ui, geo.px_capped(17.5, 1.15), 600);
    let val_ink = if dim {
        TEXT_DISABLED
    } else if pending {
        SEM_AMBER_TXT
    } else if picked {
        TEXT_PRIMARY
    } else {
        TEXT_PRIMARY
    };

    if action {
        let room = (right_edge - label_end - geo.s(24.0)).max(geo.s(100.0));
        let shown = c.fitted(value, ui_val, room);
        let sw = c.width(&shown, ui_val);
        let bw = sw + geo.s(26.0);
        let bh = geo.s(32.0);
        let bx0 = right_edge - bw;
        let fill = if pending { SEM_AMBER } else { SURFACE_ELEVATED };
        let fill_a = if pending { 0.16 } else if picked { 1.0 } else { 0.90 };
        let brd = if pending { SEM_AMBER } else if picked { theme.focus_border } else { WHITE };
        let brd_a = if pending { 0.48 } else if picked { theme.focus_border_a } else { BORDER_CONTROL_A };
        c.round_rect(bx0, mid - bh * 0.5, right_edge, mid + bh * 0.5, geo.s(7.0), fill, fill_a, true);
        c.round_outline(bx0, mid - bh * 0.5, right_edge, mid + bh * 0.5, geo.s(7.0), geo.s(1.0).max(1.0), brd, brd_a);
        c.text_center((bx0 + right_edge) * 0.5, mid, &shown, ui_val, if pending { SEM_AMBER_TXT } else { TEXT_PRIMARY });
        return;
    }

    if locked {
        let room = (right_edge - label_end - geo.s(50.0)).max(geo.s(80.0));
        let shown = c.fitted(value, ui_val, room);
        c.text_right(right_edge, mid, &shown, ui_val, TEXT_MUTED);
        let lw = c.width(&shown, ui_val);
        c.padlock(right_edge - lw - geo.s(16.0), mid, geo.k, TEXT_MUTED);
        return;
    }

    let multi = count > 1;
    let mut end = right_edge;
    if multi {
        let chev_h = geo.s(11.5);
        let chev_r = right_edge - geo.s(4.0);
        let chev_l = chev_r - geo.s(22.0);
        let chev_ink = if picked { theme.accent_text } else { TEXT_MUTED };
        c.chevron(chev_l, mid, chev_h, false, chev_ink);
        c.chevron(chev_r, mid, chev_h, true, chev_ink);
        end = chev_l - geo.s(16.0);
    }

    // Subtle 4 px pips for 2..=6 choices (never ugly `2/5` fractions).
    let show_pips = multi && (2..=6).contains(&count);
    let pip_r = geo.s(2.1);
    let pip_gap = geo.s(8.0);
    let pips_w = if show_pips { (count as f32 - 1.0) * pip_gap + pip_r * 2.0 + geo.s(12.0) } else { 0.0 };
    let room = (end - label_end - geo.s(24.0) - pips_w).max(geo.s(100.0));
    let shown = c.fitted(value, ui_val, room);

    // NO blue box around right-side values on focused rows!
    c.text_right(end, mid, &shown, ui_val, val_ink);
    if show_pips {
        let tw = c.width(&shown, ui_val);
        let mut px = end - tw - geo.s(14.0) - (count as f32 - 1.0) * pip_gap;
        for i in 0..count {
            let is_on = active == Some(i);
            let col = if is_on {
                theme.accent_solid
            } else {
                mix_rgb(SURFACE_PANEL, WHITE, 0.22)
            };
            c.disc(px, mid, if is_on { pip_r * 1.15 } else { pip_r }, col);
            px += pip_gap;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_control(
    c: &mut Canvas,
    geo: Geo,
    theme: AccentTheme,
    control: Control,
    value: &str,
    values: &[String],
    mid: f32,
    row_x1: f32,
    label_end: f32,
    picked: bool,
    dim: bool,
    pending: bool,
    yes_no: (&str, &str),
) {
    let mono_val: Font = (FontFamily::Mono, geo.px_capped(15.5, 1.14), 600);
    let mono_cap: Font = (FontFamily::Mono, geo.px_capped(14.0, 1.12), 600);
    let right_edge = row_x1 - geo.s(16.0);

    match control {
        Control::Switch(on) => {
            let sw_w = geo.s(46.0);
            let sw_h = geo.s(24.0);
            let sw_x = right_edge - sw_w;
            let track = if on {
                theme.accent_solid
            } else if picked {
                SURFACE_HOVER_CTRL
            } else {
                (0x2A, 0x30, 0x42)
            };
            c.capsule(sw_x, mid - sw_h * 0.5, sw_w, sw_h, track);
            let thumb_r = sw_h * 0.5 - geo.s(3.0);
            let thumb_cx = if on { sw_x + sw_w - sw_h * 0.5 } else { sw_x + sw_h * 0.5 };
            c.disc(thumb_cx, mid, thumb_r, TEXT_PRIMARY);
            let word = if on { yes_no.0 } else { yes_no.1 };
            c.text_right(
                sw_x - geo.s(12.0),
                mid,
                word,
                mono_val,
                if dim { TEXT_DISABLED } else if on { theme.accent_text } else { TEXT_MUTED },
            );
        }
        Control::Segmented { active } => {
            let seg_font: Font = (FontFamily::Ui, geo.px_capped(14.5, 1.12), 600);
            let avail = right_edge - label_end - geo.s(20.0);
            if !segmented_fits_width(c, geo, values, seg_font, avail) {
                draw_stepper(
                    c, geo, theme, value, values.len(), active, mid, right_edge, label_end, picked,
                    dim, pending, false, false,
                );
                return;
            }
            let count = values.len().max(1);
            let pad = geo.s(3.0);
            let widths: Vec<f32> = values.iter().map(|v| c.width(v, seg_font) + geo.s(22.0)).collect();
            let total_w = widths.iter().sum::<f32>() + pad * 2.0;
            let pill_h = geo.s(32.0);
            let x0 = right_edge - total_w;
            let y0 = mid - pill_h * 0.5;
            c.round_rect(x0, y0, right_edge, y0 + pill_h, geo.s(8.0), SURFACE_BASE, 0.94, true);
            c.round_outline(
                x0,
                y0,
                right_edge,
                y0 + pill_h,
                geo.s(8.0),
                geo.s(1.0).max(1.0),
                WHITE,
                BORDER_CONTROL_A,
            );
            let mut sx = x0 + pad;
            for (i, (seg, seg_w)) in values.iter().zip(widths).enumerate() {
                let is_on = active == Some(i);
                if is_on {
                    c.round_rect(
                        sx,
                        y0 + pad,
                        sx + seg_w,
                        y0 + pill_h - pad,
                        geo.s(6.0),
                        if dim { TEXT_DISABLED } else { theme.accent_solid },
                        1.0,
                        true,
                    );
                }
                c.text_center(
                    sx + seg_w * 0.5,
                    mid,
                    seg,
                    seg_font,
                    if is_on {
                        WHITE
                    } else if picked {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if i + 1 < count {
                    let _ = count;
                }
                sx += seg_w;
            }
        }
        Control::Slider { fraction, default_frac } => {
            let chev_h = geo.s(11.5);
            let chev_r = right_edge - geo.s(4.0);
            let chev_l = chev_r - geo.s(22.0);
            let chev_ink = if picked { theme.accent_text } else { TEXT_MUTED };
            c.chevron(chev_l, mid, chev_h, false, chev_ink);
            c.chevron(chev_r, mid, chev_h, true, chev_ink);

            let val_right = chev_l - geo.s(14.0);
            let shown = c.fitted(value, mono_val, geo.s(220.0));
            let val_w = c.width(&shown, mono_val);
            let val_ink = if dim {
                TEXT_DISABLED
            } else if pending {
                SEM_AMBER_TXT
            } else if picked {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };
            c.text_right(val_right, mid, &shown, mono_val, val_ink);

            let track_end = val_right - val_w.max(geo.s(54.0)) - geo.s(14.0);
            let avail_track = (track_end - label_end - geo.s(20.0)).min(geo.s(180.0));
            if avail_track >= geo.s(64.0) {
                let track_x0 = track_end - avail_track;
                let track_h = geo.s(6.0);
                c.capsule(track_x0, mid - track_h * 0.5, avail_track, track_h, SURFACE_HOVER_CTRL);
                let frac = fraction.clamp(0.0, 1.0);
                if frac > 0.001 {
                    c.capsule(
                        track_x0,
                        mid - track_h * 0.5,
                        (avail_track * frac).max(track_h).min(avail_track),
                        track_h,
                        if dim { TEXT_DISABLED } else { theme.accent_solid },
                    );
                }
                if let Some(df) = default_frac {
                    let tx = track_x0 + avail_track * df.clamp(0.0, 1.0);
                    c.rect(
                        tx - geo.s(1.0),
                        mid - geo.s(5.0),
                        tx + geo.s(1.0),
                        mid + geo.s(5.0),
                        WHITE,
                        0.35,
                        true,
                    );
                }
                let knob_x = track_x0 + avail_track * frac;
                let knob_r = if picked { geo.s(6.5) } else { geo.s(5.0) };
                c.disc(knob_x, mid, knob_r, if picked { WHITE } else { TEXT_PRIMARY });
            }
        }
        Control::Choice { active, locked, action } => {
            draw_stepper(
                c, geo, theme, value, values.len(), active, mid, right_edge, label_end, picked,
                dim, pending, locked, action,
            );
        }
        Control::Keycap { capturing, modified } => {
            let room = (right_edge - label_end - geo.s(24.0)).max(geo.s(100.0));
            let shown = c.fitted(value, mono_cap, room - geo.s(24.0));
            let kw = c.width(&shown, mono_cap);
            let pill_w = (kw + geo.s(22.0)).max(geo.s(54.0));
            let pill_h = geo.s(28.0);
            let x0 = right_edge - pill_w;
            let y0 = mid - pill_h * 0.5;
            if capturing {
                c.round_rect(x0, y0, right_edge, y0 + pill_h, geo.s(6.0), theme.accent_solid, 0.20, true);
                c.round_outline(
                    x0,
                    y0,
                    right_edge,
                    y0 + pill_h,
                    geo.s(6.0),
                    geo.s(1.5).max(1.2),
                    theme.accent_solid,
                    0.95,
                );
                c.text_center((x0 + right_edge) * 0.5, mid, &shown, mono_cap, TEXT_PRIMARY);
            } else {
                let border_c = if modified { theme.focus_border } else { WHITE };
                let border_a = if modified { theme.focus_border_a } else { BORDER_CONTROL_A };
                c.round_rect(x0, y0, right_edge, y0 + pill_h, geo.s(6.0), SURFACE_ELEVATED, 0.96, true);
                c.round_outline(
                    x0,
                    y0,
                    right_edge,
                    y0 + pill_h,
                    geo.s(6.0),
                    geo.s(1.0).max(1.0),
                    border_c,
                    border_a,
                );
                c.text_center(
                    (x0 + right_edge) * 0.5,
                    mid,
                    &shown,
                    mono_cap,
                    if value == "UNBOUND" { TEXT_MUTED } else { TEXT_PRIMARY },
                );
            }
        }
    }
}

fn footer_hint_width(c: &mut Canvas, geo: Geo, keycap: &str, label: &str) -> f32 {
    let key_font: Font = (FontFamily::Mono, geo.px_capped(12.5, 1.08), 700);
    let lbl_font: Font = (FontFamily::Ui, geo.px_capped(13.5, 1.08), 500);
    let lw = c.width(label, lbl_font);
    let kw = c.width(keycap, key_font);
    (kw + geo.s(14.0)).max(geo.s(26.0)) + geo.s(7.0) + lw
}

#[allow(clippy::too_many_arguments)]
fn draw_footer_hint(
    c: &mut Canvas,
    geo: Geo,
    right: f32,
    mid: f32,
    keycap: &str,
    label: &str,
) -> f32 {
    let key_font: Font = (FontFamily::Mono, geo.px_capped(12.5, 1.08), 700);
    let lbl_font: Font = (FontFamily::Ui, geo.px_capped(13.5, 1.08), 500);
    let lw = c.width(label, lbl_font);
    let kw = c.width(keycap, key_font);
    let cap_w = (kw + geo.s(14.0)).max(geo.s(26.0));
    let cap_h = geo.s(22.0);
    let gap = geo.s(7.0);
    let lbl_x = right - lw;
    let cap_x1 = lbl_x - gap;
    let cap_x0 = cap_x1 - cap_w;

    c.round_rect(cap_x0, mid - cap_h * 0.5, cap_x1, mid + cap_h * 0.5, geo.s(5.0), SURFACE_ELEVATED, 0.96, true);
    c.round_outline(
        cap_x0,
        mid - cap_h * 0.5,
        cap_x1,
        mid + cap_h * 0.5,
        geo.s(5.0),
        geo.s(1.0).max(1.0),
        WHITE,
        BORDER_CONTROL_A,
    );
    c.text_center((cap_x0 + cap_x1) * 0.5, mid, keycap, key_font, TEXT_PRIMARY);
    c.text(lbl_x, mid, label, lbl_font, TEXT_SECONDARY);
    cap_x0
}

fn draw_impact_card(
    c: &mut Canvas,
    geo: Geo,
    theme: AccentTheme,
    impact: SettingImpact,
    x0: f32,
    x1: f32,
    y0: f32,
) -> f32 {
    let card_h = geo.s(58.0);
    let line_t = geo.s(1.0).max(1.0);
    c.round_rect(x0, y0, x1, y0 + card_h, geo.s(8.0), SURFACE_ELEVATED, 0.92, true);
    c.round_outline(x0, y0, x1, y0 + card_h, geo.s(8.0), line_t, WHITE, BORDER_HAIRLINE_A);

    let cols: Vec<(&str, u8)> = match impact.latency {
        Some(lat) => vec![
            (t("look.impact.gpu"), impact.gpu),
            (t("look.impact.vram"), impact.vram),
            (t("look.impact.latency"), lat),
        ],
        None => vec![
            (t("look.impact.gpu"), impact.gpu),
            (t("look.impact.vram"), impact.vram),
        ],
    };
    let cw = (x1 - x0) / cols.len() as f32;
    let lbl_f: Font = (FontFamily::Mono, geo.px_capped(11.0, 1.08), 700);
    let pip_w = geo.s(16.0);
    let pip_h = geo.s(5.0);
    let pip_gap = geo.s(5.0);

    for (i, (label, level)) in cols.iter().enumerate() {
        let cx0 = x0 + cw * i as f32;
        if i > 0 {
            c.rect(cx0, y0 + geo.s(12.0), cx0 + line_t, y0 + card_h - geo.s(12.0), WHITE, BORDER_HAIRLINE_A, true);
        }
        c.text(cx0 + geo.s(14.0), y0 + geo.s(19.0), label, lbl_f, TEXT_MUTED);
        let mut px = cx0 + geo.s(14.0);
        let py = y0 + geo.s(36.0);
        for p in 0..4u8 {
            let filled = p < *level;
            let col = if filled {
                if *level >= 4 && p == 3 { SEM_AMBER } else { theme.accent_solid }
            } else {
                WHITE
            };
            let a = if filled { 1.0 } else { 0.12 };
            c.round_rect(px, py, px + pip_w, py + pip_h, geo.s(2.5), col, a, true);
            px += pip_w + pip_gap;
        }
    }
    y0 + card_h + geo.s(16.0)
}

/// Renders the entire 3-zone obsidian F10 settings menu into an output-sized RGBA buffer.
fn paint(v: &View, w: u32, h: u32) -> Option<(u32, u32, Vec<[u8; 4]>)> {
    if w < 64 || h < 36 {
        return None;
    }
    let mut c = Canvas::new(w, h, v.chinese, v.see >= 45)?;
    let theme = AccentTheme::active();
    let geo = Geo::for_size(w, h, v.text);
    let (a_scrim, a_chrome, a_panel, a_elev) = alphas_for_see(v.see);

    // 1. Neutral obsidian scrim with differential transparency.
    {
        let alpha = (a_scrim * 255.0).round().clamp(0.0, 255.0) as u8;
        let px = c.px();
        for p in px.chunks_exact_mut(4) {
            p[0] = BG_SCRIM.2;
            p[1] = BG_SCRIM.1;
            p[2] = BG_SCRIM.0;
            p[3] = alpha;
        }
    }

    let line_t = geo.s(1.0).max(1.0);
    let card_r = geo.s(12.0);
    let micro_font: Font = (FontFamily::Mono, geo.px_capped(11.5, 1.08), 700);
    let badge_font: Font = (FontFamily::Mono, geo.px_capped(12.5, 1.08), 600);

    // 2. Top Header Bar (`72 px`, no duplicate brand badge).
    c.rect(0.0, 0.0, w as f32, geo.y(HEADER_H), SURFACE_BASE, a_chrome, true);
    c.rect(0.0, geo.y(HEADER_H) - line_t, w as f32, geo.y(HEADER_H), WHITE, BORDER_HAIRLINE_A, true);

    let hdr_mid = geo.y(HEADER_H * 0.5);
    c.round_rect(
        geo.x(SIDEBAR_X0),
        hdr_mid - geo.s(10.0),
        geo.x(SIDEBAR_X0 + 3.0),
        hdr_mid + geo.s(10.0),
        geo.s(1.5),
        theme.accent_solid,
        1.0,
        true,
    );
    let brand_font: Font = (FontFamily::Ui, geo.px_capped(20.0, 1.12), 700);
    let brand = "BATTLEMAGE UNIFIED";
    c.text(geo.x(SIDEBAR_X0 + 14.0), hdr_mid, brand, brand_font, TEXT_PRIMARY);
    let mut lx = geo.x(SIDEBAR_X0 + 14.0) + c.width(brand, brand_font) + geo.s(14.0);

    for pill_txt in [v.adapter_pill.as_deref(), Some(v.profile_pill.as_str())].into_iter().flatten() {
        let pw = c.width(pill_txt, badge_font);
        let px1 = lx + pw + geo.s(18.0);
        c.round_rect(lx, hdr_mid - geo.s(12.0), px1, hdr_mid + geo.s(12.0), geo.s(6.0), SURFACE_ELEVATED, a_elev, true);
        c.round_outline(lx, hdr_mid - geo.s(12.0), px1, hdr_mid + geo.s(12.0), geo.s(6.0), line_t, WHITE, BORDER_CONTROL_A);
        c.text_center((lx + px1) * 0.5, hdr_mid, pill_txt, badge_font, TEXT_SECONDARY);
        lx = px1 + geo.s(8.0);
    }

    // Header Right: F9-aligned plain-English telemetry capsule.
    let mut tele_segs: Vec<String> = Vec::new();
    if let Some(fps) = &v.telemetry_fps {
        tele_segs.push(fps.clone());
    }
    if let Some(gpu) = &v.telemetry_gpu {
        tele_segs.push(gpu.clone());
    }
    if let Some(vram) = &v.telemetry_vram {
        tele_segs.push(vram.clone());
    }
    let tele_font: Font = (FontFamily::Mono, geo.px_capped(13.0, 1.08), 600);
    let tx_right = geo.x(INSPECTOR_X1);
    let sep = "  │  ";
    if !tele_segs.is_empty() {
        let joined = tele_segs.join(sep);
        let mut content_w = c.width(&joined, tele_font);
        if v.telemetry_vram_frac.is_some() {
            content_w += geo.s(12.0 + 44.0);
        }
        if let Some(sh) = &v.telemetry_shared {
            content_w += geo.s(14.0) + c.width(sh, badge_font) + geo.s(14.0);
        }
        let tx0 = tx_right - content_w - geo.s(38.0);
        c.round_rect(tx0, hdr_mid - geo.s(16.0), tx_right, hdr_mid + geo.s(16.0), geo.s(16.0), SURFACE_ELEVATED, a_elev, true);
        c.round_outline(tx0, hdr_mid - geo.s(16.0), tx_right, hdr_mid + geo.s(16.0), geo.s(16.0), line_t, WHITE, BORDER_CONTROL_A);
        c.disc(tx0 + geo.s(14.0), hdr_mid, geo.s(3.5), SEM_GREEN_TXT);
        let mut cx = tx0 + geo.s(26.0);
        c.text(cx, hdr_mid, &joined, tele_font, TEXT_PRIMARY);
        cx += c.width(&joined, tele_font);
        if let Some(frac) = v.telemetry_vram_frac {
            cx += geo.s(12.0);
            let bar_w = geo.s(44.0);
            let bar_h = geo.s(6.0);
            let bar_col = if frac > 0.90 {
                SEM_RED
            } else if frac >= 0.78 {
                SEM_AMBER
            } else {
                theme.accent_solid
            };
            c.round_rect(cx, hdr_mid - bar_h * 0.5, cx + bar_w, hdr_mid + bar_h * 0.5, bar_h * 0.5, WHITE, 0.14, true);
            if frac > 0.01 {
                c.capsule(cx, hdr_mid - bar_h * 0.5, (bar_w * frac).max(bar_h), bar_h, bar_col);
            }
            cx += bar_w;
        }
        if let Some(sh) = &v.telemetry_shared {
            cx += geo.s(10.0);
            let sw = c.width(sh, badge_font) + geo.s(12.0);
            c.round_rect(cx, hdr_mid - geo.s(11.0), cx + sw, hdr_mid + geo.s(11.0), geo.s(5.0), SEM_AMBER, 0.14, true);
            c.round_outline(cx, hdr_mid - geo.s(11.0), cx + sw, hdr_mid + geo.s(11.0), geo.s(5.0), line_t, SEM_AMBER, 0.38);
            c.text_center(cx + sw * 0.5, hdr_mid, sh, badge_font, SEM_AMBER_TXT);
        }
    }

    // 3. Zone 1 — Left Vertical Sidebar (`312 px`, 3 clean groups).
    c.round_rect(geo.x(SIDEBAR_X0), geo.y(BODY_TOP), geo.x(SIDEBAR_X1), geo.y(BODY_BOTTOM), card_r, SURFACE_PANEL, a_panel, true);
    c.round_outline(geo.x(SIDEBAR_X0), geo.y(BODY_TOP), geo.x(SIDEBAR_X1), geo.y(BODY_BOTTOM), card_r, line_t, WHITE, BORDER_HAIRLINE_A);

    let tab_font_active: Font = (FontFamily::Ui, geo.px_capped(17.5, 1.12), 600);
    let tab_font_idle: Font = (FontFamily::Ui, geo.px_capped(17.5, 1.12), 500);
    let count_font: Font = (FontFamily::Mono, geo.px_capped(12.5, 1.08), 500);

    let mut sy = BODY_TOP + 18.0;
    let mut last_group: Option<SidebarGroup> = None;
    for (i, tab_info) in v.tabs.iter().enumerate() {
        if last_group != Some(tab_info.group) {
            if last_group.is_some() {
                sy += 12.0;
                c.rect(
                    geo.x(SIDEBAR_X0 + 18.0),
                    geo.y(sy),
                    geo.x(SIDEBAR_X1 - 18.0),
                    geo.y(sy) + line_t,
                    WHITE,
                    BORDER_HAIRLINE_A,
                    true,
                );
                sy += 15.0;
            }
            let glabel = upper(t(tab_info.group.label_key()), v.chinese);
            let gx = geo.x(SIDEBAR_X0 + 20.0);
            let gy = geo.y(sy + 12.0);
            c.text(gx, gy, &glabel, micro_font, TEXT_MUTED);
            if tab_info.group == SidebarGroup::Experimental {
                let gw = c.width(&glabel, micro_font);
                c.triangle_up(gx + gw + geo.s(11.0), gy, geo.s(9.0), SEM_AMBER_TXT);
            }
            sy += 28.0;
            last_group = Some(tab_info.group);
        }

        let item_h = 48.0;
        let active = i == v.tab;
        let hovered = !active && v.hover == Some(HoverTarget::Sidebar(i));
        let ix0 = geo.x(SIDEBAR_X0 + 12.0);
        let ix1 = geo.x(SIDEBAR_X1 - 12.0);
        let iy0 = geo.y(sy);
        let iy1 = geo.y(sy + item_h - 4.0);
        let imid = (iy0 + iy1) * 0.5;

        if active {
            c.round_rect(ix0, iy0, ix1, iy1, geo.s(8.0), theme.focus_fill, 0.96, true);
            c.round_outline(ix0, iy0, ix1, iy1, geo.s(8.0), line_t, theme.focus_border, theme.focus_border_a);
            c.round_rect(ix0 + geo.s(1.0), iy0 + geo.s(8.0), ix0 + geo.s(4.0), iy1 - geo.s(8.0), geo.s(1.5), theme.accent_solid, 1.0, true);
        } else if hovered {
            // Subtle hover fill only — NO bright outline!
            c.round_rect(ix0, iy0, ix1, iy1, geo.s(8.0), SURFACE_ELEVATED, a_elev, true);
        }

        let count_reserve = if tab_info.modified > 0 { geo.s(40.0) } else { geo.s(12.0) };
        let tf = if active { tab_font_active } else { tab_font_idle };
        let name_room = (ix1 - ix0) - geo.s(20.0) - count_reserve;
        let fitted = c.fitted(&tab_info.name, tf, name_room);
        c.text(
            ix0 + geo.s(16.0),
            imid,
            &fitted,
            tf,
            if active { TEXT_PRIMARY } else if hovered { TEXT_PRIMARY } else { TEXT_SECONDARY },
        );

        // Quiet right-aligned modified count (`· 4`, hidden when 0).
        if tab_info.modified > 0 {
            let count_txt = format!("· {}", tab_info.modified);
            c.text_right(
                ix1 - geo.s(12.0),
                imid,
                &count_txt,
                count_font,
                if active { theme.accent_text } else { TEXT_MUTED },
            );
        }

        sy += item_h;
    }

    // 4. Zone 2 — Center Settings List (`976 px`).
    c.round_rect(geo.x(LIST_CARD_X0), geo.y(BODY_TOP), geo.x(LIST_CARD_X1), geo.y(BODY_BOTTOM), card_r, SURFACE_PANEL, a_panel, true);
    c.round_outline(geo.x(LIST_CARD_X0), geo.y(BODY_TOP), geo.x(LIST_CARD_X1), geo.y(BODY_BOTTOM), card_r, line_t, WHITE, BORDER_HAIRLINE_A);

    let list_hdr_mid = geo.y(BODY_TOP + CENTER_HDR_H * 0.5);
    let active_tab = v.tabs.get(v.tab);
    let cat_title = active_tab.map_or("", |ti| ti.name.as_str());
    let cat_font: Font = (FontFamily::Ui, geo.px_capped(21.0, 1.12), 700);
    c.text(geo.x(LIST_CARD_X0 + 22.0), list_hdr_mid, cat_title, cat_font, TEXT_PRIMARY);

    // Inline amber `▲ Experimental` badge for tabs 7–10.
    if active_tab.is_some_and(|ti| ti.untested) {
        let bx0 = geo.x(LIST_CARD_X0 + 22.0) + c.width(cat_title, cat_font) + geo.s(12.0);
        let bw = c.width(&v.words.experimental, badge_font) + geo.s(26.0);
        let bh = geo.s(24.0);
        c.round_rect(bx0, list_hdr_mid - bh * 0.5, bx0 + bw, list_hdr_mid + bh * 0.5, bh * 0.5, SEM_AMBER, 0.11, true);
        c.round_outline(bx0, list_hdr_mid - bh * 0.5, bx0 + bw, list_hdr_mid + bh * 0.5, bh * 0.5, line_t, SEM_AMBER, 0.35);
        c.triangle_up(bx0 + geo.s(11.0), list_hdr_mid, geo.s(8.0), SEM_AMBER_TXT);
        c.text(bx0 + geo.s(20.0), list_hdr_mid, &v.words.experimental, badge_font, SEM_AMBER_TXT);
    }

    // `[All | Modified (N)]` filter pill in center header.
    let (all_rect, mod_rect) = filter_pill_rects();
    let pill_y0 = geo.y(all_rect.y0);
    let pill_y1 = geo.y(all_rect.y1);
    let pill_x0 = geo.x(all_rect.x0);
    let pill_x1 = geo.x(mod_rect.x1);
    c.round_rect(pill_x0, pill_y0, pill_x1, pill_y1, geo.s(7.0), SURFACE_BASE, 0.94, true);
    c.round_outline(pill_x0, pill_y0, pill_x1, pill_y1, geo.s(7.0), line_t, WHITE, BORDER_CONTROL_A);
    let mod_lbl = format!("{} ({})", v.words.filter_modified, v.tab_modified);
    let flt_font: Font = (FontFamily::Ui, geo.px_capped(12.5, 1.08), 600);
    if !v.filter_modified {
        c.round_rect(geo.x(all_rect.x0 + 2.0), pill_y0 + geo.s(2.0), geo.x(all_rect.x1), pill_y1 - geo.s(2.0), geo.s(5.0), SURFACE_ELEVATED, 1.0, true);
    } else {
        c.round_rect(geo.x(mod_rect.x0), pill_y0 + geo.s(2.0), geo.x(mod_rect.x1 - 2.0), pill_y1 - geo.s(2.0), geo.s(5.0), theme.accent_solid, 0.85, true);
    }
    c.text_center((geo.x(all_rect.x0) + geo.x(all_rect.x1)) * 0.5, list_hdr_mid, &v.words.filter_all, flt_font, if !v.filter_modified { TEXT_PRIMARY } else { TEXT_MUTED });
    c.text_center((geo.x(mod_rect.x0) + geo.x(mod_rect.x1)) * 0.5, list_hdr_mid, &mod_lbl, flt_font, if v.filter_modified { WHITE } else { TEXT_MUTED });

    c.rect(
        geo.x(LIST_CARD_X0 + 18.0),
        geo.y(BODY_TOP + CENTER_HDR_H),
        geo.x(LIST_CARD_X1 - 18.0),
        geo.y(BODY_TOP + CENTER_HDR_H) + line_t,
        WHITE,
        BORDER_HAIRLINE_A,
        true,
    );

    let ys = &v.layout.bounds;
    let scroll = v.layout.scroll;
    let content_end = ys.last().map_or(LIST_TOP, |&(_, end)| end);
    let row_x0 = geo.x(LIST_CARD_X0 + 16.0);
    let row_x1 = geo.x(LIST_CARD_X1 - 22.0);
    let heading_font: Font = (FontFamily::Mono, geo.px_capped(11.5, 1.08), 700);
    let label_font: Font = (FontFamily::Ui, geo.px_capped(18.0, 1.2), 500);
    let label_font_picked: Font = (FontFamily::Ui, geo.px_capped(18.0, 1.2), 600);
    let yes_no = (v.words.on.as_str(), v.words.off.as_str());

    if v.lines.is_empty() {
        let em_y = geo.y(LIST_TOP + 120.0);
        let cx = geo.x((LIST_CARD_X0 + LIST_CARD_X1) * 0.5);
        c.text_center(cx, em_y, &v.words.filter_empty, label_font, TEXT_SECONDARY);
        c.text_center(cx, em_y + geo.s(30.0), &v.words.filter_empty_hint, badge_font, TEXT_MUTED);
    }

    let mut counter = (0usize, 0usize);
    for (i, (line, &(y0, y1))) in v.lines.iter().zip(ys).enumerate() {
        let mut row_idx = 0usize;
        if matches!(line, Line::Row { .. }) {
            row_idx = counter.1;
            counter.1 += 1;
            if i == v.picked {
                counter.0 = counter.1;
            }
        }
        let (y0, y1) = (y0 - scroll, y1 - scroll);
        if y0 < LIST_TOP - 0.5 || y1 > LIST_BOTTOM + 0.5 {
            continue;
        }
        if matches!(line, Line::Heading(_))
            && ys.get(i + 1).is_some_and(|&(_, next)| next - scroll > LIST_BOTTOM + 0.5)
        {
            continue;
        }
        let mid = geo.y((y0 + y1) * 0.5);
        match line {
            Line::Heading(title) => {
                c.text(row_x0 + geo.s(8.0), geo.y(y0 + 20.0), title, heading_font, TEXT_MUTED);
                let hw = c.width(title, heading_font);
                let rule_x0 = (row_x0 + hw + geo.s(20.0)).min(row_x1);
                if rule_x0 + geo.s(20.0) < row_x1 {
                    c.rect(rule_x0, geo.y(y0 + 20.0), row_x1, geo.y(y0 + 20.0) + line_t, WHITE, BORDER_HAIRLINE_A, true);
                }
            }
            Line::Row { label, value, values, control, dim, pending, modified, tag } => {
                let picked = i == v.picked;
                let hovered = !picked && v.hover == Some(HoverTarget::Row(row_idx));
                let ry0 = geo.y(y0);
                let ry1 = geo.y(y1);

                if picked {
                    c.round_rect(row_x0, ry0 + geo.s(2.0), row_x1, ry1 - geo.s(2.0), geo.s(8.0), theme.focus_fill, 0.96, true);
                    c.round_outline(row_x0, ry0 + geo.s(2.0), row_x1, ry1 - geo.s(2.0), geo.s(8.0), line_t, theme.focus_border, theme.focus_border_a);
                    c.round_rect(row_x0 + geo.s(1.0), ry0 + geo.s(9.0), row_x0 + geo.s(4.0), ry1 - geo.s(9.0), geo.s(1.5), theme.accent_solid, 1.0, true);
                } else if hovered {
                    // Subtle hover fill only — NO bright outline!
                    c.round_rect(row_x0, ry0 + geo.s(2.0), row_x1, ry1 - geo.s(2.0), geo.s(8.0), SURFACE_ELEVATED, a_elev, true);
                } else {
                    // Flat panel row separated by subtle 1 px hairline.
                    c.rect(row_x0 + geo.s(8.0), ry1 - line_t, row_x1 - geo.s(8.0), ry1, WHITE, BORDER_HAIRLINE_A, true);
                }

                // Modified / pending status dot.
                if *pending {
                    c.disc(row_x0 + geo.s(16.0), mid, geo.s(3.2), SEM_AMBER_TXT);
                } else if *modified {
                    c.disc(row_x0 + geo.s(16.0), mid, geo.s(3.0), theme.accent_text);
                }

                let lf = if picked { label_font_picked } else { label_font };
                let label_ink = if *dim {
                    TEXT_DISABLED
                } else if picked || hovered {
                    TEXT_PRIMARY
                } else {
                    TEXT_PRIMARY
                };
                let label_x = row_x0 + geo.s(28.0);
                let label_max = geo.s(420.0);
                let fitted_label = c.fitted(label, lf, label_max);
                c.text(label_x, mid, &fitted_label, lf, label_ink);
                let mut label_end = label_x + c.width(&fitted_label, lf);

                if let Some(tg) = tag {
                    let tx0 = label_end + geo.s(10.0);
                    let tw = c.width(tg, badge_font) + geo.s(12.0);
                    c.round_rect(tx0, mid - geo.s(10.0), tx0 + tw, mid + geo.s(10.0), geo.s(5.0), WHITE, 0.08, true);
                    c.text_center(tx0 + tw * 0.5, mid, tg, badge_font, TEXT_MUTED);
                    label_end = tx0 + tw;
                }

                draw_control(
                    &mut c, geo, theme, *control, value, values, mid, row_x1, label_end, picked,
                    *dim, *pending, yes_no,
                );
            }
        }
    }

    // Center row index readout ("4 / 22").
    if counter.0 > 0 {
        let cf: Font = (FontFamily::Mono, geo.px_capped(13.0, 1.08), 600);
        let text = format!("{} / {}", counter.0, counter.1);
        c.text_right(geo.x(LIST_CARD_X1 - 22.0), list_hdr_mid, &text, cf, TEXT_MUTED);
    }

    // Neutral scrollbar (`#FFFFFF @ 4% / 18%`).
    let total = content_end - LIST_TOP;
    if total > LIST_BOTTOM - LIST_TOP + 0.5 {
        let sx0 = geo.x(LIST_CARD_X1 - 11.0);
        let sx1 = geo.x(LIST_CARD_X1 - 6.0);
        c.round_rect(sx0, geo.y(LIST_TOP), sx1, geo.y(LIST_BOTTOM), geo.s(2.5), WHITE, SCROLL_TRACK_A, true);
        let shown = (LIST_BOTTOM - LIST_TOP) / total;
        let t0 = LIST_TOP + (LIST_BOTTOM - LIST_TOP) * (scroll / total);
        let t1 = (t0 + (LIST_BOTTOM - LIST_TOP) * shown).min(LIST_BOTTOM);
        c.round_rect(sx0, geo.y(t0), sx1, geo.y(t1), geo.s(2.5), WHITE, SCROLL_THUMB_A, true);
    }

    // 5. Zone 3 — Right Inspector Panel (`552 px`).
    c.round_rect(geo.x(INSPECTOR_X0), geo.y(BODY_TOP), geo.x(INSPECTOR_X1), geo.y(BODY_BOTTOM), card_r, SURFACE_PANEL, a_panel, true);
    c.round_outline(geo.x(INSPECTOR_X0), geo.y(BODY_TOP), geo.x(INSPECTOR_X1), geo.y(BODY_BOTTOM), card_r, line_t, WHITE, BORDER_HAIRLINE_A);

    let ix0 = geo.x(INSPECTOR_X0 + 24.0);
    let ix1 = geo.x(INSPECTOR_X1 - 24.0);
    let iroom = ix1 - ix0;
    let mut iy = geo.y(BODY_TOP + 30.0) - geo.s(v.inspector_scroll);

    let insp_title_font: Font = (FontFamily::Ui, geo.px_capped(22.0, 1.15), 700);
    for line in c.wrap(&v.help_title, insp_title_font, iroom).into_iter().take(2) {
        c.text(ix0, iy, &line, insp_title_font, TEXT_PRIMARY);
        iy += geo.s(29.0);
    }

    // Single-source Apply Timing pill + optional Xbox badge.
    if !v.effect.label.is_empty() && v.effect.tone != EffectTone::None {
        iy += geo.s(6.0);
        let (bg, bg_a, brd, brd_a, txt_c) = effect_style(v.effect.tone);
        let eff_font: Font = (FontFamily::Mono, geo.px_capped(12.0, 1.08), 600);
        let ew = c.width(&v.effect.label, eff_font);
        let pad_left = geo.s(26.0);
        let pill_h = geo.s(26.0);
        let px1 = (ix0 + ew + pad_left + geo.s(12.0)).min(ix1);
        c.round_rect(ix0, iy - pill_h * 0.5, px1, iy + pill_h * 0.5, pill_h * 0.5, bg, bg_a, true);
        c.round_outline(ix0, iy - pill_h * 0.5, px1, iy + pill_h * 0.5, pill_h * 0.5, line_t, brd, brd_a);
        match v.effect.tone {
            EffectTone::Now => c.disc(ix0 + geo.s(13.0), iy, geo.s(3.4), txt_c),
            EffectTone::Reset | EffectTone::Later => c.refresh_icon(ix0 + geo.s(13.5), iy, geo.s(4.6), txt_c),
            EffectTone::Locked => c.padlock(ix0 + geo.s(13.5), iy, geo.k * 0.85, txt_c),
            EffectTone::None => {}
        }
        c.text(ix0 + pad_left, iy, &v.effect.label, eff_font, txt_c);

        if let Some(xb) = &v.xbox_badge {
            let xtxt = format!("Xbox: {xb}");
            let xw = c.width(&xtxt, eff_font) + geo.s(18.0);
            let xx0 = px1 + geo.s(8.0);
            if xx0 + xw <= ix1 {
                c.round_rect(xx0, iy - pill_h * 0.5, xx0 + xw, iy + pill_h * 0.5, pill_h * 0.5, SURFACE_ELEVATED, 0.95, true);
                c.round_outline(xx0, iy - pill_h * 0.5, xx0 + xw, iy + pill_h * 0.5, pill_h * 0.5, line_t, WHITE, BORDER_CONTROL_A);
                c.text_center(xx0 + xw * 0.5, iy, &xtxt, eff_font, TEXT_SECONDARY);
            }
        }
        iy += geo.s(28.0);
    }

    c.rect(ix0, iy, ix1, iy + line_t, WHITE, BORDER_HAIRLINE_A, true);
    iy += geo.s(16.0);

    // 58 px 4-pip Impact Card (omitted on Controls / HUD & Stats / actions).
    if let Some(impact) = v.impact {
        iy = draw_impact_card(&mut c, geo, theme, impact, ix0, ix1, iy);
    }

    // Compact State Diff Well (single clean line when at Default; wraps cleanly when long).
    if let Some(diff) = &v.diff {
        let mono_val: Font = (FontFamily::Mono, geo.px_capped(14.5, 1.12), 600);
        if let Some(single) = &diff.single_line {
            let wrapped = c.wrap(single, mono_val, iroom - geo.s(28.0));
            let shown_lines: Vec<String> = wrapped.into_iter().take(2).collect();
            let bh = geo.s(26.0 + shown_lines.len() as f32 * 20.0);
            c.round_rect(ix0, iy, ix1, iy + bh, geo.s(8.0), SURFACE_BASE, 0.92, true);
            c.round_outline(ix0, iy, ix1, iy + bh, geo.s(8.0), line_t, WHITE, BORDER_HAIRLINE_A);
            let mut ty = iy + geo.s(23.0);
            for line in shown_lines {
                c.text(ix0 + geo.s(14.0), ty, &line, mono_val, TEXT_SECONDARY);
                ty += geo.s(20.0);
            }
            iy += bh + geo.s(16.0);
        } else {
            let col_w = (iroom - geo.s(46.0)) * 0.5;
            let left_lines: Vec<String> =
                c.wrap(&diff.left_value, mono_val, col_w).into_iter().take(2).collect();
            let right_lines: Vec<String> =
                c.wrap(&diff.right_value, mono_val, col_w).into_iter().take(2).collect();
            let n_lines = left_lines.len().max(right_lines.len()).max(1);
            let bh = geo.s(42.0 + n_lines as f32 * 20.0);
            c.round_rect(ix0, iy, ix1, iy + bh, geo.s(8.0), SURFACE_BASE, 0.92, true);
            c.round_outline(ix0, iy, ix1, iy + bh, geo.s(8.0), line_t, WHITE, BORDER_HAIRLINE_A);

            c.text(ix0 + geo.s(14.0), iy + geo.s(19.0), &diff.left_label, micro_font, TEXT_MUTED);
            let mut ly = iy + geo.s(41.0);
            for line in left_lines {
                c.text(ix0 + geo.s(14.0), ly, &line, mono_val, TEXT_SECONDARY);
                ly += geo.s(20.0);
            }

            let arrow_x = (ix0 + ix1) * 0.5;
            c.text_center(arrow_x, iy + bh * 0.5, "→", mono_val, if diff.pending_restart { SEM_AMBER_TXT } else { TEXT_MUTED });

            let rx0 = arrow_x + geo.s(18.0);
            c.text(rx0, iy + geo.s(19.0), &diff.right_label, micro_font, if diff.pending_restart { SEM_AMBER_TXT } else { TEXT_MUTED });
            let mut ry = iy + geo.s(41.0);
            for line in right_lines {
                c.text(rx0, ry, &line, mono_val, if diff.pending_restart { SEM_AMBER_TXT } else if diff.modified { theme.accent_text } else { TEXT_PRIMARY });
                ry += geo.s(20.0);
            }
            iy += bh + geo.s(16.0);
        }
    }

    // Plain-English description.
    let help_font: Font = (FontFamily::Ui, geo.px_capped(16.5, 1.14), 400);
    let help_strong: Font = (FontFamily::Ui, geo.px_capped(16.5, 1.14), 600);
    for line in c.wrap(&v.help_text, help_font, iroom) {
        if iy + geo.s(20.0) > geo.y(BODY_BOTTOM - 22.0) {
            break;
        }
        c.text(ix0, iy + geo.s(8.0), &line, help_font, TEXT_SECONDARY);
        iy += geo.s(25.0);
    }

    // Contextual amber/red guardrail callout box (`3 px` left accent bar).
    if let Some(gr) = &v.guardrail {
        iy += geo.s(12.0);
        let gr_body_f: Font = (FontFamily::Ui, geo.px_capped(14.0, 1.10), 400);
        let gr_title_f: Font = (FontFamily::Ui, geo.px_capped(14.0, 1.10), 700);
        let wrapped = c.wrap(&gr.body, gr_body_f, iroom - geo.s(32.0));
        let box_h = geo.s(38.0 + wrapped.len() as f32 * 20.0);
        if iy + box_h <= geo.y(BODY_BOTTOM - 20.0) {
            let (base_rgb, fill_a, brd_a, title_rgb) = if gr.danger {
                (SEM_RED, 0.14, 0.38, SEM_RED_TXT)
            } else {
                (SEM_AMBER, 0.11, 0.35, SEM_AMBER_TXT)
            };
            c.round_rect(ix0, iy, ix1, iy + box_h, geo.s(8.0), base_rgb, fill_a, true);
            c.round_outline(ix0, iy, ix1, iy + box_h, geo.s(8.0), line_t, base_rgb, brd_a);
            c.round_rect(ix0, iy, ix0 + geo.s(3.0), iy + box_h, geo.s(1.5), base_rgb, 1.0, true);
            c.triangle_up(ix0 + geo.s(18.0), iy + geo.s(18.0), geo.s(10.0), title_rgb);
            c.text(ix0 + geo.s(29.0), iy + geo.s(18.0), &gr.title, gr_title_f, title_rgb);
            let mut by = iy + geo.s(40.0);
            for line in wrapped {
                c.text(ix0 + geo.s(14.0), by, &line, gr_body_f, TEXT_PRIMARY);
                by += geo.s(20.0);
            }
            iy += box_h + geo.s(14.0);
        }
    }

    // Concise live status lines (no duplicate yellow apply-timing text!).
    if !v.status_lines.is_empty() {
        iy += geo.s(8.0);
        let st_font: Font = (FontFamily::Ui, geo.px_capped(14.0, 1.10), 400);
        for st in &v.status_lines {
            for line in c.wrap(st, st_font, iroom) {
                if iy + geo.s(18.0) > geo.y(BODY_BOTTOM - 18.0) {
                    break;
                }
                c.text(ix0, iy + geo.s(8.0), &line, st_font, TEXT_MUTED);
                iy += geo.s(21.0);
            }
        }
    }

    // Bottom option guide.
    if v.choosing.is_none() && v.options.len() > 1 && iy + geo.s(64.0) < geo.y(BODY_BOTTOM) {
        iy += geo.s(14.0);
        c.text(ix0, iy, &upper(&v.words.options, v.chinese), micro_font, TEXT_MUTED);
        iy += geo.s(22.0);
        let opt_font: Font = (FontFamily::Ui, geo.px_capped(14.5, 1.10), 400);
        let opt_strong: Font = (FontFamily::Ui, geo.px_capped(14.5, 1.10), 600);
        for (opt_text, is_cur) in &v.options {
            if iy + geo.s(18.0) > geo.y(BODY_BOTTOM - 14.0) {
                break;
            }
            if *is_cur {
                c.disc(ix0 + geo.s(6.0), iy, geo.s(3.0), theme.accent_text);
            }
            let fitted = c.fitted(opt_text, opt_font, iroom - geo.s(20.0));
            c.text(
                ix0 + geo.s(16.0),
                iy,
                &fitted,
                if *is_cur { opt_strong } else { opt_font },
                if *is_cur { TEXT_PRIMARY } else { TEXT_MUTED },
            );
            iy += geo.s(23.0);
        }
    }

    // 6. Bottom Footer Legend (`52 px`, left status + right priority-collapsed hints).
    c.rect(0.0, geo.y(FOOTER_Y0), w as f32, h as f32, SURFACE_BASE, a_chrome, true);
    c.rect(0.0, geo.y(FOOTER_Y0), w as f32, geo.y(FOOTER_Y0) + line_t, WHITE, BORDER_HAIRLINE_A, true);

    let foot_mid = geo.y(FOOTER_Y0 + 26.0);
    let foot_font: Font = (FontFamily::Ui, geo.px_capped(13.5, 1.08), 500);
    let mut left_end = geo.x(SIDEBAR_X0);

    if let Some((note, is_warn)) = &v.foot_note {
        let col = if *is_warn { SEM_AMBER_TXT } else { SEM_GREEN_TXT };
        c.disc(left_end + geo.s(5.0), foot_mid, geo.s(3.5), col);
        let fitted = c.fitted(note, foot_font, geo.s(620.0));
        c.text(left_end + geo.s(16.0), foot_mid, &fitted, foot_font, col);
        left_end += geo.s(16.0) + c.width(&fitted, foot_font);
    } else {
        let status = if v.modified_total > 0 {
            format!("{} modified · Saved automatically", v.modified_total)
        } else {
            "Saved automatically".to_owned()
        };
        let dot_col = if v.modified_total > 0 { theme.accent_text } else { SEM_GREEN_TXT };
        c.disc(left_end + geo.s(5.0), foot_mid, geo.s(3.5), dot_col);
        c.text(left_end + geo.s(16.0), foot_mid, &status, foot_font, TEXT_SECONDARY);
        left_end += geo.s(16.0) + c.width(&status, foot_font);

        if v.pending_count > 0 {
            let px0 = left_end + geo.s(14.0);
            let ptxt = format!("{} need restart", v.pending_count);
            let pw = c.width(&ptxt, badge_font) + geo.s(34.0);
            let ph = geo.s(24.0);
            c.round_rect(px0, foot_mid - ph * 0.5, px0 + pw, foot_mid + ph * 0.5, ph * 0.5, SEM_AMBER, 0.14, true);
            c.round_outline(px0, foot_mid - ph * 0.5, px0 + pw, foot_mid + ph * 0.5, ph * 0.5, line_t, SEM_AMBER, 0.38);
            c.refresh_icon(px0 + geo.s(13.0), foot_mid, geo.s(4.6), SEM_AMBER_TXT);
            c.text(px0 + geo.s(24.0), foot_mid, &ptxt, badge_font, SEM_AMBER_TXT);
            left_end = px0 + pw;
        }
    }

    // Priority-ordered contextual hints (highest priority kept when width tightens).
    let hints: Vec<(&str, &str)> = if v.capturing_rebind {
        vec![("ESC", "Cancel rebind"), ("DEL", "Unbind")]
    } else if v.choosing.is_some() {
        if v.pad {
            vec![("A", "Apply"), ("D-PAD", "Move"), ("B", "Cancel")]
        } else {
            vec![("ENTER", "Apply"), ("↑/↓", "Move"), ("ESC", "Cancel")]
        }
    } else if v.pad {
        vec![
            ("A", v.active_row_action),
            ("B", "Close"),
            ("D-PAD", "Adjust"),
            ("X", "Reset"),
            ("Y", "Reset Tab"),
            ("LB/RB", "Category"),
        ]
    } else {
        vec![
            ("ENTER", v.active_row_action),
            ("F10", "Close"),
            ("←/→", "Adjust"),
            ("BKSP", "Reset"),
            ("R", "Reset Tab"),
            ("F", "Filter"),
            ("Q/E", "Category"),
        ]
    };

    let avail_right = geo.x(INSPECTOR_X1) - left_end - geo.s(24.0);
    let mut kept = Vec::new();
    let mut used_w = 0.0f32;
    let gap = geo.s(14.0);
    for &(k, l) in &hints {
        let hw = footer_hint_width(&mut c, geo, k, l) + if kept.is_empty() { 0.0 } else { gap };
        if used_w + hw <= avail_right {
            used_w += hw;
            kept.push((k, l));
        } else {
            break;
        }
    }
    let mut right = geo.x(INSPECTOR_X1);
    for (keycap, label) in kept.into_iter().rev() {
        right = draw_footer_hint(&mut c, geo, right, foot_mid, keycap, label);
        right -= gap;
    }

    // 7. Centered `460 px` Choice Picker Modal (`draw_modal_shell`).
    if let Some(cursor) = v.choosing
        && let Some(geom) = choice_modal_geom(v.options.len(), cursor)
    {
        draw_modal_shell(&mut c, geo, w, h, geom.modal, WHITE, 0.16);
        let mx0 = geo.x(geom.modal.x0 + 18.0);
        let mx1 = geo.x(geom.modal.x1 - 18.0);
        let modal_y0 = geo.y(geom.modal.y0);
        let modal_y1 = geo.y(geom.modal.y1);
        let title_fit = c.fitted(&v.help_title, help_strong, mx1 - mx0 - geo.s(64.0));
        c.text(mx0, modal_y0 + geo.s(28.0), &title_fit, help_strong, TEXT_PRIMARY);
        c.text_right(mx1, modal_y0 + geo.s(28.0), &format!("{} / {}", cursor + 1, v.options.len()), micro_font, TEXT_MUTED);
        c.rect(mx0, modal_y0 + geo.s(50.0), mx1, modal_y0 + geo.s(50.0) + line_t, WHITE, BORDER_HAIRLINE_A, true);

        for ((idx, rect), (opt_text, is_cur)) in
            geom.rows.iter().zip(v.options[geom.start..geom.end].iter())
        {
            let is_pick = *idx == cursor;
            let is_hover = !is_pick && v.hover == Some(HoverTarget::Choice(*idx));
            let ry0 = geo.y(rect.y0);
            let ry1 = geo.y(rect.y1);
            let rmid = (ry0 + ry1) * 0.5;
            if is_pick {
                c.round_rect(mx0, ry0, mx1, ry1, geo.s(7.0), theme.focus_fill, 1.0, true);
                c.round_outline(mx0, ry0, mx1, ry1, geo.s(7.0), line_t, theme.focus_border, theme.focus_border_a);
                c.round_rect(mx0 + geo.s(1.0), ry0 + geo.s(6.0), mx0 + geo.s(4.0), ry1 - geo.s(6.0), geo.s(1.5), theme.accent_solid, 1.0, true);
            } else if is_hover {
                c.round_rect(mx0, ry0, mx1, ry1, geo.s(7.0), SURFACE_HOVER_CTRL, 0.90, true);
            }
            if *is_cur {
                c.disc(mx1 - geo.s(14.0), rmid, geo.s(3.5), theme.accent_text);
            }
            let f = if is_pick || *is_cur { help_strong } else { help_font };
            let fitted = c.fitted(opt_text, f, mx1 - mx0 - geo.s(44.0));
            c.text(mx0 + geo.s(16.0), rmid, &fitted, f, if is_pick || is_hover || *is_cur { TEXT_PRIMARY } else { TEXT_SECONDARY });
        }

        let picker_foot = if v.pad { "D-PAD Move · A Apply · B Cancel" } else { "↑/↓ Move · Enter Apply · Esc Cancel" };
        c.text_center((mx0 + mx1) * 0.5, modal_y1 - geo.s(22.0), picker_foot, micro_font, TEXT_MUTED);
    }

    // 8. Centered `460 px` Reset Tab Confirmation Modal (`draw_modal_shell`).
    if v.ask_reset {
        let (modal, yes_rect, no_rect) = reset_modal_geom();
        draw_modal_shell(&mut c, geo, w, h, modal, SEM_AMBER, 0.48);
        let dx0 = geo.x(modal.x0 + 24.0);
        let dx1 = geo.x(modal.x1 - 24.0);
        let title_f: Font = (FontFamily::Ui, geo.px_capped(22.0, 1.12), 700);
        let mut ty = geo.y(modal.y0 + 38.0);
        for line in c.wrap(&v.words.reset_title, title_f, dx1 - dx0) {
            c.text(dx0, ty, &line, title_f, TEXT_PRIMARY);
            ty += geo.s(30.0);
        }
        c.rect(dx0, ty + geo.s(4.0), dx1, ty + geo.s(4.0) + line_t, WHITE, BORDER_HAIRLINE_A, true);
        ty += geo.s(26.0);
        for line in c.wrap(&v.words.reset_text, help_font, dx1 - dx0) {
            c.text(dx0, ty, &line, help_font, TEXT_SECONDARY);
            ty += geo.s(25.0);
        }
        for (rect, lbl, is_yes, hov) in [
            (yes_rect, &v.words.yes, true, v.hover == Some(HoverTarget::ModalYes)),
            (no_rect, &v.words.no, false, v.hover == Some(HoverTarget::ModalNo)),
        ] {
            let bx0 = geo.x(rect.x0);
            let by0 = geo.y(rect.y0);
            let bx1 = geo.x(rect.x1);
            let by1 = geo.y(rect.y1);
            let fill = if is_yes { SEM_AMBER } else { SURFACE_HOVER_CTRL };
            let fa = if is_yes { if hov { 0.28 } else { 0.18 } } else if hov { 1.0 } else { 0.85 };
            let brd = if is_yes { SEM_AMBER } else { WHITE };
            let ba = if is_yes { 0.55 } else { BORDER_CONTROL_A };
            c.round_rect(bx0, by0, bx1, by1, geo.s(7.0), fill, fa, true);
            c.round_outline(bx0, by0, bx1, by1, geo.s(7.0), line_t, brd, ba);
            c.text_center((bx0 + bx1) * 0.5, (by0 + by1) * 0.5, lbl, help_strong, if is_yes { SEM_AMBER_TXT } else { TEXT_PRIMARY });
        }
    }

    Some((w, h, c.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Opt, SETTINGS, file};
    use larp_game::settings::UNUSED_BY_TITLE_KEYS;

    fn fresh_state() -> State {
        State {
            path: std::env::temp_dir()
                .join("larp-hle-look-test-nowrite")
                .join("settings.ini"),
            file: file::File::parse(""),
            opts: SETTINGS
                .iter()
                .map(|def| Opt {
                    def,
                    wanted: None,
                    running: None,
                    queued: None,
                    title: None,
                    env: None,
                })
                .collect(),
            menu: Default::default(),
            manager: None,
            live: false,
            applied: false,
        }
    }

    #[test]
    fn broken_settings_switch_preserves_saved_values_and_other_keys() {
        let mut s = fresh_state();
        s.file = file::File::parse("tree_quality = ultra\ncustom_key = keep ; comment\n");
        let index = s.opts.iter().position(|o| o.def.key == "unlock_broken_settings").unwrap();
        let all = tabs(&s);
        let (tab, row) = all.iter().enumerate().find_map(|(tab, t)| {
            rows(t).iter().position(|item| matches!(item, Item::Opt(i) if *i == index))
                .map(|row| (tab, row))
        }).unwrap();
        s.menu.look.tab = tab;
        s.menu.look.row.resize(all.len(), 0);
        s.menu.look.row[tab] = row;
        for enabled in [true, false] {
            act_on(&mut s, CONFIRM);
            assert_eq!(crate::settings::unlocked(&s.opts), enabled);
            let saved = s.file.text();
            assert!(saved.contains(&format!("unlock_broken_settings = {enabled}")));
            assert!(saved.contains("tree_quality = ultra\ncustom_key = keep ; comment"));
        }
    }

    #[test]
    fn fresh_install_defaults_to_modern_sidebar_menu() {
        let state = fresh_state();
        assert!(!menu::classic(&state), "fresh state must default to modern sidebar F10 menu");
    }

    #[test]
    fn untested_tabs() {
        assert_eq!(untested_tab("shadow_soft_shadows"), 1);
        assert_eq!(untested_tab("rt_local_shadows"), 1);
        assert_eq!(untested_tab("water_quality"), 3);
        assert_eq!(untested_tab("texture_distance_hd_models"), 2);
        assert_eq!(untested_tab("object_detail_distance"), 2);
        assert_eq!(untested_tab("lighting_quality"), 0);
    }

    #[test]
    fn the_display_tab_has_the_hdr_and_screen_effect_rows_and_each_is_an_option() {
        let display = LAYOUT.iter().find(|(tab, _)| *tab == "look.tab.display").expect("display tab");
        let section = |title: &str| display.1.iter().find(|(t, _)| *t == title).map(|(_, keys)| *keys);
        assert_eq!(section("look.section.hdr"), Some(&["hdr", "hdr_paper_white", "hdr_peak_nits"][..]));
        assert_eq!(section("look.section.effects"), Some(&["vignette", "film_grain", "lens_flares"][..]));
        for key in [
            "hdr",
            "hdr_paper_white",
            "hdr_peak_nits",
            "vignette",
            "film_grain",
            "lens_flares",
            "motion_blur",
        ] {
            assert!(larp_game::settings::SETTINGS.iter().any(|s| s.key == key), "{key} is no option");
            assert!(
                LAYOUT.iter().flat_map(|(_, sections)| sections.iter()).any(|(_, keys)| keys.contains(&key)),
                "{key} has no row"
            );
        }
    }

    #[test]
    fn the_display_tab_has_the_weather_fix_row_and_it_is_an_option() {
        let display = LAYOUT.iter().find(|(tab, _)| *tab == "look.tab.display").expect("display tab");
        let section = display.1.iter().find(|(title, _)| *title == "look.section.weather").map(|(_, keys)| *keys);
        assert_eq!(section, Some(&["weather_fix"][..]));
        assert!(larp_game::settings::SETTINGS.iter().any(|s| s.key == "weather_fix"), "weather_fix is no option");
        for key in ["look.section.weather", "setting.weather_fix.label", "setting.weather_fix.about"] {
            assert_ne!(larp_core::i18n::text(key), key, "{key} has no text");
        }
    }

    #[test]
    fn controls_tab_includes_keyboard_driving_and_live_keybinds() {
        let s = fresh_state();
        let all = tabs(&s);
        let controls = all.iter().find(|t| t.name == "look.tab.controls").expect("controls tab");
        let items = rows(controls);
        assert!(items.contains(&Item::KeyboardDriving));
        assert!(items.contains(&Item::Keybind(0)));
        assert!(items.contains(&Item::ResetKeybinds));
    }

    #[test]
    fn sidebar_tabs_are_grouped_and_quality_preset_not_duplicated() {
        let s = fresh_state();
        let all = tabs(&s);
        let names: Vec<&str> = all.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "look.tab.display",
                "look.tab.upscaling",
                "look.tab.frames",
                "look.tab.controls",
                "look.tab.hud",
                "look.tab.memory",
                "look.tab.quality",
                "look.tab.shadows",
                "look.tab.textures",
                "look.tab.water",
            ]
        );
        let preset_tabs: Vec<&str> = all
            .iter()
            .filter(|t| rows(t).contains(&Item::QualityPreset))
            .map(|t| t.name)
            .collect();
        assert_eq!(preset_tabs, vec!["look.tab.display"]);
    }

    #[test]
    fn sensitivity_is_strictly_ascending_with_default_at_one() {
        let sens = super::super::extra::STARTS
            .iter()
            .find(|s| s.key == "sensitivity")
            .expect("sensitivity start");
        let nums: Vec<f32> = sens.values.iter().map(|(v, _)| v.parse().unwrap()).collect();
        assert!(nums.windows(2).all(|w| w[0] < w[1]), "expected ascending sensitivity: {nums:?}");
        assert_eq!(sens.values[default_start_index(sens)].0, "1");
    }

    #[test]
    fn no_game_default_or_env_jargon_in_f10_views() {
        let mut s = fresh_state();
        let total = tabs(&s).len();
        for tab_idx in 0..total {
            s.menu.look.tab = tab_idx;
            let row_count = rows(&tabs(&s)[tab_idx]).len();
            for row_idx in 0..row_count {
                s.menu.look.row.resize(total, 0);
                s.menu.look.row[tab_idx] = row_idx;
                let v = view(&mut s);
                assert!(!v.help_text.contains("LARP_XESS_PATH"));
                assert!(!v.help_text.contains("LARP_DITTOSR_PATH"));
                assert!(!v.help_text.contains("Game default"));
                if let Some(d) = &v.diff {
                    assert!(!d.left_value.contains("Game default"));
                    assert!(!d.right_value.contains("Game default"));
                    if let Some(sl) = &d.single_line {
                        assert!(!sl.contains("Game default"));
                    }
                }
            }
        }
    }

    #[test]
    fn unused_by_title_keys_are_hidden_from_all_f10_tabs() {
        let state = fresh_state();
        let all_tabs = tabs(&state);
        assert_eq!(all_tabs.len(), 10);
        for tab in &all_tabs {
            for item in rows(tab) {
                if let Item::Opt(o) = item {
                    let key = state.opts[o].def.key;
                    assert!(
                        !UNUSED_BY_TITLE_KEYS.contains(&key),
                        "dead key {key} leaked into F10 tab {}",
                        tab.name
                    );
                }
            }
        }
    }

    #[test]
    fn sidebar_navigation_uses_page_keys_and_left_right_steps_values() {
        let mut state = fresh_state();
        let total_tabs = tabs(&state).len();
        assert_eq!(state.menu.look.tab, 0);

        act_on(&mut state, PREV_PAGE);
        assert_eq!(state.menu.look.tab, total_tabs - 1);
        act_on(&mut state, NEXT_PAGE);
        assert_eq!(state.menu.look.tab, 0);

        act_on(&mut state, RIGHT);
        assert_eq!(state.menu.look.tab, 0, "RIGHT must never switch sidebar category");
        assert_eq!(super::super::extra::active_quality_preset(&state), Some(0));

        act_on(&mut state, RIGHT);
        assert_eq!(state.menu.look.tab, 0);
        assert_eq!(super::super::extra::active_quality_preset(&state), Some(1));

        act_on(&mut state, LEFT);
        assert_eq!(state.menu.look.tab, 0, "LEFT must never switch sidebar category");
        assert_eq!(super::super::extra::active_quality_preset(&state), Some(0));
    }

    #[test]
    fn filter_modified_toggle_works_and_shows_empty_state() {
        let mut state = fresh_state();
        act_on(&mut state, FILTER);
        assert!(state.menu.look.filter_modified);
        let v = view(&mut state);
        assert!(v.lines.is_empty());
        assert_eq!(v.help_title, t("look.filter.empty"));
        act_on(&mut state, FILTER);
        assert!(!state.menu.look.filter_modified);
    }

    #[test]
    fn guardrails_trigger_for_gi_stream_budget_and_upscaler() {
        let mut s = fresh_state();
        let all = tabs(&s);
        let locate = |key: &str| {
            for (ti, td) in all.iter().enumerate() {
                for (ri, it) in rows(td).iter().enumerate() {
                    if let Item::Opt(o) = *it
                        && s.opts[o].def.key == key
                    {
                        return (ti, ri);
                    }
                    if let Item::Start(i) = *it
                        && super::super::extra::STARTS[i].key == key
                    {
                        return (ti, ri);
                    }
                }
            }
            panic!("missing {key}");
        };
        let targets: Vec<((usize, usize), &str)> = [
            ("global_illumination_quality", "Medium"),
            ("stream_budget", "Auto"),
            ("upscaler", "12 GB"),
        ]
        .into_iter()
        .map(|(key, needle)| (locate(key), needle))
        .collect();
        drop(all);
        s.menu.look.row.resize(10, 0);
        for ((ti, ri), needle) in targets {
            s.menu.look.tab = ti;
            s.menu.look.row[ti] = ri;
            let v = view(&mut s);
            let gr = v.guardrail.expect("guardrail expected");
            assert!(gr.title.contains(needle), "guardrail title mismatch: {}", gr.title);
        }
    }

    #[test]
    fn quality_presets_apply_live_and_respect_env_locks_and_caps() {
        let mut state = fresh_state();
        let tex_idx = state.opts.iter().position(|o| o.def.key == "texture_detail").unwrap();
        state.opts[tex_idx].env = Some(("2 levels down".to_owned(), 2.0));

        for expected_idx in 0..QUALITY_PRESETS.len() {
            super::super::extra::apply_quality_preset(&mut state, expected_idx);
            assert_eq!(
                super::super::extra::active_quality_preset(&state),
                Some(expected_idx),
                "preset {} should match after apply",
                QUALITY_PRESETS[expected_idx].id
            );
            assert_eq!(state.opts[tex_idx].wanted, None);
            let rt_local = state.opts.iter().find(|o| o.def.key == "rt_local_shadows").unwrap();
            assert_eq!(rt_local.wanted.map(|i| rt_local.def.choices[i].text), Some("low"));
            let gi = state.opts.iter().find(|o| o.def.key == "global_illumination_quality").unwrap();
            assert_ne!(gi.wanted.map(|i| gi.def.choices[i].text), Some("ultra"));
        }
    }

    fn row(label: &str, control: Control) -> Line {
        Line::Row {
            label: label.into(),
            value: "b".into(),
            values: vec!["a".into(), "b".into()],
            control,
            dim: false,
            pending: true,
            modified: true,
            tag: None,
        }
    }

    fn sample(ask_reset: bool) -> View {
        let lines = vec![
            Line::Heading("QUALITY".into()),
            Line::Row {
                label: "Quality preset".into(),
                value: "High".into(),
                values: vec!["Low".into(), "Medium".into(), "High".into(), "Ultra".into()],
                control: Control::Segmented { active: Some(2) },
                dim: false,
                pending: false,
                modified: true,
                tag: None,
            },
            row("Sample toggle", Control::Switch(true)),
            Line::Row {
                label: "Gamma".into(),
                value: "Default (15)".into(),
                values: vec!["Default".into(), "0".into(), "10".into(), "15".into(), "30".into()],
                control: Control::Slider { fraction: 0.5, default_frac: Some(0.5) },
                dim: false,
                pending: false,
                modified: false,
                tag: None,
            },
        ];
        let groups = [
            SidebarGroup::Graphics,
            SidebarGroup::Graphics,
            SidebarGroup::Graphics,
            SidebarGroup::System,
            SidebarGroup::System,
            SidebarGroup::System,
            SidebarGroup::Experimental,
            SidebarGroup::Experimental,
            SidebarGroup::Experimental,
            SidebarGroup::Experimental,
        ];
        View {
            layout: ListLayout::new(&lines, 1, 0.0, 1.0),
            chinese: false,
            adapter_pill: Some("ARC B580 · 12 GB".into()),
            profile_pill: "Series X".into(),
            telemetry_fps: Some("60 FPS".into()),
            telemetry_gpu: Some("GPU 92%".into()),
            telemetry_vram: Some("VRAM 7.4 / 11.4 GB".into()),
            telemetry_vram_frac: Some(0.65),
            telemetry_shared: Some("+0.4 GB Shared".into()),
            modified_total: 4,
            pending_count: 1,
            tabs: groups
                .into_iter()
                .enumerate()
                .map(|(i, group)| SidebarTab {
                    name: format!("Category {i}"),
                    group,
                    modified: if i == 0 { 2 } else { 0 },
                    untested: group == SidebarGroup::Experimental,
                })
                .collect(),
            tab: 0,
            filter_modified: false,
            tab_modified: 2,
            lines,
            picked: 1,
            active_row_action: "Choose",
            capturing_rebind: false,
            help_title: "Sample Setting".into(),
            xbox_badge: None,
            help_text: "Some help text that wraps cleanly inside the right inspector card.".into(),
            effect: EffectBadge { label: "Immediately".into(), tone: EffectTone::Now },
            impact: Some(SettingImpact { gpu: 3, vram: 2, latency: Some(1) }),
            diff: Some(DiffWell {
                single_line: None,
                left_label: "DEFAULT".into(),
                left_value: "Default".into(),
                right_label: "CURRENT".into(),
                right_value: "High".into(),
                pending_restart: false,
                modified: true,
            }),
            guardrail: Some(GuardrailBox {
                title: "12 GB VRAM Resize Spike".into(),
                body: "Changing resolution or textures live briefly allocates extra VRAM.".into(),
                danger: false,
            }),
            status_lines: Vec::new(),
            options: vec![("Low".into(), false), ("High".into(), true)],
            choosing: None,
            hover: None,
            foot_note: None,
            pad: false,
            ask_reset,
            see: 20,
            text: 1.0,
            inspector_scroll: 0.0,
            words: Words {
                options: "Options".into(),
                reset_title: "Reset settings to default?".into(),
                reset_text: "The settings in this tab will be set back to their defaults.".into(),
                yes: "Yes".into(),
                no: "No".into(),
                on: "On".into(),
                off: "Off".into(),
                filter_all: "All".into(),
                filter_modified: "Modified".into(),
                filter_empty: "No modified settings in this tab.".into(),
                filter_empty_hint: "Press F to show all settings.".into(),
                experimental: "Experimental".into(),
            },
        }
    }

    #[test]
    fn moving_up_from_the_bottom_moves_the_highlight_inside_the_list() {
        let mut state = fresh_state();
        act_on(&mut state, UP);
        let last = view(&mut state);
        assert_eq!(last.layout.bounds[last.picked].1 - last.layout.scroll, LIST_BOTTOM);
        act_on(&mut state, UP);
        let up = view(&mut state);
        assert!(up.picked < last.picked);
        assert_eq!(up.layout.scroll, last.layout.scroll);
        assert!(up.layout.bounds[up.picked].1 - up.layout.scroll < LIST_BOTTOM);

        act_on(&mut state, NEXT_PAGE);
        assert_eq!(view(&mut state).layout.scroll, 0.0);
        act_on(&mut state, PREV_PAGE);
        let back = view(&mut state);
        assert_eq!((back.picked, back.layout.scroll), (up.picked, up.layout.scroll));
    }

    #[test]
    fn scrolling_up_keeps_the_heading_with_its_first_row() {
        let mut lines = vec![row("option", Control::Choice { active: None, locked: false, action: false }); 28];
        lines[9] = Line::Heading("section".into());
        let bottom = ListLayout::new(&lines, 27, 0.0, 1.0);
        let up = ListLayout::new(&lines, 10, bottom.scroll, 1.0);
        assert_eq!(up.bounds[9].0 - up.scroll, LIST_TOP);
        let short = ListLayout::new(&lines[..3], 2, up.scroll, 1.0);
        assert_eq!(short.scroll, 0.0);
    }

    #[test]
    fn paints_with_differential_alpha_floors() {
        for ask in [false, true] {
            let (w, h, px) = paint(&sample(ask), 1280, 720).expect("painted");
            assert_eq!(px.len(), (w * h) as usize);
            assert!(px.iter().any(|p| p[3] == 255));
        }
        let mut v_choose = sample(false);
        v_choose.choosing = Some(1);
        let (w, h, px) = paint(&v_choose, 1920, 1080).expect("painted modal");
        assert_eq!(px.len(), (w * h) as usize);

        // `see=20%` -> scrim alpha = lerp(0.86, 0.14, 20/80) = 0.68 (~173).
        let (a_scrim, a_chrome, a_panel, _) = alphas_for_see(20);
        assert!((a_scrim - 0.68).abs() < 0.001);
        assert!(a_panel >= 0.74 && a_chrome >= 0.80);
        let (_, _, px) = paint(&sample(false), 1280, 720).unwrap();
        assert!(px.iter().any(|p| p[3] == (a_scrim * 255.0).round() as u8));
    }

    #[test]
    fn see_80_keeps_panels_legible_and_scrim_translucent() {
        let mut v = sample(false);
        (v.tab, v.see) = (0, 80);
        let (a_scrim, a_chrome, a_panel, _) = alphas_for_see(80);
        assert!((a_scrim - 0.14).abs() < 0.001);
        assert!((a_chrome - 0.80).abs() < 0.001);
        assert!((a_panel - 0.74).abs() < 0.001);
        let (w, _, px) = paint(&v, 1920, 1080).expect("painted");
        // Gap between header and body (`x=10, y=80`) stays translucent scrim (`alpha = 36`).
        assert_eq!(px[(80 * w + 10) as usize][3], (a_scrim * 255.0).round() as u8);
        // Active sidebar accent bar (`x=38, y=154`) is fully opaque (`alpha = 255`).
        assert_eq!(px[(154 * w + 38) as usize][3], 255);
    }

    #[test]
    fn geo_maps_viewport_pixels_to_reference_layout_across_aspect_ratios() {
        for (w, h) in [(1920, 1080), (1280, 720), (2560, 1080), (1600, 1200)] {
            let geo = Geo::for_size(w, h, 1.0);
            for (rx, ry) in [(SIDEBAR_X0 + 40.0, BODY_TOP + 80.0), (LIST_CARD_X0 + 200.0, 500.0), (1600.0, 540.0)] {
                let px = geo.x(rx);
                let py = geo.y(ry);
                let (got_x, got_y) = geo.to_ref(px, py).expect("valid ref coords");
                assert!((got_x - rx).abs() < 0.01, "{w}x{h} x mismatch: {got_x} vs {rx}");
                assert!((got_y - ry).abs() < 0.01, "{w}x{h} y mismatch: {got_y} vs {ry}");
            }
        }
    }

    #[test]
    fn mouse_hover_click_and_choice_modal_transitions_work() {
        let mut state = fresh_state();
        let all_tabs = tabs(&state);
        let tab_rects = sidebar_tab_rects(all_tabs.iter().map(|t| t.group));
        let geo = Geo::for_size(1280, 720, 1.0);
        let to_cursor = |rx: f32, ry: f32| mouse::MenuCursor {
            x: geo.x(rx).round() as i32,
            y: geo.y(ry).round() as i32,
            width: 1280,
            height: 720,
        };

        let t2 = tab_rects[2];
        let t2_mid = to_cursor((t2.x0 + t2.x1) * 0.5, (t2.y0 + t2.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Move(t2_mid)]));
        assert_eq!(state.menu.look.hover, Some(HoverTarget::Sidebar(2)));
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(t2_mid)]));
        assert_eq!(state.menu.look.tab, 2);

        // Keyboard navigation clears stale mouse hover immediately.
        act_on(&mut state, DOWN);
        assert_eq!(state.menu.look.hover, None);

        let t0 = tab_rects[0];
        let t0_mid = to_cursor((t0.x0 + t0.x1) * 0.5, (t0.y0 + t0.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(t0_mid)]));
        assert_eq!(state.menu.look.tab, 0);

        let sections = filtered_sections(&state, &all_tabs[0], false);
        let (is_heading, picked_line, row_lines) = tab_line_kinds(&sections, 0);
        let layout = ListLayout::from_kinds(&is_heading, picked_line, 0.0, 1.0);
        let rrects = visible_row_rects(&layout, &row_lines);
        let r1 = rrects[1].1;
        let r1_label = to_cursor(r1.x0 + 40.0, (r1.y0 + r1.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(r1_label)]));
        assert_eq!(state.menu.look.row[0], 1);
        assert_eq!(state.menu.look.choosing, None);

        let r0 = rrects[0].1;
        let r0_ctrl = to_cursor(ROW_CONTROL_HIT_X0 + 80.0, (r0.y0 + r0.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(r0_ctrl)]));
        assert_eq!(state.menu.look.row[0], 0);
        let opened_cursor = state.menu.look.choosing.expect("choice picker should open");

        let geom = choice_modal_geom(QUALITY_PRESETS.len(), opened_cursor).expect("modal geom");
        let c1 = geom.rows[1].1;
        let c1_mid = to_cursor((c1.x0 + c1.x1) * 0.5, (c1.y0 + c1.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Move(c1_mid)]));
        assert_eq!(state.menu.look.hover, Some(HoverTarget::Choice(1)));
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(c1_mid)]));
        assert_eq!(state.menu.look.choosing, None);
        assert_eq!(super::super::extra::active_quality_preset(&state), Some(1));

        let r0_label = to_cursor(r0.x0 + 40.0, (r0.y0 + r0.y1) * 0.5);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(r0_label)]));
        assert!(state.menu.look.choosing.is_some());
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::RightClick(r0_label)]));
        assert_eq!(state.menu.look.choosing, None);

        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(r0_label)]));
        assert!(state.menu.look.choosing.is_some());
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::LeftClick(t0_mid)]));
        assert_eq!(state.menu.look.choosing, None);
    }

    #[test]
    fn mouse_wheel_scrolls_option_list_and_choice_picker() {
        let mut state = fresh_state();
        let all_tabs = tabs(&state);
        let long_tab = all_tabs
            .iter()
            .position(|t| {
                let secs = filtered_sections(&state, t, false);
                let (ih, pl, _) = tab_line_kinds(&secs, 0);
                let lay = ListLayout::from_kinds(&ih, pl, 0.0, 1.0);
                lay.bounds.last().map_or(0.0, |&(_, e)| e) > LIST_BOTTOM + row_h(1.0)
            })
            .expect("at least one tab overflows viewport");
        state.menu.look.tab = long_tab;

        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Wheel(-1)]));
        let after_down = view(&mut state);
        assert!(after_down.layout.scroll >= row_h(1.0) - 0.5);

        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Wheel(1)]));
        let after_up = view(&mut state);
        assert!(after_up.layout.scroll < after_down.layout.scroll);

        state.menu.look.tab = 0;
        state.menu.look.row[0] = 0;
        state.menu.look.choosing = Some(1);
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Wheel(-1)]));
        assert_eq!(state.menu.look.choosing, Some(2));
        assert!(handle_mouse(&mut state, &[mouse::MenuMouseEvent::Wheel(2)]));
        assert_eq!(state.menu.look.choosing, Some(0));
        assert!(!handle_mouse(&mut state, &[mouse::MenuMouseEvent::Wheel(1)]));
        assert_eq!(state.menu.look.choosing, Some(0));
    }

    #[test]
    fn console_reset_aligns_with_running_console() {
        let mut s = fresh_state();
        let running_s = crate::console::current() == crate::console::Console::SeriesS;
        if menu::series_s(&s) == running_s {
            menu::switch_console(&mut s);
        }
        assert_ne!(menu::series_s(&s), running_s);

        let all_tabs = tabs(&s);
        let mut found = false;
        'tabs: for (tab_idx, tab) in all_tabs.iter().enumerate() {
            if let Some(pos) = rows(tab).iter().position(|r| matches!(r, Item::Console)) {
                s.menu.look.row.resize(all_tabs.len(), 0);
                s.menu.look.tab = tab_idx;
                s.menu.look.row[tab_idx] = pos;
                found = true;
                break 'tabs;
            }
        }
        assert!(found, "Console row should be visible");
        act_on(&mut s, RESET);
        assert_eq!(menu::series_s(&s), running_s);
        act_on(&mut s, RESET);
        assert_eq!(menu::series_s(&s), running_s);
    }

    #[test]
    fn console_choice_pills_highlight_running_profile_when_cli_locked() {
        let words = vec!["Series X".to_owned(), "Series S".to_owned()];
        // Unlocked: highlight chosen (settings.ini) profile.
        assert_eq!(
            console_choice_pills(&words, true, false, false),
            vec![("Series X".to_owned(), false), ("Series S".to_owned(), true)]
        );
        // Locked by CLI `--console`: highlight running profile, not stale chosen value.
        assert_eq!(
            console_choice_pills(&words, true, false, true),
            vec![("Series X".to_owned(), true), ("Series S".to_owned(), false)]
        );
        assert_eq!(
            console_choice_pills(&words, false, true, true),
            vec![("Series X".to_owned(), false), ("Series S".to_owned(), true)]
        );
    }

    /// Composites straight-alpha RGBA overlay pixels over a bright daylight sky
    /// backdrop so offline self-checks catch low contrast and alpha floor issues.
    fn composite_over_sky(w: u32, h: u32, px: &[[u8; 4]]) -> Vec<u8> {
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        ppm.reserve((w * h * 3) as usize);
        for y in 0..h {
            let ty = y as f32 / (h.max(2) - 1) as f32;
            let (sr, sg, sb) = (
                mix(125, 222, ty),
                mix(178, 232, ty),
                mix(238, 244, ty),
            );
            for x in 0..w {
                let p = px[(y * w + x) as usize];
                let a = f32::from(p[3]) / 255.0;
                ppm.push(mix(sr, p[0], a));
                ppm.push(mix(sg, p[1], a));
                ppm.push(mix(sb, p[2], a));
            }
        }
        ppm
    }

    #[test]
    #[ignore = "writes offline preview PPMs; run with LARP_V061_SHOT_DIR"]
    fn render_v061_preview_shots() {
        let Some(dir_os) = std::env::var_os("LARP_V061_SHOT_DIR") else { return };
        let dir = std::path::PathBuf::from(dir_os);
        std::fs::create_dir_all(&dir).unwrap();
        larp_core::i18n::set_language(Some("en"));

        let save = |name: &str, v: &View| {
            let (w, h, px) = paint(v, 1920, 1080).expect("painted");
            std::fs::write(dir.join(format!("{name}.ppm")), composite_over_sky(w, h, &px)).unwrap();
        };

        let inject_tele = |v: &mut View| {
            v.adapter_pill = Some("ARC B580 · 12 GB".into());
            v.telemetry_fps = Some("60 FPS".into());
            v.telemetry_gpu = Some("GPU 92%".into());
            v.telemetry_vram = Some("VRAM 7.4 / 11.4 GB".into());
            v.telemetry_vram_frac = Some(0.65);
            v.telemetry_shared = Some("+0.4 GB Shared".into());
        };

        let mut s = fresh_state();
        let all = tabs(&s);
        let tab_idx = |name: &str| all.iter().position(|t| t.name == name).unwrap();
        s.menu.look.row.resize(all.len(), 0);

        // 1. Display (1.0x & 1.4x, see=20% & 80%)
        s.menu.look.tab = tab_idx("look.tab.display");
        s.menu.look.row[s.menu.look.tab] = 0;
        for (tag, text_key, see) in [
            ("display_10x_see20", "small", 20),
            ("display_10x_see80", "small", 80),
            ("display_14x_see20", "xlarge", 20),
            ("display_14x_see80", "xlarge", 80),
        ] {
            menu::set_value(&mut s, "text", (text_key != "small").then_some(text_key));
            menu::set_see(&mut s, see);
            let mut v = view(&mut s);
            inject_tele(&mut v);
            save(tag, &v);
        }

        // 2. Controls (Mouse sens, Button icons, scrolled to KEYBINDS + active capture)
        menu::set_value(&mut s, "text", None);
        menu::set_see(&mut s, 20);
        let ctrl_tab = tab_idx("look.tab.controls");
        s.menu.look.tab = ctrl_tab;
        s.menu.look.row[ctrl_tab] = 0;
        let mut v = view(&mut s);
        inject_tele(&mut v);
        save("controls_top_10x", &v);

        let ctrl_rows = rows(&all[ctrl_tab]);
        let prompts_pos = ctrl_rows
            .iter()
            .position(|it| matches!(it, Item::Start(i) if super::super::extra::STARTS[*i].key == "prompts"))
            .unwrap();
        s.menu.look.row[ctrl_tab] = prompts_pos;
        let mut v = view(&mut s);
        inject_tele(&mut v);
        save("controls_prompts_10x", &v);

        let kb_pos = ctrl_rows.iter().position(|it| matches!(it, Item::Keybind(0))).unwrap();
        s.menu.look.row[ctrl_tab] = kb_pos + 4;
        menu::start_rebind(&mut s, 4);
        let mut v = view(&mut s);
        inject_tele(&mut v);
        save("controls_keybinds_capture", &v);
        menu::cancel_rebind(&mut s);

        // 3. Upscaling (12 GB VRAM spike guardrail)
        let up_tab = tab_idx("look.tab.upscaling");
        s.menu.look.tab = up_tab;
        s.menu.look.row[up_tab] = 0;
        let mut v = view(&mut s);
        inject_tele(&mut v);
        save("upscaling_guardrail_10x", &v);

        // 4. Water & Volumetrics (1.0x & 1.4x)
        let wat_tab = tab_idx("look.tab.water");
        s.menu.look.tab = wat_tab;
        s.menu.look.row[wat_tab] = 0;
        for (tag, text_key) in [("water_10x", "small"), ("water_14x", "xlarge")] {
            menu::set_value(&mut s, "text", (text_key != "small").then_some(text_key));
            let mut v = view(&mut s);
            inject_tele(&mut v);
            save(tag, &v);
        }
    }
}
