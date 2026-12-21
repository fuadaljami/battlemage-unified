//! 3-file comment-preserving atomic INI engine (`settings.ini`, `menu_style.ini`, `controls.ini`),
//! D4 live-process write lock (`CreateToolhelp32Snapshot`), and shared AAA presets.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::doctor::{GpuVendor, HardwareInfo};
use crate::schema::{self, LAYER_KEYS, SettingPageDto, SettingWhenDto};
use crate::state::atomic_write;

/// Decodes INI bytes tolerating UTF-16LE BOM, UTF-16BE BOM, and UTF-8 BOM
/// (mirroring `crates/larp-hle/src/modules/gameinput/mouse.rs::decode_controls`).
pub fn decode_ini_bytes(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| -> String {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        char::decode_utf16(words)
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect()
    };
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_owned()
}

/// Checks whether ANY `larp.exe` process is running (either our tracked child or an external instance).
pub fn is_any_larp_running(tracked_running: bool) -> bool {
    if tracked_running {
        return true;
    }
    detect_external_larp_process()
}

#[cfg(windows)]
pub fn detect_external_larp_process() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return true;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = true;
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            if name.eq_ignore_ascii_case("larp.exe") {
                found = true;
                break;
            }
            if let Err(e) = unsafe { Process32NextW(snap, &mut entry) } {
                found = e.code() != windows::Win32::Foundation::ERROR_NO_MORE_FILES.to_hresult();
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    found
}

#[cfg(not(windows))]
pub fn detect_external_larp_process() -> bool {
    false
}

/// Enforces D4 write lock: refuses bulk/destructive INI, repair, SDK, or save writes while `larp.exe` is running.
pub fn ensure_write_unlocked(larp_running: bool) -> Result<(), String> {
    if larp_running {
        Err(
            "Settings and saves are locked while larp.exe is running to avoid clobbering F10 menu changes or live saves."
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

/// Enforces the hard write lock for targeted `save_settings_patch` calls during shader warming or benchmark runs.
pub fn ensure_patch_write_unlocked(hard_locked: bool) -> Result<(), String> {
    if hard_locked {
        Err(
            "Settings are locked while shader pre-compilation or a benchmark is running."
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

/// Quote-aware `;` / `#` value splitter mirroring `crates/larp-hle/src/settings/file.rs`.
pub(crate) fn split_value(value: &str) -> (&str, Option<usize>) {
    let start = value.len() - value.trim_start().len();
    if let Some(rest) = value[start..].strip_prefix('"') {
        let mut quotes = rest.match_indices('"').map(|(at, _)| at);
        let end = quotes
            .clone()
            .find(|&at| rest[at + 1..].trim_start().starts_with([';', '#']))
            .or_else(|| {
                quotes
                    .next_back()
                    .filter(|&at| rest[at + 1..].trim().is_empty())
            });
        if let Some(end) = end {
            let after = start + 1 + end + 1;
            let comment = value[after..].find([';', '#']).map(|at| after + at);
            return (&rest[..end], comment);
        }
    }
    let comment = value.find([';', '#']);
    (value[..comment.unwrap_or(value.len())].trim(), comment)
}

fn written_value(value: &str) -> Cow<'_, str> {
    if value.contains([';', '#']) || value.trim() != value || value.starts_with('"') {
        format!("\"{value}\"").into()
    } else {
        value.into()
    }
}

fn parse_entry(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    if t.is_empty() || t.starts_with([';', '#', '[']) {
        return None;
    }
    let (key, value) = t.split_once('=')?;
    Some((key.trim(), split_value(value).0))
}

fn inline_comment(line: &str) -> Option<&str> {
    let (_, value) = line.split_once('=')?;
    let at = split_value(value).1?;
    Some(value[at..].trim_end())
}

/// Parses a `controls.ini` line matching `crates/larp-hle/src/modules/gameinput/mouse.rs::parse_ini_text`:
/// strips inline `;` / `#` comments unconditionally and splits on `=`.
fn parse_controls_entry(line: &str) -> Option<(&str, &str)> {
    let code = line.split([';', '#']).next().unwrap_or("").trim();
    if code.is_empty() || code.starts_with('[') {
        return None;
    }
    let (key, val) = code.split_once('=')?;
    let key = key.trim().trim_start_matches('\u{FEFF}');
    let val = val.trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    Some((key, val))
}

fn inline_comment_plain(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once('=')?;
    let at = rest.find([';', '#'])?;
    Some(rest[at..].trim_end())
}

/// Classic PC layout table matching `crates/larp-hle/src/modules/gameinput/mouse.rs::CLASSIC_PRESET` 1:1.
pub const CLASSIC_CONTROLS_PRESET: &[(&str, &str)] = &[
    ("move_up", "W"),
    ("move_down", "S"),
    ("move_left", "A"),
    ("move_right", "D"),
    ("walk", "G"),
    ("sprint", "SPACE"),
    ("jump", "B"),
    ("crouch", "SHIFT"),
    ("reload", "CTRL"),
    ("enter_vehicle", "F, E"),
    ("interact", "none"),
    ("weapon_wheel", "TAB"),
    ("cover", "Q, MOUSE3"),
    ("look_behind", "C"),
    ("focus", "CAPSLOCK"),
    ("confirm", "ENTER"),
    ("cancel", "BACKSPACE"),
    ("view", "V, M"),
    ("menu", "ESC"),
    ("pause", "P"),
    ("map", "none"),
    ("dpad_up", "UP, T"),
    ("dpad_down", "DOWN"),
    ("dpad_left", "LEFT"),
    ("dpad_right", "RIGHT"),
    ("aim_key", "Z"),
    ("shoot_key", "X"),
    ("handbrake", "SPACE"),
    ("right_stick_mouse", "ALT"),
    ("horn", "G"),
    ("radio_wheel", "Q"),
    ("headlights", "H"),
    ("left_stick_drag", "MOUSE4"),
    ("right_stick_drag", "R, MOUSE5"),
    ("flight_throttle_up", "W, NUMADD"),
    ("flight_throttle_down", "S, NUMSUBTRACT"),
    ("flight_yaw_left", "A, NUM7"),
    ("flight_yaw_right", "D, NUM9"),
    ("flight_pitch_down", "NUM8, I"),
    ("flight_pitch_up", "NUM5, K"),
    ("flight_roll_left", "NUM4, J"),
    ("flight_roll_right", "NUM6, L"),
    ("flight_fire", "SPACE, NUM0"),
    ("flight_gear", "G"),
];

/// Every `controls.ini` binding key and alias matching
/// `crates/larp-hle/src/modules/gameinput/mouse.rs::binding_key_names()` 1:1.
pub const CONTROLS_BINDING_KEY_NAMES: &[&str] = &[
    "move_up",
    "moveup",
    "move_down",
    "movedown",
    "move_left",
    "moveleft",
    "move_right",
    "moveright",
    "sprint",
    "a",
    "jump",
    "x",
    "reload",
    "b",
    "enter_vehicle",
    "y",
    "interact",
    "weapon_wheel",
    "lb",
    "cover",
    "rb",
    "crouch",
    "ls",
    "look_behind",
    "rs",
    "focus",
    "menu",
    "start",
    "view",
    "back",
    "select",
    "dpad_up",
    "dpadup",
    "dpad_down",
    "dpaddown",
    "dpad_left",
    "dpadleft",
    "dpad_right",
    "dpadright",
    "shoot_key",
    "rt",
    "aim_key",
    "lt",
    "handbrake",
    "right_stick_mouse",
    "rightstickmouse",
    "right_stick_up",
    "rightstickup",
    "right_stick_down",
    "rightstickdown",
    "right_stick_left",
    "rightstickleft",
    "right_stick_right",
    "rightstickright",
    "walk",
    "horn",
    "radio_wheel",
    "headlights",
    "left_stick_drag",
    "right_stick_drag",
    "flight_throttle_up",
    "flightthrottleup",
    "flight_throttle_down",
    "flightthrottledown",
    "flight_yaw_left",
    "flightyawleft",
    "flight_yaw_right",
    "flightyawright",
    "flight_pitch_down",
    "flightpitchdown",
    "flight_pitch_up",
    "flightpitchup",
    "flight_roll_left",
    "flightrollleft",
    "flight_roll_right",
    "flightrollright",
    "flight_fire",
    "flightfire",
    "flight_gear",
    "flightgear",
    "melee",
    "confirm",
    "cancel",
    "pause",
    "map",
];

/// Comment-preserving INI document for `settings.ini` and `controls.ini`.
#[derive(Debug, Clone)]
pub struct IniDocument {
    lines: Vec<String>,
}

impl IniDocument {
    pub fn parse_settings(text: &str) -> Self {
        let lines = text
            .trim_start_matches('\u{FEFF}')
            .lines()
            .map(|l| {
                match parse_entry(l)
                    .and_then(|(k, _)| schema::renamed_key(k).map(|new| (k, new)))
                {
                    Some((old, new)) => l.replacen(old, new, 1),
                    None => l.to_owned(),
                }
            })
            .collect();
        Self { lines }
    }

    pub fn parse_plain(text: &str) -> Self {
        let lines = text
            .trim_start_matches('\u{FEFF}')
            .lines()
            .map(str::to_owned)
            .collect();
        Self { lines }
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for l in &self.lines {
            if let Some((k, v)) = parse_entry(l) {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
        map
    }

    /// Parses `controls.ini` lines matching `mouse.rs::parse_ini_text` (inline `;`/`#` comment
    /// stripping and ASCII-lowercased keys).
    pub fn to_controls_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for l in &self.lines {
            if let Some((k, v)) = parse_controls_entry(l) {
                map.insert(k.to_ascii_lowercase(), v.to_owned());
            }
        }
        map
    }

    /// Case-insensitive upsert for `controls.ini` preserving trailing inline comments.
    pub fn set_controls(&mut self, key: &str, value: &str) {
        let canonical = key.to_ascii_lowercase();
        let line = format!("{canonical} = {value}");
        if let Some(i) = self
            .lines
            .iter()
            .rposition(|l| parse_controls_entry(l).is_some_and(|(k, _)| k.eq_ignore_ascii_case(&canonical)))
        {
            self.lines[i] = match inline_comment_plain(&self.lines[i]) {
                Some(comment) => format!("{line} {comment}"),
                None => line,
            };
            return;
        }
        self.lines.push(line);
    }

    /// Case-insensitive removal of all `controls.ini` lines matching any key in `keys`.
    pub fn remove_controls_keys(&mut self, keys: &[&str]) {
        self.lines.retain(|l| {
            !parse_controls_entry(l)
                .is_some_and(|(k, _)| keys.iter().any(|target| k.eq_ignore_ascii_case(target)))
        });
    }

    /// Replaces the key's last line preserving inline comments, or inserts under `[section]`
    /// (or at end of file if `section` is `None`).
    pub fn set(&mut self, key: &str, value: &str, section: Option<&str>) {
        let line = format!("{key} = {}", written_value(value));
        if let Some(i) = self
            .lines
            .iter()
            .rposition(|l| parse_entry(l).is_some_and(|(k, _)| k == key))
        {
            self.lines[i] = match inline_comment(&self.lines[i]) {
                Some(comment) => format!("{line} {comment}"),
                None => line,
            };
            return;
        }
        if let Some(sec) = section {
            let header = format!("[{sec}]");
            if let Some(start) = self.lines.iter().position(|l| l.trim() == header) {
                let end = self.lines[start + 1..]
                    .iter()
                    .position(|l| l.trim().starts_with('['))
                    .map_or(self.lines.len(), |n| start + 1 + n);
                let after = (start + 1..end)
                    .rev()
                    .find(|&i| parse_entry(&self.lines[i]).is_some())
                    .unwrap_or(start);
                self.lines.insert(after + 1, line);
                return;
            }
            if !self.lines.is_empty() && !self.lines.last().is_some_and(|l| l.is_empty()) {
                self.lines.push(String::new());
            }
            self.lines.push(header);
            self.lines.push(line);
        } else {
            self.lines.push(line);
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.lines
            .retain(|l| !parse_entry(l).is_some_and(|(k, _)| k == key));
    }

    pub fn to_text(&self) -> String {
        if self.lines.is_empty() {
            return String::new();
        }
        let mut out = self.lines.join("\n");
        out.push('\n');
        out
    }
}

pub fn section_for_settings_key(key: &str) -> &'static str {
    if LAYER_KEYS.contains(&key) {
        return "layer";
    }
    match schema::find_setting(key).map(|s| SettingPageDto::from(s.page)) {
        Some(SettingPageDto::Untested) => "untested",
        _ => "picture",
    }
}

/// Parses `menu_style.ini` as sorted `key = value` pairs (empty values skipped).
pub fn parse_menu_style(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.trim_start_matches('\u{FEFF}').lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with([';', '#']) {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

pub fn format_menu_style(map: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (k, v) in map {
        let v_trimmed = v.trim();
        // Empty string (e.g. uncapped `stream_budget = ""`) is omitted from menu_style.ini.
        if k.trim().is_empty() || v_trimmed.is_empty() {
            continue;
        }
        // Never write stream_budget = 0.
        if k == "stream_budget" && v_trimmed == "0" {
            continue;
        }
        out.push_str(&format!("{k} = {v_trimmed}\n"));
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllSettingsSnapshot {
    pub settings: BTreeMap<String, String>,
    pub layer: BTreeMap<String, String>,
    pub menu: BTreeMap<String, String>,
    pub controls: BTreeMap<String, String>,
    pub settings_exists: bool,
    pub menu_exists: bool,
    pub controls_exists: bool,
    #[serde(default)]
    pub controls_effective_profile: String,
    #[serde(default)]
    pub controls_effective_keyboard_driving: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    #[serde(default)]
    pub layer: BTreeMap<String, String>,
    #[serde(default)]
    pub menu: BTreeMap<String, String>,
    #[serde(default)]
    pub controls: BTreeMap<String, String>,
}

pub fn load_all_settings(
    settings_path: Option<&Path>,
    menu_path: Option<&Path>,
    controls_path: Option<&Path>,
) -> Result<AllSettingsSnapshot, String> {
    let mut snap = AllSettingsSnapshot::default();

    if let Some(path) = settings_path
        && path.is_file()
    {
        snap.settings_exists = true;
        let bytes = fs::read(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let text = decode_ini_bytes(&bytes);
        let doc = IniDocument::parse_settings(&text);
        for (k, v) in doc.to_map() {
            if LAYER_KEYS.contains(&k.as_str()) {
                snap.layer.insert(k, v);
            } else {
                snap.settings.insert(k, v);
            }
        }
    }

    if let Some(path) = menu_path
        && path.is_file()
    {
        snap.menu_exists = true;
        let bytes = fs::read(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let text = decode_ini_bytes(&bytes);
        snap.menu = parse_menu_style(&text);
    }

    if let Some(path) = controls_path
        && path.is_file()
    {
        snap.controls_exists = true;
        let bytes = fs::read(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let text = decode_ini_bytes(&bytes);
        let doc = IniDocument::parse_plain(&text);
        snap.controls = doc.to_controls_map();
    }

    let eff_profile = resolve_controls_profile(&snap.controls);
    snap.controls_effective_profile = eff_profile.to_owned();
    snap.controls_effective_keyboard_driving =
        resolve_controls_keyboard_driving(&snap.controls, eff_profile);

    Ok(snap)
}

/// Replaces any corrupt/display-label values already written to `settings.ini`
/// for known `SETTINGS` keys with `"default"` so `play.log` emits 0 invalid-setting warnings.
pub fn scrub_invalid_settings_doc(doc: &mut IniDocument) -> Vec<String> {
    let mut scrubbed = Vec::new();
    for (k, v) in doc.to_map() {
        if LAYER_KEYS.contains(&k.as_str()) {
            continue;
        }
        let canonical = schema::renamed_key(&k).unwrap_or(k.as_str());
        if schema::find_setting(canonical).is_none() {
            continue;
        }
        if schema::validate_setting_value(canonical, &v).is_err() {
            let sec = section_for_settings_key(canonical);
            doc.set(canonical, "default", Some(sec));
            scrubbed.push(canonical.to_owned());
        }
    }
    scrubbed
}

/// Scrubs any legacy corrupt display-label values in `settings.ini` on disk to `"default"`.
#[cfg(test)]
pub fn scrub_settings_ini(settings_path: &Path, larp_running: bool) -> Result<Vec<String>, String> {
    if !settings_path.is_file() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(settings_path)
        .map_err(|e| format!("Failed reading {}: {e}", settings_path.display()))?;
    let mut doc = IniDocument::parse_settings(&decode_ini_bytes(&bytes));
    let scrubbed = scrub_invalid_settings_doc(&mut doc);
    if !scrubbed.is_empty() {
        ensure_write_unlocked(larp_running)?;
        atomic_write(settings_path, doc.to_text().as_bytes())?;
    }
    Ok(scrubbed)
}

/// Validates a custom `stream_budget` MiB value (`1..=1_048_576` MiB, or blank/`0`/`auto`/`default` -> `None`).
pub fn validate_stream_budget(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "0"
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        return Ok(None);
    }
    let parsed = trimmed.parse::<u64>().map_err(|_| {
        format!(
            "Invalid stream_budget '{trimmed}': enter Auto/blank or a whole number between 1 and 1048576 MiB."
        )
    })?;
    if !(1..=1_048_576).contains(&parsed) {
        return Err(format!(
            "Invalid stream_budget '{trimmed}': must be between 1 and 1048576 MiB (or blank for Auto)."
        ));
    }
    Ok(Some(parsed.to_string()))
}

/// Parses a single `controls.ini` key/mouse token matching `mouse.rs::parse_vk`.
pub fn parse_controls_vk(name: &str) -> Option<u8> {
    let s = name.trim().to_ascii_uppercase();
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(b);
        }
    }
    if let Some(hex) = s.strip_prefix("0X")
        && let Ok(v) = u8::from_str_radix(hex, 16)
    {
        return Some(v);
    }
    match s.as_str() {
        "MOUSE1" | "LMB" | "LEFTMOUSE" => Some(0x01),
        "MOUSE2" | "RMB" | "RIGHTMOUSE" => Some(0x02),
        "MOUSE3" | "MMB" => Some(0x04),
        "MOUSE4" | "XBUTTON1" => Some(0x05),
        "MOUSE5" | "XBUTTON2" => Some(0x06),
        "SPACE" | "SPACEBAR" => Some(0x20),
        "SHIFT" => Some(0x10),
        "LSHIFT" | "LEFT_SHIFT" | "LEFTSHIFT" => Some(0xA0),
        "RSHIFT" | "RIGHT_SHIFT" | "RIGHTSHIFT" => Some(0xA1),
        "CTRL" | "CONTROL" => Some(0x11),
        "LCTRL" | "LCONTROL" | "LEFT_CTRL" | "LEFTCTRL" => Some(0xA2),
        "RCTRL" | "RCONTROL" | "RIGHT_CTRL" | "RIGHTCTRL" => Some(0xA3),
        "ALT" | "MENU" => Some(0x12),
        "LALT" | "LMENU" | "LEFT_ALT" | "LEFTALT" => Some(0xA4),
        "RALT" | "RMENU" | "RIGHT_ALT" | "RIGHTALT" => Some(0xA5),
        "TAB" => Some(0x09),
        "ENTER" | "RETURN" => Some(0x0D),
        "ESC" | "ESCAPE" => Some(0x1B),
        "BACKSPACE" | "BACK" => Some(0x08),
        "UP" | "ARROW_UP" => Some(0x26),
        "DOWN" | "ARROW_DOWN" => Some(0x28),
        "LEFT" | "ARROW_LEFT" => Some(0x25),
        "RIGHT" | "ARROW_RIGHT" => Some(0x27),
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PAGEUP" | "PGUP" => Some(0x21),
        "PAGEDOWN" | "PGDN" => Some(0x22),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        "NUM0" | "NUMPAD0" => Some(0x60),
        "NUM1" | "NUMPAD1" => Some(0x61),
        "NUM2" | "NUMPAD2" => Some(0x62),
        "NUM3" | "NUMPAD3" => Some(0x63),
        "NUM4" | "NUMPAD4" => Some(0x64),
        "NUM5" | "NUMPAD5" => Some(0x65),
        "NUM6" | "NUMPAD6" => Some(0x66),
        "NUM7" | "NUMPAD7" => Some(0x67),
        "NUM8" | "NUMPAD8" => Some(0x68),
        "NUM9" | "NUMPAD9" => Some(0x69),
        "NUMMULTIPLY" | "NUMPADMULTIPLY" | "NUM*" => Some(0x6A),
        "NUMADD" | "NUMPADADD" | "NUMPLUS" | "NUM+" => Some(0x6B),
        "NUMSUBTRACT" | "NUMPADSUBTRACT" | "NUMMINUS" | "NUM-" => Some(0x6D),
        "NUMDECIMAL" | "NUMPADDECIMAL" | "NUM." => Some(0x6E),
        "NUMDIVIDE" | "NUMPADDIVIDE" | "NUM/" => Some(0x6F),
        "MINUS" | "-" => Some(0xBD),
        "EQUALS" | "PLUS" | "=" => Some(0xBB),
        "COMMA" | "," => Some(0xBC),
        "PERIOD" | "DOT" | "." => Some(0xBE),
        "SLASH" | "/" => Some(0xBF),
        "SEMICOLON" | ";" => Some(0xBA),
        "LBRACKET" | "[" => Some(0xDB),
        "RBRACKET" | "]" => Some(0xDD),
        "BACKSLASH" | "\\" => Some(0xDC),
        "GRAVE" | "TILDE" | "`" => Some(0xC0),
        "QUOTE" | "'" => Some(0xDE),
        _ => None,
    }
}

/// Parses a comma-separated binding value into VKs; returns `Some(vec![])` for explicit
/// `none`/`unbound`, or `None` if empty or all tokens are invalid (falls through in runtime).
pub fn parse_controls_binding_tokens(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("unbound") {
        return Some(Vec::new());
    }
    let mut vks = Vec::new();
    for part in trimmed.split(',') {
        let tok = part.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some(vk) = parse_controls_vk(tok)
            && !vks.contains(&vk)
        {
            vks.push(vk);
        }
    }
    if vks.is_empty() { None } else { Some(vks) }
}

/// `(canonical_key, runtime_read_priority_order)` matching `mouse.rs::build_bindings`.
const CONTROLS_ALIAS_GROUPS: &[(&str, &[&str])] = &[
    ("move_up", &["moveup", "move_up"]),
    ("move_down", &["movedown", "move_down"]),
    ("move_left", &["moveleft", "move_left"]),
    ("move_right", &["moveright", "move_right"]),
    ("sprint", &["a", "sprint"]),
    ("jump", &["x", "jump"]),
    ("reload", &["b", "reload"]),
    ("enter_vehicle", &["y", "enter_vehicle"]),
    ("interact", &["interact"]),
    ("weapon_wheel", &["lb", "weapon_wheel"]),
    ("cover", &["rb", "cover"]),
    ("crouch", &["ls", "crouch"]),
    ("look_behind", &["rs", "look_behind"]),
    ("focus", &["focus"]),
    ("menu", &["menu", "start"]),
    ("view", &["view", "back", "select"]),
    ("dpad_up", &["dpadup", "dpad_up"]),
    ("dpad_down", &["dpaddown", "dpad_down"]),
    ("dpad_left", &["dpadleft", "dpad_left"]),
    ("dpad_right", &["dpadright", "dpad_right"]),
    ("shoot_key", &["rt", "shoot_key"]),
    ("aim_key", &["lt", "aim_key"]),
    ("walk", &["walk"]),
    ("handbrake", &["handbrake"]),
    ("horn", &["horn"]),
    ("radio_wheel", &["radio_wheel"]),
    ("headlights", &["headlights"]),
    ("right_stick_mouse", &["rightstickmouse", "right_stick_mouse"]),
    ("right_stick_up", &["rightstickup", "right_stick_up"]),
    ("right_stick_down", &["rightstickdown", "right_stick_down"]),
    ("right_stick_left", &["rightstickleft", "right_stick_left"]),
    ("right_stick_right", &["rightstickright", "right_stick_right"]),
    ("left_stick_drag", &["left_stick_drag"]),
    ("right_stick_drag", &["right_stick_drag"]),
    ("flight_throttle_up", &["flight_throttle_up", "flightthrottleup"]),
    ("flight_throttle_down", &["flight_throttle_down", "flightthrottledown"]),
    ("flight_yaw_left", &["flight_yaw_left", "flightyawleft"]),
    ("flight_yaw_right", &["flight_yaw_right", "flightyawright"]),
    ("flight_pitch_down", &["flight_pitch_down", "flightpitchdown"]),
    ("flight_pitch_up", &["flight_pitch_up", "flightpitchup"]),
    ("flight_roll_left", &["flight_roll_left", "flightrollleft"]),
    ("flight_roll_right", &["flight_roll_right", "flightrollright"]),
    ("flight_fire", &["flight_fire", "flightfire"]),
    ("flight_gear", &["flight_gear", "flightgear"]),
    ("confirm", &["confirm"]),
    ("cancel", &["cancel"]),
    ("pause", &["pause"]),
    ("map", &["map"]),
    ("melee", &["melee"]),
];

fn canonical_controls_binding_group(key: &str) -> Option<(&'static str, &'static [&'static str])> {
    let lower = key.trim().to_ascii_lowercase();
    CONTROLS_ALIAS_GROUPS
        .iter()
        .copied()
        .find(|&(canon, spellings)| canon == lower || spellings.contains(&lower.as_str()))
}

fn read_controls_binding_tokens(
    controls: &BTreeMap<String, String>,
    read_order: &[&str],
) -> Option<Vec<u8>> {
    for &name in read_order {
        if let Some(raw) = controls.get(name)
            && let Some(tokens) = parse_controls_binding_tokens(raw)
        {
            return Some(tokens);
        }
    }
    None
}

fn has_controls_binding(controls: &BTreeMap<String, String>, canon: &str) -> bool {
    let Some((_, spellings)) = canonical_controls_binding_group(canon) else {
        return controls.contains_key(canon);
    };
    spellings
        .iter()
        .any(|s| controls.get(*s).is_some_and(|v| parse_controls_binding_tokens(v).is_some()))
}

fn modern_default_tokens(canon: &str) -> Vec<u8> {
    let raw = match canon {
        "move_up" => "W",
        "move_down" => "S",
        "move_left" => "A",
        "move_right" => "D",
        "sprint" => "SHIFT",
        "jump" => "SPACE",
        "reload" => "R",
        "enter_vehicle" => "F",
        "interact" => "E",
        "weapon_wheel" => "TAB",
        "cover" => "Q",
        "crouch" => "CTRL",
        "look_behind" => "C",
        "focus" => "CAPSLOCK",
        "menu" => "ESC",
        "view" => "V",
        "dpad_up" => "UP",
        "dpad_down" => "DOWN",
        "dpad_left" => "LEFT",
        "dpad_right" => "RIGHT",
        "shoot_key" => "X",
        "aim_key" => "Z",
        "handbrake" => "SPACE",
        "right_stick_mouse" => "ALT",
        "right_stick_up" => "I",
        "right_stick_down" => "K",
        "right_stick_left" => "J",
        "right_stick_right" => "L",
        "confirm" => "ENTER",
        "cancel" => "BACKSPACE",
        "pause" => "P",
        "map" => "M",
        _ => "none",
    };
    parse_controls_binding_tokens(raw).unwrap_or_default()
}

const CLASSIC_PRESET_ADDITIONS: &[&str] = &[
    "left_stick_drag",
    "right_stick_drag",
    "flight_throttle_up",
    "flight_throttle_down",
    "flight_yaw_left",
    "flight_yaw_right",
    "flight_pitch_down",
    "flight_pitch_up",
    "flight_roll_left",
    "flight_roll_right",
    "flight_fire",
    "flight_gear",
];

fn matches_classic_layout(controls: &BTreeMap<String, String>) -> bool {
    for &(canon, read_order) in CONTROLS_ALIAS_GROUPS {
        let preset_val = CLASSIC_CONTROLS_PRESET
            .iter()
            .find(|&&(k, _)| k == canon)
            .map(|&(_, v)| v);
        let expected = match preset_val {
            Some(v) => parse_controls_binding_tokens(v).unwrap_or_default(),
            None => modern_default_tokens(canon),
        };
        let actual = match read_controls_binding_tokens(controls, read_order) {
            Some(v) => v,
            None => {
                if CLASSIC_PRESET_ADDITIONS.contains(&canon) {
                    expected.clone()
                } else {
                    modern_default_tokens(canon)
                }
            }
        };
        if actual != expected {
            return false;
        }
    }
    true
}

fn matches_modern_layout(controls: &BTreeMap<String, String>) -> bool {
    for &(canon, read_order) in CONTROLS_ALIAS_GROUPS {
        if let Some(actual) = read_controls_binding_tokens(controls, read_order)
            && actual != modern_default_tokens(canon)
        {
            return false;
        }
    }
    true
}

/// Resolves the effective runtime profile (`classic`, `modern`, or `custom`) matching
/// `mouse.rs::infer_profile` (`profile = default` => `modern`, edited keys without explicit
/// `classic` => `custom`, empty or non-binding-only => `classic`).
pub fn resolve_controls_profile(controls: &BTreeMap<String, String>) -> &'static str {
    let no_bindings = !CONTROLS_BINDING_KEY_NAMES
        .iter()
        .any(|k| controls.contains_key(*k));
    let raw_profile = controls
        .get("profile")
        .map(|v| v.trim().to_ascii_lowercase());
    match raw_profile.as_deref() {
        Some("classic") | None if no_bindings || matches_classic_layout(controls) => "classic",
        Some("modern") | Some("default") | None if matches_modern_layout(controls) => "modern",
        _ => "custom",
    }
}

/// Resolves the effective runtime `keyboard_driving` flag (`true` for Classic when omitted,
/// `false` for Modern/Custom when omitted; only `1`/`true`/`on` are truthy).
pub fn resolve_controls_keyboard_driving(
    controls: &BTreeMap<String, String>,
    effective_profile: &str,
) -> bool {
    match controls.get("keyboard_driving") {
        Some(v) => {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("on")
        }
        None => effective_profile == "classic",
    }
}

/// Materializes all missing Classic defaults + resolved `keyboard_driving` before switching
/// from implicit/fresh Classic to Custom so a single-key edit never flips unrelated keys.
pub fn materialize_classic_for_custom_edit(doc: &mut IniDocument) {
    let pre_map = doc.to_controls_map();
    let eff_profile = resolve_controls_profile(&pre_map);
    if eff_profile != "classic" {
        return;
    }
    let eff_kd = resolve_controls_keyboard_driving(&pre_map, eff_profile);
    for &(k, v) in CLASSIC_CONTROLS_PRESET {
        if !has_controls_binding(&pre_map, k) {
            doc.set_controls(k, v);
        }
    }
    if !pre_map.contains_key("keyboard_driving") {
        doc.set_controls("keyboard_driving", if eff_kd { "1" } else { "0" });
    }
}

fn format_controls_scalar(v: f32) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_owned()
}

fn validate_and_normalize_controls_scalar(key: &str, raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match key {
        "keyboard_driving" | "lmb_melee" | "flight_mouse" | "invert_y" | "wheel_invert" => {
            if trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("on")
            {
                Ok(Some("1".to_owned()))
            } else if trimmed == "0"
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("off")
            {
                Ok(Some("0".to_owned()))
            } else {
                Err(format!(
                    "Invalid boolean value '{trimmed}' for {key} (expected 1 or 0)."
                ))
            }
        }
        "sensitivity" => {
            let v = trimmed
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("Invalid sensitivity '{trimmed}' (expected a number >= 0.01)."))?;
            Ok(Some(format_controls_scalar(v.max(0.01))))
        }
        "ads_sensitivity" => {
            let v = trimmed
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("Invalid ads_sensitivity '{trimmed}' (expected 0.1 - 2.0)."))?;
            Ok(Some(format_controls_scalar(v.clamp(0.1, 2.0))))
        }
        "walk_scale" => {
            let v = trimmed
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("Invalid walk_scale '{trimmed}' (expected 0.1 - 0.95)."))?;
            Ok(Some(format_controls_scalar(v.clamp(0.1, 0.95))))
        }
        "stick_drag_range" => {
            let v = trimmed
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("Invalid stick_drag_range '{trimmed}' (expected 50 - 5000)."))?;
            Ok(Some(format_controls_scalar(v.clamp(50.0, 5000.0))))
        }
        "vehicle_auto_center" => {
            if trimmed == "1" || trimmed == "0" {
                Ok(Some(trimmed.to_owned()))
            } else if trimmed.eq_ignore_ascii_case("auto") {
                Ok(Some("auto".to_owned()))
            } else {
                Err(format!(
                    "Invalid vehicle_auto_center '{trimmed}' (expected 1, auto, or 0)."
                ))
            }
        }
        _ => Ok(Some(trimmed.to_owned())),
    }
}

/// Applies `profile` (`classic`, `modern`, `custom`) to a `controls.ini` document identically to
/// `crates/larp-hle/src/modules/gameinput/mouse.rs::apply_profile_to`:
/// - `classic`: strips all binding keys, writes `CLASSIC_CONTROLS_PRESET`, sets `profile = classic`
/// - `modern`: strips all binding keys (built-in Modern defaults), sets `profile = modern`
/// - `custom`: materializes any implicit Classic defaults first, then updates `profile = custom`
/// Non-binding scalars (`sensitivity`, `invert_y`, `enabled`, etc.) are always preserved.
pub fn apply_controls_profile_to_doc(
    doc: &mut IniDocument,
    profile: &str,
) -> Result<&'static str, String> {
    let p = profile.trim().to_ascii_lowercase();
    match p.as_str() {
        "classic" => {
            doc.remove_controls_keys(CONTROLS_BINDING_KEY_NAMES);
            for &(k, v) in CLASSIC_CONTROLS_PRESET {
                doc.set_controls(k, v);
            }
            doc.set_controls("profile", "classic");
            Ok("classic")
        }
        "modern" => {
            doc.remove_controls_keys(CONTROLS_BINDING_KEY_NAMES);
            doc.set_controls("profile", "modern");
            Ok("modern")
        }
        "custom" => {
            materialize_classic_for_custom_edit(doc);
            doc.set_controls("profile", "custom");
            Ok("custom")
        }
        other => Err(format!(
            "Unknown controls profile '{other}' (expected 'classic', 'modern', or 'custom')."
        )),
    }
}

/// Switches `controls.ini` to `classic`, `modern`, or `custom` atomically.
pub fn apply_controls_profile(
    controls_path: &Path,
    profile: &str,
    larp_running: bool,
) -> Result<(), String> {
    ensure_write_unlocked(larp_running)?;
    let mut doc = if controls_path.is_file() {
        let bytes = fs::read(controls_path)
            .map_err(|e| format!("Failed reading {}: {e}", controls_path.display()))?;
        IniDocument::parse_plain(&decode_ini_bytes(&bytes))
    } else {
        IniDocument::parse_plain("")
    };
    apply_controls_profile_to_doc(&mut doc, profile)?;
    atomic_write(controls_path, doc.to_text().as_bytes())
}

fn validate_ini_token(kind: &str, s: &str) -> Result<(), String> {
    if s.contains('\r') || s.contains('\n') || s.contains('\0') {
        return Err(format!(
            "Invalid INI {kind}: CR, LF, and NUL characters are not allowed."
        ));
    }
    Ok(())
}

pub fn save_settings_patch(
    settings_path: Option<&Path>,
    menu_path: Option<&Path>,
    controls_path: Option<&Path>,
    patch: &SettingsPatch,
    _larp_running: bool,
) -> Result<AllSettingsSnapshot, String> {

    for (k, v) in patch
        .settings
        .iter()
        .chain(patch.layer.iter())
        .chain(patch.menu.iter())
        .chain(patch.controls.iter())
    {
        validate_ini_token("key", k)?;
        validate_ini_token("value", v)?;
    }

    // Phase 1: Read, validate, and stage ALL 3 INI files in memory before touching disk.
    // Any validation or path error on any file aborts before any atomic_write occurs.
    let mut staged: Vec<(&Path, String)> = Vec::with_capacity(3);

    // 1. settings.ini (settings + [layer])
    if !patch.settings.is_empty() || !patch.layer.is_empty() {
        let path = settings_path
            .ok_or_else(|| "settings.ini path is not resolved (configure Game and Data folders).".to_owned())?;
        let mut doc = if path.is_file() {
            let bytes = fs::read(path)
                .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            IniDocument::parse_settings(&decode_ini_bytes(&bytes))
        } else {
            IniDocument::parse_settings("")
        };
        // Auto-scrub any legacy corrupt display-label values on explicit write (M1).
        let _ = scrub_invalid_settings_doc(&mut doc);

        for (k, v) in &patch.settings {
            let canonical = schema::renamed_key(k).unwrap_or(k.as_str());
            let validated = schema::validate_setting_value(canonical, v)?;
            let sec = section_for_settings_key(canonical);
            doc.set(canonical, &validated, Some(sec));
        }
        for (k, v) in &patch.layer {
            if !LAYER_KEYS.contains(&k.as_str()) {
                return Err(format!("Unknown [layer] key '{k}'."));
            }
            let trimmed = v.trim();
            if k == "keep_graphics_pipelines" {
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
                    doc.remove(k);
                } else if trimmed == "on" {
                    doc.set(k, "on", Some("layer"));
                } else {
                    return Err(format!(
                        "Invalid value '{trimmed}' for [layer] keep_graphics_pipelines (engine only accepts exact 'on' or empty/removed)."
                    ));
                }
            } else if trimmed.is_empty() {
                doc.remove(k);
            } else {
                doc.set(k, trimmed, Some("layer"));
            }
        }
        staged.push((path, doc.to_text()));
    }

    // 2. menu_style.ini
    if !patch.menu.is_empty() {
        let path = menu_path
            .ok_or_else(|| "menu_style.ini path is not resolved (configure Game and Data folders).".to_owned())?;
        let mut map = if path.is_file() {
            let bytes = fs::read(path)
                .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            parse_menu_style(&decode_ini_bytes(&bytes))
        } else {
            BTreeMap::new()
        };
        for (k, v) in &patch.menu {
            let trimmed = v.trim();
            if k == "stream_budget" {
                match validate_stream_budget(trimmed)? {
                    Some(mib) => {
                        map.insert(k.clone(), mib);
                    }
                    None => {
                        map.remove(k);
                    }
                }
            } else if trimmed.is_empty()
                || (k == "card_budget" && (trimmed == "0" || trimmed.eq_ignore_ascii_case("default")))
            {
                map.remove(k);
            } else {
                map.insert(k.clone(), trimmed.to_owned());
            }
        }
        staged.push((path, format_menu_style(&map)));
    }

    // 3. controls.ini
    if !patch.controls.is_empty() {
        let path = controls_path
            .ok_or_else(|| "controls.ini path is not resolved.".to_owned())?;
        let mut doc = if path.is_file() {
            let bytes = fs::read(path)
                .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
            IniDocument::parse_plain(&decode_ini_bytes(&bytes))
        } else {
            IniDocument::parse_plain("")
        };
        // Validate and apply requested controls profile (`classic`, `modern`, `custom`) 1:1 with mouse.rs (M3).
        let profile_req = patch
            .controls
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("profile"))
            .map(|(_, v)| v.trim().to_ascii_lowercase());
        let edits_binding = patch
            .controls
            .keys()
            .any(|k| canonical_controls_binding_group(k).is_some());
        if let Some(ref prof) = profile_req
            && !prof.is_empty()
        {
            apply_controls_profile_to_doc(&mut doc, prof)?;
        } else if edits_binding {
            materialize_classic_for_custom_edit(&mut doc);
            doc.set_controls("profile", "custom");
        }
        for (k, v) in &patch.controls {
            if k.eq_ignore_ascii_case("profile")
                && profile_req.as_deref().is_some_and(|p| !p.is_empty())
            {
                continue;
            }
            if let Some((canon, all_spellings)) = canonical_controls_binding_group(k) {
                let trimmed = v.trim();
                let losing: Vec<&str> = all_spellings
                    .iter()
                    .copied()
                    .filter(|&s| s != canon)
                    .collect();
                if !losing.is_empty() {
                    doc.remove_controls_keys(&losing);
                }
                if trimmed.is_empty() {
                    doc.remove_controls_keys(&[canon]);
                } else {
                    doc.set_controls(canon, trimmed);
                }
            } else {
                let lower_k = k.trim().to_ascii_lowercase();
                match validate_and_normalize_controls_scalar(&lower_k, v)? {
                    Some(normalized) => doc.set_controls(&lower_k, &normalized),
                    None => doc.remove_controls_keys(&[k.as_str()]),
                }
            }
        }
        staged.push((path, doc.to_text()));
    }

    // Phase 2: All 3 files validated cleanly; commit atomically.
    for (path, text) in staged {
        atomic_write(path, text.as_bytes())?;
    }

    load_all_settings(settings_path, menu_path, controls_path)
}

/// Exports the current `settings.ini` text to a user-chosen destination file.
pub fn export_settings_ini(settings_path: &Path, dest_path: &Path) -> Result<(), String> {
    let text = if settings_path.is_file() {
        let bytes = fs::read(settings_path)
            .map_err(|e| format!("Failed reading {}: {e}", settings_path.display()))?;
        decode_ini_bytes(&bytes)
    } else {
        "[picture]\n".to_owned()
    };
    atomic_write(dest_path, text.as_bytes())
}

/// Validates an external `settings.ini` against `SETTINGS` / `RENAMED_KEYS` / `LAYER_KEYS`
/// and applies validated keys into the active `settings.ini` atomically.
pub fn import_settings_ini(
    source_path: &Path,
    settings_path: &Path,
    larp_running: bool,
) -> Result<Vec<String>, String> {
    ensure_write_unlocked(larp_running)?;
    let bytes = fs::read(source_path)
        .map_err(|e| format!("Failed reading {}: {e}", source_path.display()))?;
    let text = decode_ini_bytes(&bytes);
    let parsed = IniDocument::parse_settings(&text);

    let mut patch = SettingsPatch::default();
    let mut warnings = Vec::new();
    for (k, v) in parsed.to_map() {
        if LAYER_KEYS.contains(&k.as_str()) {
            let trimmed = v.trim();
            if k == "keep_graphics_pipelines" {
                if trimmed == "on" {
                    patch.layer.insert(k, "on".to_owned());
                } else if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
                    patch.layer.insert(k, String::new());
                } else {
                    warnings.push(format!(
                        "Ignored invalid [layer] keep_graphics_pipelines value '{trimmed}' (engine only accepts exact 'on')."
                    ));
                }
            } else {
                patch.layer.insert(k, v);
            }
            continue;
        }
        let canonical = schema::renamed_key(&k).unwrap_or(k.as_str());
        if schema::find_setting(canonical).is_none() {
            warnings.push(format!("Ignored unknown setting key '{k}'."));
            continue;
        }
        match schema::validate_setting_value(canonical, &v) {
            Ok(normalized) => {
                patch.settings.insert(canonical.to_owned(), normalized);
            }
            Err(_) => {
                warnings.push(format!("Ignored invalid value '{v}' for '{canonical}'."));
            }
        }
    }

    if patch.settings.is_empty() && patch.layer.is_empty() {
        return Err("No valid settings entries found in the imported file.".to_owned());
    }

    save_settings_patch(Some(settings_path), None, None, &patch, larp_running)?;
    Ok(warnings)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PresetId {
    B580Smooth,
    Recommended,
    Low,
    Medium,
    High,
    Ultra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetDiffRow {
    pub file: String,
    pub key: String,
    pub current: String,
    pub target: String,
    pub when: String,
}

fn vendor_upscaler(vendor: GpuVendor, xess_sr_installed: bool) -> &'static str {
    match vendor {
        GpuVendor::Intel => {
            if xess_sr_installed {
                "xess"
            } else {
                "fsr"
            }
        }
        GpuVendor::Nvidia => "dlss",
        GpuVendor::Amd | GpuVendor::Unknown => "fsr",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VramTier {
    /// 6 GB GPUs (`1..=6656` MiB): strictest texture reduction, FG off.
    Vram6Gb,
    /// 8 GB GPUs (`6657..=9216` MiB) or unknown VRAM (`0` MiB, fail-closed).
    Vram8GbOrUnknown,
    /// > 9216 MiB (10 GB / 12 GB / 16 GB+ GPUs).
    High,
}

fn is_uma_adapter(hw: &HardwareInfo) -> bool {
    hw.is_uma
        || (hw.vram_mb > 0
            && hw.vram_mb < 1024
            && (hw.local_budget_mb > hw.vram_mb.saturating_mul(2) || hw.total_ram_mb >= 8192))
}

fn effective_vram_mb(hw: &HardwareInfo) -> u64 {
    if is_uma_adapter(hw) {
        if hw.local_budget_mb > 0 {
            hw.local_budget_mb
        } else if hw.total_ram_mb > 0 {
            hw.total_ram_mb / 2
        } else {
            0
        }
    } else {
        hw.vram_mb
    }
}

fn vram_tier(hw: &HardwareInfo) -> VramTier {
    let mem_mb = effective_vram_mb(hw);
    if mem_mb == 0 {
        VramTier::Vram8GbOrUnknown
    } else if mem_mb <= 6656 {
        VramTier::Vram6Gb
    } else if mem_mb <= 9216 {
        VramTier::Vram8GbOrUnknown
    } else {
        VramTier::High
    }
}

fn is_low_ram(hw: &HardwareInfo) -> bool {
    hw.total_ram_mb > 0 && hw.total_ram_mb <= 18_432
}

fn safe_texture_detail(hw: &HardwareInfo) -> &'static str {
    let base = match vram_tier(hw) {
        VramTier::Vram6Gb => "2 levels down",
        VramTier::Vram8GbOrUnknown => "1 level down",
        VramTier::High => "full",
    };
    if base == "full" && (is_low_ram(hw) || effective_vram_mb(hw) <= 10_752) {
        "1 level down"
    } else {
        base
    }
}

fn texture_drop_rank(v: &str) -> u8 {
    match v {
        "2 levels down" => 2,
        "1 level down" => 1,
        _ => 0,
    }
}

/// Ensures `texture_detail` is never less safe (higher quality / lower drop) than `hw_ceiling`.
fn clamp_texture_detail<'a>(tier_val: &'a str, hw_ceiling: &'a str) -> &'a str {
    if texture_drop_rank(hw_ceiling) > texture_drop_rank(tier_val) {
        hw_ceiling
    } else {
        tier_val
    }
}

fn apply_shared_quality_tier(patch: &mut SettingsPatch, tier_id: &str) {
    if let Some(preset) = schema::find_quality_preset(tier_id) {
        for &(k, v) in preset.entries {
            patch.settings.insert(k.to_owned(), v.to_owned());
        }
    }
}

fn when_label_for(file: &str, key: &str) -> String {
    if file == "menu_style.ini" {
        return "start".to_owned();
    }
    match schema::find_setting(key).map(|s| SettingWhenDto::from(s.when)) {
        Some(SettingWhenDto::Now) => "now".to_owned(),
        Some(SettingWhenDto::Reset) => "reset".to_owned(),
        Some(SettingWhenDto::Start(_)) => "start".to_owned(),
        None => "start".to_owned(),
    }
}

/// Computes the exact target patch for one of the 5 shared AAA presets
/// (`Recommended`, `Low`, `Medium`, `High`, `Ultra`) backed by `raw::QUALITY_PRESETS`.
/// Never sets `frame_rate = "30"`, never writes `UNUSED_BY_TITLE_KEYS`, and respects
/// hardware ceilings (`safe_texture_detail`, `libxess.dll` SR gate, XeSS-FG gate, AMD Anti-Lag 2 off).
pub fn compute_preset_patch(
    id: PresetId,
    hw: &HardwareInfo,
    xess_sr_installed: bool,
    xess_fg_installed: bool,
) -> SettingsPatch {
    let mut patch = SettingsPatch::default();
    let upscaler = vendor_upscaler(hw.vendor, xess_sr_installed);
    let tier = vram_tier(hw);
    let tex_detail = safe_texture_detail(hw);

    match id {
        PresetId::B580Smooth => {
            // Dedicated B580 12 GB Smooth profile: Virage-proven +25.8% FPS trims
            // (GI=medium floor, 512x256 water reflections, water_reflection_ssr=off,
            // low volumetrics/grass/trees/tessellation/hair/local/soft shadows,
            // rt_dynamic_shadows/rt_lod_light_shadows off, Series S, uncapped stream_budget,
            // frame_rate=60 — never writes frame_rate=30 or UI display labels), plus
            // object_detail_distance=1 (prevents 5m LOD popping) and
            // directional_shadow_quality=medium (keeps outdoor sun shadows alive).
            apply_shared_quality_tier(&mut patch, "low");
            patch.settings.insert("global_illumination_quality".into(), "medium".into());
            patch.settings.insert("directional_shadow_quality".into(), "medium".into());
            patch.settings.insert("object_detail_distance".into(), "1".into());
            patch.settings.insert("water_reflection_res_x".into(), "512".into());
            patch.settings.insert("water_reflection_res_y".into(), "256".into());
            patch.settings.insert("water_reflection_ssr".into(), "off".into());
            patch.settings.insert("rt_dynamic_shadows".into(), "off".into());
            patch.settings.insert("rt_lod_light_shadows".into(), "off".into());
            patch.settings.insert("volumetrics_lighting_quality".into(), "low".into());
            patch.settings.insert("volumetrics_quality".into(), "low".into());
            patch.settings.insert("local_shadow_quality".into(), "low".into());
            patch.settings.insert("hair_simulation_quality".into(), "low".into());
            patch.settings.insert("hair_gpu_memory_budget".into(), "high".into());
            patch.settings.insert("shadow_soft_shadows".into(), "low".into());
            patch.settings.insert("grass_lod".into(), "0.5".into());
            patch.settings.insert("tree_quality".into(), "low".into());
            patch.settings.insert("tessellation".into(), "low".into());
            patch.settings.insert("motion_blur".into(), "off".into());
            patch.menu.insert("console".into(), "series-s".into());
            patch.menu.insert("stream_budget".into(), String::new());
            patch.settings.insert("texture_detail".into(), tex_detail.into());
            patch.settings.insert("upscaler".into(), upscaler.into());
            patch.settings.insert("upscaler_mode".into(), "balanced".into());
            patch.settings.insert("upscaler_sharpening".into(), "off".into());
            let fg_ok = hw.vendor == GpuVendor::Intel
                && xess_fg_installed
                && !is_uma_adapter(hw)
                && hw.vram_mb >= 9_500;
            patch.settings.insert(
                "frame_generator".into(),
                if fg_ok { "xess" } else { "default" }.into(),
            );
            patch.settings.insert(
                "frame_generation".into(),
                if fg_ok { "2x" } else { "off" }.into(),
            );
            patch.settings.insert("frame_rate".into(), "60".into());
        }
        PresetId::Recommended => {
            let is_alchemist =
                hw.vendor == GpuVendor::Intel && (hw.device_id & 0xff00) == 0x5600;
            if is_uma_adapter(hw) {
                // Integrated / UMA GPU (e.g. Intel Arc 130V/140V, Arc B390, Radeon 780M):
                // never tier a 128 MB BIOS reservation as a 6 GB discrete card.
                apply_shared_quality_tier(&mut patch, "low");
                patch.settings.insert("object_detail_distance".into(), "1".into());
                patch.settings.insert("directional_shadow_quality".into(), "medium".into());
                if hw.vendor == GpuVendor::Intel {
                    patch
                        .settings
                        .insert("global_illumination_quality".into(), "medium".into());
                }
                patch.settings.insert("motion_blur".into(), "off".into());
                patch.menu.insert("console".into(), "series-s".into());
                patch.settings.insert("upscaler".into(), upscaler.into());
                if is_low_ram(hw) {
                    // <= 18 GB laptop UMA (e.g. Arc 130V/140V 16 GB): avoid world-load WDDM resets.
                    patch.settings.insert("upscaler_mode".into(), "performance".into());
                    patch.settings.insert("texture_detail".into(), "2 levels down".into());
                    patch.settings.insert("hair_gpu_memory_budget".into(), "low".into());
                    patch.settings.insert("frame_generation".into(), "off".into());
                    patch.menu.insert("stream_budget".into(), "2560".into());
                } else {
                    // > 18 GB UMA (e.g. Arc B390 24–32 GB).
                    patch.settings.insert("upscaler_mode".into(), "balanced".into());
                    patch.settings.insert("texture_detail".into(), "1 level down".into());
                    patch.settings.insert("hair_gpu_memory_budget".into(), "medium".into());
                    patch.settings.insert(
                        "frame_generator".into(),
                        if hw.vendor == GpuVendor::Intel && xess_fg_installed {
                            "xess"
                        } else {
                            "default"
                        }
                        .into(),
                    );
                    patch.settings.insert(
                        "frame_generation".into(),
                        if hw.vendor == GpuVendor::Intel && xess_fg_installed {
                            "2x"
                        } else {
                            "off"
                        }
                        .into(),
                    );
                    patch.menu.insert("stream_budget".into(), String::new());
                }
            } else if is_alchemist {
                // Intel Arc Alchemist (Xe-HPG, 0x56xx: A580/A750 8 GB, A770 16 GB).
                apply_shared_quality_tier(&mut patch, "low");
                patch.settings.insert("global_illumination_quality".into(), "medium".into());
                patch.settings.insert("directional_shadow_quality".into(), "medium".into());
                patch.settings.insert("object_detail_distance".into(), "1".into());
                patch.settings.insert("motion_blur".into(), "off".into());
                patch.menu.insert("console".into(), "series-s".into());
                patch.menu.insert("stream_budget".into(), String::new());
                patch.settings.insert("upscaler".into(), upscaler.into());
                patch.settings.insert("upscaler_mode".into(), "balanced".into());
                patch.settings.insert("upscaler_sharpening".into(), "off".into());
                if hw.vram_mb >= 14_000 {
                    // A770 16 GB
                    patch.settings.insert("texture_detail".into(), tex_detail.into());
                    patch.settings.insert("hair_gpu_memory_budget".into(), "high".into());
                    patch.settings.insert(
                        "frame_generator".into(),
                        if xess_fg_installed { "xess" } else { "default" }.into(),
                    );
                    patch.settings.insert(
                        "frame_generation".into(),
                        if xess_fg_installed { "2x" } else { "off" }.into(),
                    );
                } else {
                    // A580 / A750 8 GB
                    patch.settings.insert("texture_detail".into(), "1 level down".into());
                    patch.settings.insert("hair_gpu_memory_budget".into(), "medium".into());
                    patch.settings.insert("rt_dynamic_shadows".into(), "off".into());
                    patch.settings.insert("rt_lod_light_shadows".into(), "off".into());
                    patch.settings.insert("frame_generator".into(), "default".into());
                    patch.settings.insert("frame_generation".into(), "off".into());
                }
            } else if hw.vendor == GpuVendor::Intel && hw.vram_mb >= 9_500 {
                // Intel Arc Battlemage >= 9.5 GiB (B570 10 GB / B580 12 GB): shared Low base
                // (keeps low grass/tessellation/trees) + Series-S-stable Medium lighting/GI/
                // shadows/volumetrics/water (1024x512 + SSR)/hair + object_detail_distance=1 +
                // rt_dynamic_shadows=on + Balanced upscaling with sharpening + Auto stream_budget
                // (keeps native 3977 MB pool) + XeSS gated on actual DLL presence.
                apply_shared_quality_tier(&mut patch, "low");
                patch.settings.insert("global_illumination_quality".into(), "medium".into());
                patch.settings.insert("directional_shadow_quality".into(), "medium".into());
                patch.settings.insert("local_shadow_quality".into(), "medium".into());
                patch.settings.insert("lighting_quality".into(), "medium".into());
                patch.settings.insert("reflection_quality".into(), "medium".into());
                patch.settings.insert("subsurface_scatter_quality".into(), "medium".into());
                patch.settings.insert("volumetrics_quality".into(), "medium".into());
                patch.settings.insert("volumetrics_lighting_quality".into(), "medium".into());
                patch.settings.insert("water_quality".into(), "medium".into());
                patch.settings.insert("water_lighting_quality".into(), "medium".into());
                patch.settings.insert("water_reflection_ssr".into(), "on".into());
                patch.settings.insert("hair_simulation_quality".into(), "medium".into());
                patch.settings.insert("hair_gpu_memory_budget".into(), "high".into());
                patch.settings.insert("shadow_soft_shadows".into(), "medium".into());
                patch.settings.insert("object_detail_distance".into(), "1".into());
                patch.settings.insert("rt_dynamic_shadows".into(), "on".into());
                patch.settings.insert("motion_blur".into(), "off".into());
                patch.settings.insert("water_reflection_res_x".into(), "1024".into());
                patch.settings.insert("water_reflection_res_y".into(), "512".into());
                patch.menu.insert("console".into(), "series-s".into());
                patch.menu.insert("stream_budget".into(), String::new());
                patch.settings.insert("texture_detail".into(), tex_detail.into());
                patch.settings.insert("upscaler".into(), upscaler.into());
                patch.settings.insert("upscaler_mode".into(), "balanced".into());
                patch.settings.insert("upscaler_sharpening".into(), "off".into());
                patch.settings.insert(
                    "frame_generator".into(),
                    if xess_fg_installed { "xess" } else { "default" }.into(),
                );
                patch.settings.insert(
                    "frame_generation".into(),
                    if xess_fg_installed { "2x" } else { "off" }.into(),
                );
            } else if tier == VramTier::Vram6Gb {
                // 6 GB (`<= 6656` MiB): shared Low base + 2 levels down + FG off.
                apply_shared_quality_tier(&mut patch, "low");
                patch.menu.insert("console".into(), "series-s".into());
                patch.menu.insert("stream_budget".into(), String::new());
                patch.settings.insert("texture_detail".into(), "2 levels down".into());
                patch.settings.insert("hair_gpu_memory_budget".into(), "low".into());
                patch.settings.insert("upscaler".into(), upscaler.into());
                patch.settings.insert("upscaler_mode".into(), "balanced".into());
                patch.settings.insert("frame_generation".into(), "off".into());
            } else if tier == VramTier::Vram8GbOrUnknown {
                // 8 GB (`6657..=9216` MiB) or unknown (`0` MiB fail-closed): shared Medium base + 1 level down + FG off.
                apply_shared_quality_tier(&mut patch, "medium");
                patch.menu.insert("console".into(), "series-s".into());
                patch.menu.insert("stream_budget".into(), String::new());
                patch.settings.insert("texture_detail".into(), "1 level down".into());
                patch.settings.insert("hair_gpu_memory_budget".into(), "medium".into());
                patch.settings.insert("upscaler".into(), upscaler.into());
                patch.settings.insert("upscaler_mode".into(), "balanced".into());
                patch.settings.insert("frame_generation".into(), "off".into());
            } else {
                // > 9216 MiB non-Intel: >= 15 GiB -> High + Series X + quality; else Medium + Series S + quality.
                if hw.vram_mb >= 15_000 {
                    apply_shared_quality_tier(&mut patch, "high");
                    patch.menu.insert("console".into(), "series-x".into());
                } else {
                    apply_shared_quality_tier(&mut patch, "medium");
                    patch.menu.insert("console".into(), "series-s".into());
                }
                patch.settings.insert(
                    "hair_gpu_memory_budget".into(),
                    if hw.vram_mb >= 9_500 { "high" } else { "medium" }.into(),
                );
                patch.menu.insert("stream_budget".into(), String::new());
                patch.settings.insert("upscaler".into(), upscaler.into());
                patch.settings.insert("upscaler_mode".into(), "quality".into());
                patch.settings.insert("texture_detail".into(), tex_detail.into());
            }
            patch.settings.insert("frame_rate".into(), "60".into());
        }
        PresetId::Low | PresetId::Medium | PresetId::High | PresetId::Ultra => {
            let tier_id = match id {
                PresetId::Low => "low",
                PresetId::Medium => "medium",
                PresetId::High => "high",
                PresetId::Ultra => "ultra",
                PresetId::B580Smooth | PresetId::Recommended => unreachable!(),
            };
            apply_shared_quality_tier(&mut patch, tier_id);
            let tier_tex = patch
                .settings
                .get("texture_detail")
                .map(String::as_str)
                .unwrap_or("full");
            let safe_tex = clamp_texture_detail(tier_tex, tex_detail).to_owned();
            patch.settings.insert("texture_detail".into(), safe_tex);
        }
    }

    // AMD Anti-Lag 2 must be off (#113).
    if hw.vendor == GpuVendor::Amd {
        patch.settings.insert("antilag2".into(), "off".into());
    }

    patch
}

pub fn preset_preview(
    id: PresetId,
    current: &AllSettingsSnapshot,
    hw: &HardwareInfo,
    xess_sr_installed: bool,
    xess_fg_installed: bool,
) -> Vec<PresetDiffRow> {
    let patch = compute_preset_patch(id, hw, xess_sr_installed, xess_fg_installed);
    let mut rows = Vec::new();

    for (key, target) in &patch.menu {
        let cur = current
            .menu
            .get(key)
            .cloned()
            .unwrap_or_else(|| {
                if key == "console" {
                    "series-x".to_owned()
                } else {
                    String::new()
                }
            });
        rows.push(PresetDiffRow {
            file: "menu_style.ini".to_owned(),
            key: key.clone(),
            current: cur,
            target: target.clone(),
            when: when_label_for("menu_style.ini", key),
        });
    }
    for (key, target) in &patch.settings {
        let cur = current
            .settings
            .get(key)
            .cloned()
            .unwrap_or_else(|| "default".to_owned());
        rows.push(PresetDiffRow {
            file: "settings.ini".to_owned(),
            key: key.clone(),
            current: cur,
            target: target.clone(),
            when: when_label_for("settings.ini", key),
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "larp-launcher-ini-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mock_hw(vendor: GpuVendor, vram_mb: u64) -> HardwareInfo {
        HardwareInfo {
            gpu_name: Some("Mock GPU".into()),
            vendor,
            vendor_id: match vendor {
                GpuVendor::Intel => 0x8086,
                GpuVendor::Nvidia => 0x10DE,
                GpuVendor::Amd => 0x1002,
                GpuVendor::Unknown => 0,
            },
            device_id: 0x1234,
            vram_mb,
            is_uma: false,
            local_budget_mb: 0,
            driver_version: "1.0".into(),
            rebar_status: "on".into(),
            logical_cores: 16,
            total_ram_mb: 32768,
            commit_limit_mb: 65536,
            os_version: "Windows 11".into(),
        }
    }

    #[test]
    fn settings_ini_quote_aware_comment_preserving_round_trip() {
        let dir = temp_dir("settings");
        let settings_path = dir.join("settings.ini");
        let initial = "\u{FEFF}; header comment\n[picture]\nupscaler = fsr ; keep inline\n\n[layer]\npipeline_cache_dir = \"D:\\My #1 Cache\\pso\" ; quoted hash\n";
        fs::write(&settings_path, initial).unwrap();

        let snap = load_all_settings(Some(&settings_path), None, None).unwrap();
        assert_eq!(snap.settings.get("upscaler").map(String::as_str), Some("fsr"));
        assert_eq!(
            snap.layer.get("pipeline_cache_dir").map(String::as_str),
            Some(r"D:\My #1 Cache\pso")
        );

        let mut patch = SettingsPatch::default();
        patch.settings.insert("upscaler".into(), "xess".into());
        patch
            .layer
            .insert("pipeline_cache_dir".into(), r"E:\Cache #2\pso".into());
        save_settings_patch(Some(&settings_path), None, None, &patch, false).unwrap();

        let raw = fs::read_to_string(&settings_path).unwrap();
        assert!(!raw.starts_with('\u{FEFF}'));
        assert!(raw.contains("; header comment"));
        assert!(raw.contains("upscaler = xess ; keep inline"));
        assert!(raw.contains("pipeline_cache_dir = \"E:\\Cache #2\\pso\" ; quoted hash"));

        let snap2 = load_all_settings(Some(&settings_path), None, None).unwrap();
        assert_eq!(
            snap2.layer.get("pipeline_cache_dir").map(String::as_str),
            Some(r"E:\Cache #2\pso")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_style_omits_uncapped_stream_budget_and_never_writes_zero() {
        let dir = temp_dir("menu");
        let menu_path = dir.join("menu_style.ini");
        fs::write(&menu_path, "console = series-s\nstream_budget = 3000\n").unwrap();

        let mut patch = SettingsPatch::default();
        patch.menu.insert("stream_budget".into(), String::new());
        patch.menu.insert("panel_color".into(), "emerald".into());
        save_settings_patch(None, Some(&menu_path), None, &patch, false).unwrap();

        let raw = fs::read_to_string(&menu_path).unwrap();
        assert!(raw.contains("console = series-s"));
        assert!(raw.contains("panel_color = emerald"));
        assert!(!raw.contains("stream_budget"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn controls_ini_decodes_utf16le_and_utf8_bom_and_preserves_comments() {
        let dir = temp_dir("controls");
        let controls_path = dir.join("controls.ini");

        // Write UTF-16LE with BOM
        let text = "; mouse comment\nsensitivity = 1.5 ; keep\ninvert_y = 0\n";
        let mut bytes = vec![0xFFu8, 0xFEu8];
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&controls_path, &bytes).unwrap();

        let snap = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(snap.controls.get("sensitivity").map(String::as_str), Some("1.5"));

        let mut patch = SettingsPatch::default();
        patch.controls.insert("sensitivity".into(), "2".into());
        save_settings_patch(None, None, Some(&controls_path), &patch, false).unwrap();

        let updated = fs::read_to_string(&controls_path).unwrap();
        assert!(updated.contains("; mouse comment"));
        assert!(updated.contains("sensitivity = 2 ; keep"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preset_preview_matches_b580_8gb_and_amd_rules() {
        let cur = AllSettingsSnapshot::default();
        fn get<'a>(rows: &'a [PresetDiffRow], k: &str) -> Option<&'a str> {
            rows.iter()
                .find(|r| r.key == k)
                .map(|r| r.target.as_str())
        }

        // B580 12 GB with XeSS SR + XeSS-FG installed
        let b580 = mock_hw(GpuVendor::Intel, 12288);
        let diff_fg = preset_preview(PresetId::Recommended, &cur, &b580, true, true);
        assert_eq!(get(&diff_fg, "console"), Some("series-s"));
        assert_eq!(get(&diff_fg, "stream_budget"), Some(""));
        assert_eq!(get(&diff_fg, "rt_dynamic_shadows"), Some("on"));
        assert_eq!(get(&diff_fg, "object_detail_distance"), Some("1"));
        assert_eq!(get(&diff_fg, "global_illumination_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "directional_shadow_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "local_shadow_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "lighting_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "reflection_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "subsurface_scatter_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "volumetrics_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "volumetrics_lighting_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "water_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "water_lighting_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "water_reflection_ssr"), Some("on"));
        assert_eq!(get(&diff_fg, "hair_simulation_quality"), Some("medium"));
        assert_eq!(get(&diff_fg, "hair_gpu_memory_budget"), Some("high"));
        assert_eq!(get(&diff_fg, "shadow_soft_shadows"), Some("medium"));
        assert_eq!(get(&diff_fg, "motion_blur"), Some("off"));
        assert_eq!(get(&diff_fg, "water_reflection_res_x"), Some("1024"));
        assert_eq!(get(&diff_fg, "water_reflection_res_y"), Some("512"));
        assert_eq!(get(&diff_fg, "upscaler"), Some("xess"));
        assert_eq!(get(&diff_fg, "upscaler_mode"), Some("balanced"));
        assert_eq!(get(&diff_fg, "upscaler_sharpening"), Some("off"));
        assert_eq!(get(&diff_fg, "frame_generator"), Some("xess"));
        assert_eq!(get(&diff_fg, "frame_generation"), Some("2x"));
        assert_eq!(get(&diff_fg, "texture_detail"), Some("full"));
        assert_eq!(get(&diff_fg, "frame_rate"), Some("60"));

        // B570 10 GB (10074 MiB, 32 GB RAM) drops texture_detail to 1 level down
        let b570 = mock_hw(GpuVendor::Intel, 10_074);
        let diff_b570 = preset_preview(PresetId::Recommended, &cur, &b570, true, true);
        assert_eq!(get(&diff_b570, "console"), Some("series-s"));
        assert_eq!(get(&diff_b570, "rt_dynamic_shadows"), Some("on"));
        assert_eq!(get(&diff_b570, "object_detail_distance"), Some("1"));
        assert_eq!(get(&diff_b570, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&diff_b570, "water_quality"), Some("medium"));
        assert_eq!(get(&diff_b570, "water_lighting_quality"), Some("medium"));
        assert_eq!(get(&diff_b570, "water_reflection_ssr"), Some("on"));
        assert_eq!(get(&diff_b570, "hair_simulation_quality"), Some("medium"));
        assert_eq!(get(&diff_b570, "hair_gpu_memory_budget"), Some("high"));
        assert_eq!(get(&diff_b570, "shadow_soft_shadows"), Some("medium"));
        assert_eq!(get(&diff_b570, "motion_blur"), Some("off"));
        assert_eq!(get(&diff_b570, "upscaler"), Some("xess"));
        assert_eq!(get(&diff_b570, "upscaler_mode"), Some("balanced"));
        assert_eq!(get(&diff_b570, "upscaler_sharpening"), Some("off"));

        // Intel Arc Alchemist A750 (8 GB, 0x56a1) & A770 (16 GB, 0x56a0)
        let mut a750 = mock_hw(GpuVendor::Intel, 8192);
        a750.device_id = 0x56a1;
        let diff_a750 = preset_preview(PresetId::Recommended, &cur, &a750, true, true);
        assert_eq!(get(&diff_a750, "console"), Some("series-s"));
        assert_eq!(get(&diff_a750, "global_illumination_quality"), Some("medium"));
        assert_eq!(get(&diff_a750, "directional_shadow_quality"), Some("medium"));
        assert_eq!(get(&diff_a750, "object_detail_distance"), Some("1"));
        assert_eq!(get(&diff_a750, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&diff_a750, "hair_gpu_memory_budget"), Some("medium"));
        assert_eq!(get(&diff_a750, "rt_dynamic_shadows"), Some("off"));
        assert_eq!(get(&diff_a750, "rt_lod_light_shadows"), Some("off"));
        assert_eq!(get(&diff_a750, "frame_generator"), Some("default"));
        assert_eq!(get(&diff_a750, "frame_generation"), Some("off"));
        assert_eq!(get(&diff_a750, "upscaler_mode"), Some("balanced"));
        assert_eq!(get(&diff_a750, "upscaler_sharpening"), Some("off"));
        assert_eq!(get(&diff_a750, "frame_rate"), Some("60"));

        let mut a770 = mock_hw(GpuVendor::Intel, 16384);
        a770.device_id = 0x56a0;
        let diff_a770 = preset_preview(PresetId::Recommended, &cur, &a770, true, true);
        assert_eq!(get(&diff_a770, "console"), Some("series-s"));
        assert_eq!(get(&diff_a770, "texture_detail"), Some("full"));
        assert_eq!(get(&diff_a770, "hair_gpu_memory_budget"), Some("high"));
        assert_eq!(get(&diff_a770, "upscaler_sharpening"), Some("off"));
        assert_eq!(get(&diff_a770, "frame_generator"), Some("xess"));
        assert_eq!(get(&diff_a770, "frame_generation"), Some("2x"));
        assert_eq!(get(&diff_a770, "object_detail_distance"), Some("1"));
        assert_eq!(get(&diff_a770, "directional_shadow_quality"), Some("medium"));
        let diff_a770_nofg = preset_preview(PresetId::Recommended, &cur, &a770, true, false);
        assert_eq!(get(&diff_a770_nofg, "frame_generator"), Some("default"));
        assert_eq!(get(&diff_a770_nofg, "frame_generation"), Some("off"));

        // B580 12 GB without libxess.dll (SR absent) and without XeSS-FG DLLs -> falls back to fsr + fg off
        let diff_nosdk = preset_preview(PresetId::Recommended, &cur, &b580, false, false);
        assert_eq!(get(&diff_nosdk, "upscaler"), Some("fsr"));
        assert_eq!(get(&diff_nosdk, "frame_generator"), Some("default"));
        assert_eq!(get(&diff_nosdk, "frame_generation"), Some("off"));
        assert_eq!(get(&diff_nosdk, "stream_budget"), Some(""));

        // 8 GB NVIDIA GPU -> Series S, auto stream_budget (""), texture_detail 1 level down, dlss, FG off
        let nv8 = mock_hw(GpuVendor::Nvidia, 8192);
        let diff_nv8 = preset_preview(PresetId::Recommended, &cur, &nv8, false, false);
        assert_eq!(get(&diff_nv8, "console"), Some("series-s"));
        assert_eq!(get(&diff_nv8, "stream_budget"), Some(""));
        assert_eq!(get(&diff_nv8, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&diff_nv8, "hair_gpu_memory_budget"), Some("medium"));
        assert_eq!(get(&diff_nv8, "frame_generation"), Some("off"));
        assert_eq!(get(&diff_nv8, "upscaler"), Some("dlss"));

        // AMD 16 GB GPU -> high + series-x + quality + fsr + antilag2 = off (#113)
        let amd = mock_hw(GpuVendor::Amd, 16384);
        let diff_amd = preset_preview(PresetId::Recommended, &cur, &amd, false, false);
        assert_eq!(get(&diff_amd, "console"), Some("series-x"));
        assert_eq!(get(&diff_amd, "upscaler_mode"), Some("quality"));
        assert_eq!(get(&diff_amd, "antilag2"), Some("off"));
        assert_eq!(get(&diff_amd, "upscaler"), Some("fsr"));
        assert_eq!(get(&diff_amd, "global_illumination_quality"), Some("high"));
        assert_eq!(get(&diff_amd, "hair_gpu_memory_budget"), Some("high"));
    }

    #[test]
    fn b580_smooth_preset_enforces_exact_settings_ini_contract() {
        let cur = AllSettingsSnapshot::default();
        let b580 = mock_hw(GpuVendor::Intel, 12288);
        let patch = compute_preset_patch(PresetId::B580Smooth, &b580, true, true);
        let expected = [
            ("global_illumination_quality", "medium"),
            ("directional_shadow_quality", "medium"),
            ("object_detail_distance", "1"),
            ("water_reflection_res_x", "512"),
            ("water_reflection_res_y", "256"),
            ("water_reflection_ssr", "off"),
            ("rt_dynamic_shadows", "off"),
            ("rt_lod_light_shadows", "off"),
            ("volumetrics_lighting_quality", "low"),
            ("volumetrics_quality", "low"),
            ("local_shadow_quality", "low"),
            ("hair_simulation_quality", "low"),
            ("hair_gpu_memory_budget", "high"),
            ("shadow_soft_shadows", "low"),
            ("grass_lod", "0.5"),
            ("tree_quality", "low"),
            ("tessellation", "low"),
            ("frame_rate", "60"),
            ("upscaler", "xess"),
            ("upscaler_mode", "balanced"),
            ("upscaler_sharpening", "off"),
            ("frame_generator", "xess"),
            ("frame_generation", "2x"),
        ];
        for (k, v) in expected {
            assert_eq!(
                patch.settings.get(k).map(String::as_str),
                Some(v),
                "B580Smooth key {k} mismatch"
            );
        }
        assert_eq!(patch.menu.get("console").map(String::as_str), Some("series-s"));
        assert_eq!(patch.menu.get("stream_budget").map(String::as_str), Some(""));
        assert_ne!(patch.settings.get("frame_rate").map(String::as_str), Some("30"));
        for (k, v) in &patch.settings {
            assert!(
                !schema::raw::is_unused_by_title(k),
                "B580Smooth wrote unused key {k}"
            );
            assert!(
                schema::validate_setting_value(k, v).is_ok(),
                "B580Smooth wrote invalid value {k}={v}"
            );
        }

        // Write round-trip through save_settings_patch produces clean INI on disk
        let dir = temp_dir("b580-smooth-write");
        let s_path = dir.join("settings.ini");
        let m_path = dir.join("menu_style.ini");
        let snap = save_settings_patch(Some(&s_path), Some(&m_path), None, &patch, false)
            .expect("save succeeds");
        assert_eq!(
            snap.settings.get("global_illumination_quality").map(String::as_str),
            Some("medium")
        );
        assert_eq!(
            snap.settings.get("water_reflection_res_x").map(String::as_str),
            Some("512")
        );
        assert_eq!(snap.menu.get("stream_budget"), None);
        let raw_ini = fs::read_to_string(&s_path).unwrap();
        assert!(!raw_ini.contains("frame_rate = 30"));
        assert!(!raw_ini.contains("B580 12 GB Smooth"));
        let diff = preset_preview(PresetId::B580Smooth, &cur, &b580, false, false);
        assert!(diff.iter().any(|r| r.key == "upscaler" && r.target == "fsr"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hair_budget_and_sharpening_defaults_scale_by_gpu_class() {
        // B580 12 GB: high hair budget, sharpening off (both Recommended and B580Smooth)
        let b580 = mock_hw(GpuVendor::Intel, 12_288);
        let rec_b580 = compute_preset_patch(PresetId::Recommended, &b580, true, true);
        assert_eq!(rec_b580.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("high"));
        assert_eq!(rec_b580.settings.get("upscaler_sharpening").map(String::as_str), Some("off"));
        assert_eq!(rec_b580.menu.get("stream_budget").map(String::as_str), Some(""));
        assert_ne!(rec_b580.settings.get("frame_rate").map(String::as_str), Some("30"));

        let smooth_b580 = compute_preset_patch(PresetId::B580Smooth, &b580, true, true);
        assert_eq!(smooth_b580.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("high"));
        assert_eq!(smooth_b580.settings.get("upscaler_sharpening").map(String::as_str), Some("off"));

        // A750 8 GB: medium hair budget, sharpening off
        let mut a750 = mock_hw(GpuVendor::Intel, 8_192);
        a750.device_id = 0x56a1;
        let rec_a750 = compute_preset_patch(PresetId::Recommended, &a750, true, false);
        assert_eq!(rec_a750.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("medium"));
        assert_eq!(rec_a750.settings.get("upscaler_sharpening").map(String::as_str), Some("off"));

        // 6 GB discrete: low hair budget
        let nv6 = mock_hw(GpuVendor::Nvidia, 6_144);
        let rec_nv6 = compute_preset_patch(PresetId::Recommended, &nv6, false, false);
        assert_eq!(rec_nv6.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("low"));

        // Low-RAM UMA (<= 18 GB): low hair budget; > 18 GB UMA: medium hair budget
        let mut uma16 = mock_hw(GpuVendor::Intel, 128);
        uma16.is_uma = true;
        uma16.local_budget_mb = 8_192;
        uma16.total_ram_mb = 16_384;
        let rec_uma16 = compute_preset_patch(PresetId::Recommended, &uma16, true, false);
        assert_eq!(rec_uma16.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("low"));

        let mut uma24 = uma16.clone();
        uma24.total_ram_mb = 24_576;
        uma24.local_budget_mb = 12_288;
        let rec_uma24 = compute_preset_patch(PresetId::Recommended, &uma24, true, false);
        assert_eq!(rec_uma24.settings.get("hair_gpu_memory_budget").map(String::as_str), Some("medium"));
    }

    #[test]
    fn b580_smooth_gates_xess_fg_to_9_5gb_discrete_intel_only() {
        // 8 GB Arc A750 (discrete Intel < 9.5 GiB): must keep FG off and generator default.
        let mut a750 = mock_hw(GpuVendor::Intel, 8192);
        a750.device_id = 0x56a1;
        let patch_a750 = compute_preset_patch(PresetId::B580Smooth, &a750, true, true);
        assert_eq!(
            patch_a750.settings.get("frame_generator").map(String::as_str),
            Some("default")
        );
        assert_eq!(
            patch_a750.settings.get("frame_generation").map(String::as_str),
            Some("off")
        );
        assert_eq!(
            patch_a750.settings.get("texture_detail").map(String::as_str),
            Some("1 level down")
        );
        assert_eq!(patch_a750.menu.get("stream_budget").map(String::as_str), Some(""));

        // Intel UMA adapter (e.g. Arc 140V / B390 even with large shared budget): must keep FG off.
        let mut uma = mock_hw(GpuVendor::Intel, 128);
        uma.is_uma = true;
        uma.local_budget_mb = 12_288;
        uma.total_ram_mb = 32_768;
        let patch_uma = compute_preset_patch(PresetId::B580Smooth, &uma, true, true);
        assert_eq!(
            patch_uma.settings.get("frame_generator").map(String::as_str),
            Some("default")
        );
        assert_eq!(
            patch_uma.settings.get("frame_generation").map(String::as_str),
            Some("off")
        );

        // Even if a UMA driver reports >= 9.5 GB vram_mb, is_uma_adapter still gates FG off.
        let mut uma_high_vram = mock_hw(GpuVendor::Intel, 12_288);
        uma_high_vram.is_uma = true;
        let patch_uma_high = compute_preset_patch(PresetId::B580Smooth, &uma_high_vram, true, true);
        assert_eq!(
            patch_uma_high.settings.get("frame_generator").map(String::as_str),
            Some("default")
        );
        assert_eq!(
            patch_uma_high.settings.get("frame_generation").map(String::as_str),
            Some("off")
        );

        // Discrete 12 GB Arc B580 still gets XeSS 2x FG and auto stream_budget.
        let b580 = mock_hw(GpuVendor::Intel, 12_288);
        let patch_b580 = compute_preset_patch(PresetId::B580Smooth, &b580, true, true);
        assert_eq!(
            patch_b580.settings.get("frame_generator").map(String::as_str),
            Some("xess")
        );
        assert_eq!(
            patch_b580.settings.get("frame_generation").map(String::as_str),
            Some("2x")
        );
        assert_eq!(patch_b580.menu.get("stream_budget").map(String::as_str), Some(""));
    }

    #[test]
    fn preset_hardening_6gb_8gb_unknown_vram_and_16gb_ram_guard() {
        let cur = AllSettingsSnapshot::default();
        fn get<'a>(rows: &'a [PresetDiffRow], k: &str) -> Option<&'a str> {
            rows.iter()
                .find(|r| r.key == k)
                .map(|r| r.target.as_str())
        }

        let mut uma = mock_hw(GpuVendor::Intel, 8192);
        uma.is_uma = true;
        uma.total_ram_mb = 18432;
        let safe = preset_preview(PresetId::Recommended, &cur, &uma, true, true);
        assert_eq!(get(&safe, "stream_budget"), Some("2560"));

        // vram_mb == 0 fails closed to 8 GB conservative tier (never uncapped full textures)
        let unknown_vram = mock_hw(GpuVendor::Nvidia, 0);
        let diff_zero = preset_preview(PresetId::Recommended, &cur, &unknown_vram, true, true);
        assert_eq!(get(&diff_zero, "console"), Some("series-s"));
        assert_eq!(get(&diff_zero, "stream_budget"), Some(""));
        assert_eq!(get(&diff_zero, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&diff_zero, "frame_generation"), Some("off"));

        // 6 GB GPU (<= 6656 MiB) -> low base, 2 levels down, auto stream_budget, FG off
        let gpu6 = mock_hw(GpuVendor::Nvidia, 6144);
        let diff_6gb = preset_preview(PresetId::Recommended, &cur, &gpu6, true, true);
        assert_eq!(get(&diff_6gb, "console"), Some("series-s"));
        assert_eq!(get(&diff_6gb, "stream_budget"), Some(""));
        assert_eq!(get(&diff_6gb, "texture_detail"), Some("2 levels down"));
        assert_eq!(get(&diff_6gb, "frame_generation"), Some("off"));
        assert_eq!(get(&diff_6gb, "lighting_quality"), Some("low"));

        // 8 GB GPU (6657..=9216 MiB) -> 1 level down, auto stream_budget, FG off
        let gpu8 = mock_hw(GpuVendor::Amd, 8192);
        let diff_8gb = preset_preview(PresetId::Recommended, &cur, &gpu8, true, true);
        assert_eq!(get(&diff_8gb, "stream_budget"), Some(""));
        assert_eq!(get(&diff_8gb, "texture_detail"), Some("1 level down"));
        assert_eq!(get(&diff_8gb, "frame_generation"), Some("off"));

        // 16 GB system RAM (<= 18_432 MiB) caps even a 12 GB / 16 GB GPU to at most "1 level down"
        let mut b580_16gb_ram = mock_hw(GpuVendor::Intel, 12288);
        b580_16gb_ram.total_ram_mb = 16384;
        let diff_b580_ram = preset_preview(PresetId::Recommended, &cur, &b580_16gb_ram, true, true);
        assert_eq!(get(&diff_b580_ram, "texture_detail"), Some("1 level down"));

        let mut high_vram_16gb_ram = mock_hw(GpuVendor::Nvidia, 16384);
        high_vram_16gb_ram.total_ram_mb = 18432;
        let diff_hi_ram = preset_preview(PresetId::Recommended, &cur, &high_vram_16gb_ram, true, true);
        assert_eq!(get(&diff_hi_ram, "texture_detail"), Some("1 level down"));

        // 6 GB GPU + 16 GB RAM keeps strictest "2 levels down" even on High / Ultra
        let mut gpu6_16gb_ram = mock_hw(GpuVendor::Nvidia, 6144);
        gpu6_16gb_ram.total_ram_mb = 16384;
        for preset in [PresetId::Recommended, PresetId::Low, PresetId::Medium, PresetId::High, PresetId::Ultra] {
            let rows = preset_preview(preset, &cur, &gpu6_16gb_ram, false, false);
            assert_eq!(get(&rows, "texture_detail"), Some("2 levels down"));
        }
    }

    #[test]
    fn all_five_presets_pass_invariants_and_schema_validation() {
        let hardware_cases = [
            mock_hw(GpuVendor::Intel, 9_800),
            mock_hw(GpuVendor::Intel, 12288),
            mock_hw(GpuVendor::Nvidia, 6144),
            mock_hw(GpuVendor::Nvidia, 8192),
            mock_hw(GpuVendor::Nvidia, 12288),
            mock_hw(GpuVendor::Nvidia, 16384),
            mock_hw(GpuVendor::Amd, 16384),
            mock_hw(GpuVendor::Unknown, 0),
        ];
        for hw in &hardware_cases {
            for xess_sr in [false, true] {
                for xess_fg in [false, true] {
                    for preset in [
                        PresetId::Recommended,
                        PresetId::Low,
                        PresetId::Medium,
                        PresetId::High,
                        PresetId::Ultra,
                    ] {
                        let patch = compute_preset_patch(preset, hw, xess_sr, xess_fg);
                        assert!(
                            !patch.settings.is_empty(),
                            "{preset:?} must populate settings"
                        );
                        // Zero frame_rate = "30", and Recommended always unlocks frame_rate = "60"
                        assert_ne!(
                            patch.settings.get("frame_rate").map(String::as_str),
                            Some("30"),
                            "{preset:?} must never force frame_rate=30"
                        );
                        if preset == PresetId::Recommended {
                            assert_eq!(
                                patch.settings.get("frame_rate").map(String::as_str),
                                Some("60"),
                                "Recommended must always set frame_rate=60 for {hw:?}"
                            );
                        }
                        // Zero UNUSED_BY_TITLE_KEYS
                        for key in schema::raw::UNUSED_BY_TITLE_KEYS {
                            assert!(
                                !patch.settings.contains_key(*key),
                                "{preset:?} must not write dead key {key}"
                            );
                        }
                        // Safety bounds: rt_local_shadows <= low, global_illumination_quality in [medium, high]
                        if let Some(rt) = patch.settings.get("rt_local_shadows") {
                            assert!(
                                matches!(rt.as_str(), "off" | "low"),
                                "{preset:?} violated rt_local_shadows <= low: {rt}"
                            );
                        }
                        if let Some(gi) = patch.settings.get("global_illumination_quality") {
                            assert!(
                                matches!(gi.as_str(), "medium" | "high"),
                                "{preset:?} violated global_illumination_quality in [medium, high]: {gi}"
                            );
                        }
                        // Every setting value must pass schema::validate_setting_value
                        for (k, v) in &patch.settings {
                            schema::validate_setting_value(k, v).unwrap_or_else(|e| {
                                panic!("{preset:?} emitted invalid {k}={v}: {e}")
                            });
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn m1_save_rejects_display_labels_and_scrubs_legacy_corrupt_ini() {
        let dir = temp_dir("m1-scrub");
        let settings_path = dir.join("settings.ini");

        // Pre-populate corrupt display-label values written by older launcher versions
        fs::write(
            &settings_path,
            "[picture]\nexposure = 0.0 EV\nhdr_paper_white = 150 nits\nfov_third_on_foot = the title's own\nupscaler = xess\n",
        )
        .unwrap();

        // Attempting to save a display label fails cleanly
        let mut bad = SettingsPatch::default();
        bad.settings.insert("exposure".into(), "0.0 EV".into());
        assert!(save_settings_patch(Some(&settings_path), None, None, &bad, false).is_err());

        let mut bad_fov = SettingsPatch::default();
        bad_fov
            .settings
            .insert("fov_third_on_foot".into(), "the title's own".into());
        assert!(save_settings_patch(Some(&settings_path), None, None, &bad_fov, false).is_err());

        // Auto-scrub replaces corrupt display labels with "default" while preserving valid entries
        let scrubbed = scrub_settings_ini(&settings_path, false).unwrap();
        assert!(scrubbed.contains(&"exposure".to_owned()));
        assert!(scrubbed.contains(&"hdr_paper_white".to_owned()));
        assert!(scrubbed.contains(&"fov_third_on_foot".to_owned()));

        let snap = load_all_settings(Some(&settings_path), None, None).unwrap();
        assert_eq!(snap.settings.get("exposure").map(String::as_str), Some("default"));
        assert_eq!(
            snap.settings.get("hdr_paper_white").map(String::as_str),
            Some("default")
        );
        assert_eq!(
            snap.settings.get("fov_third_on_foot").map(String::as_str),
            Some("default")
        );
        assert_eq!(snap.settings.get("upscaler").map(String::as_str), Some("xess"));

        // Saving "default" and valid wire values works
        let mut good = SettingsPatch::default();
        good.settings.insert("exposure".into(), "0.5".into());
        good.settings.insert("upscaler".into(), "default".into());
        let snap2 = save_settings_patch(Some(&settings_path), None, None, &good, false).unwrap();
        assert_eq!(snap2.settings.get("exposure").map(String::as_str), Some("+0.5"));
        assert_eq!(snap2.settings.get("upscaler").map(String::as_str), Some("default"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3_controls_profile_switch_rewrites_bindings_and_preserves_scalars() {
        let dir = temp_dir("m3-profile");
        let controls_path = dir.join("controls.ini");
        fs::write(
            &controls_path,
            "# user header\nenabled = 1\nsensitivity = 1.75 ; keep scalar\ninvert_y = 1\nmove_up = I\nsprint = K\na = J\n",
        )
        .unwrap();

        // Switch to classic -> strips old bindings (including alias `a`), writes CLASSIC_CONTROLS_PRESET, keeps scalars
        apply_controls_profile(&controls_path, "classic", false).unwrap();
        let snap_classic = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(snap_classic.controls.get("profile").map(String::as_str), Some("classic"));
        assert_eq!(snap_classic.controls.get("sensitivity").map(String::as_str), Some("1.75"));
        assert_eq!(snap_classic.controls.get("invert_y").map(String::as_str), Some("1"));
        assert_eq!(snap_classic.controls.get("enabled").map(String::as_str), Some("1"));
        assert!(!snap_classic.controls.contains_key("a"));
        for &(k, v) in CLASSIC_CONTROLS_PRESET {
            assert_eq!(
                snap_classic.controls.get(k).map(String::as_str),
                Some(v),
                "classic preset mismatch for {k}"
            );
        }

        // Switch to modern -> strips all binding keys, keeps scalars, sets profile = modern
        apply_controls_profile(&controls_path, "modern", false).unwrap();
        let snap_modern = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(snap_modern.controls.get("profile").map(String::as_str), Some("modern"));
        assert_eq!(snap_modern.controls.get("sensitivity").map(String::as_str), Some("1.75"));
        assert_eq!(snap_modern.controls.get("invert_y").map(String::as_str), Some("1"));
        assert!(!snap_modern.controls.contains_key("move_up"));
        assert!(!snap_modern.controls.contains_key("sprint"));
        assert!(!snap_modern.controls.contains_key("flight_fire"));

        // Switch to custom -> updates only profile = custom, preserves bindings & scalars
        let mut custom_edit = SettingsPatch::default();
        custom_edit.controls.insert("move_up".into(), "T".into());
        save_settings_patch(None, None, Some(&controls_path), &custom_edit, false).unwrap();
        apply_controls_profile(&controls_path, "custom", false).unwrap();
        let snap_custom = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(snap_custom.controls.get("profile").map(String::as_str), Some("custom"));
        assert_eq!(snap_custom.controls.get("move_up").map(String::as_str), Some("T"));
        assert_eq!(snap_custom.controls.get("sensitivity").map(String::as_str), Some("1.75"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn m4_controls_ini_strips_inline_comments_and_reads_case_insensitively() {
        let dir = temp_dir("m4-controls");
        let controls_path = dir.join("controls.ini");
        fs::write(
            &controls_path,
            "Sensitivity = 2.25 ; inline semicolon\nMOVE_UP = W # inline hash\nProfile = CLASSIC ; preset\n",
        )
        .unwrap();

        let snap = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(snap.controls.get("sensitivity").map(String::as_str), Some("2.25"));
        assert_eq!(snap.controls.get("move_up").map(String::as_str), Some("W"));
        assert_eq!(snap.controls.get("profile").map(String::as_str), Some("CLASSIC"));

        let mut patch = SettingsPatch::default();
        patch.controls.insert("sensitivity".into(), "1.5".into());
        save_settings_patch(None, None, Some(&controls_path), &patch, false).unwrap();
        let raw = fs::read_to_string(&controls_path).unwrap();
        assert!(raw.contains("sensitivity = 1.5 ; inline semicolon"));
        assert_eq!(
            raw.lines().filter(|l| l.to_ascii_lowercase().contains("sensitivity")).count(),
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn m6_keep_graphics_pipelines_requires_exact_on_or_removed() {
        let dir = temp_dir("m6-layer");
        let settings_path = dir.join("settings.ini");

        // Reject "1" and "true"
        for bad_val in ["1", "true", "ON", "yes"] {
            let mut bad = SettingsPatch::default();
            bad.layer
                .insert("keep_graphics_pipelines".into(), bad_val.into());
            assert!(
                save_settings_patch(Some(&settings_path), None, None, &bad, false).is_err(),
                "must reject keep_graphics_pipelines={bad_val}"
            );
        }

        // Exact "on" succeeds
        let mut on = SettingsPatch::default();
        on.layer
            .insert("keep_graphics_pipelines".into(), "on".into());
        let snap = save_settings_patch(Some(&settings_path), None, None, &on, false).unwrap();
        assert_eq!(
            snap.layer.get("keep_graphics_pipelines").map(String::as_str),
            Some("on")
        );

        // Blank removes the key
        let mut off = SettingsPatch::default();
        off.layer
            .insert("keep_graphics_pipelines".into(), String::new());
        let snap2 = save_settings_patch(Some(&settings_path), None, None, &off, false).unwrap();
        assert!(!snap2.layer.contains_key("keep_graphics_pipelines"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn m7_import_tolerates_engine_aliases_and_custom_stream_budget_validation() {
        let dir = temp_dir("m7-budget");
        let src_path = dir.join("import.ini");
        let dst_path = dir.join("settings.ini");
        let menu_path = dir.join("menu_style.ini");

        fs::write(
            &src_path,
            "[picture]\nresolution = 1440p\nexposure = 0.5\nframe_generator = auto\nupscaler = XeSS\n",
        )
        .unwrap();

        let warnings = import_settings_ini(&src_path, &dst_path, false).unwrap();
        assert!(warnings.is_empty(), "expected 0 warnings, got {warnings:?}");
        let snap = load_all_settings(Some(&dst_path), None, None).unwrap();
        assert_eq!(snap.settings.get("resolution").map(String::as_str), Some("2560x1440"));
        assert_eq!(snap.settings.get("exposure").map(String::as_str), Some("+0.5"));
        assert_eq!(
            snap.settings.get("frame_generator").map(String::as_str),
            Some("default")
        );
        assert_eq!(snap.settings.get("upscaler").map(String::as_str), Some("xess"));

        // Custom stream_budget validation: 3400 writes "3400", "0" / blank removes key, out-of-range errors
        let mut p3400 = SettingsPatch::default();
        p3400.menu.insert("stream_budget".into(), "3400".into());
        let snap_m = save_settings_patch(None, Some(&menu_path), None, &p3400, false).unwrap();
        assert_eq!(snap_m.menu.get("stream_budget").map(String::as_str), Some("3400"));

        let mut p0 = SettingsPatch::default();
        p0.menu.insert("stream_budget".into(), "0".into());
        let snap_m0 = save_settings_patch(None, Some(&menu_path), None, &p0, false).unwrap();
        assert!(!snap_m0.menu.contains_key("stream_budget"));

        let mut p_bad = SettingsPatch::default();
        p_bad.menu.insert("stream_budget".into(), "2000000".into());
        assert!(save_settings_patch(None, Some(&menu_path), None, &p_bad, false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn d4_write_lock_refuses_writes_while_larp_is_running() {
        let dir = temp_dir("lock");
        let settings_path = dir.join("settings.ini");
        let source_path = dir.join("import.ini");
        let controls_path = dir.join("controls.ini");
        fs::write(&source_path, "upscaler = xess\n").unwrap();

        let err = ensure_write_unlocked(true).expect_err("bulk/repair lock must refuse while running");
        assert!(err.contains("locked"));

        let hard_err = ensure_patch_write_unlocked(true)
            .expect_err("hard lock must refuse writes during warm/benchmark");
        assert!(hard_err.contains("locked"));
        assert!(ensure_patch_write_unlocked(false).is_ok());

        let profile_err = apply_controls_profile(&controls_path, "classic", true)
            .expect_err("bulk controls profile overwrite must refuse while running");
        assert!(profile_err.contains("locked"));
        assert!(!controls_path.exists());

        let import_err = import_settings_ini(&source_path, &settings_path, true)
            .expect_err("bulk settings import must refuse while running");
        assert!(import_err.contains("locked"));
        assert!(!settings_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn l5_save_settings_patch_allowed_while_larp_running_preserves_other_keys() {
        let dir = temp_dir("l5_patch_running");
        let settings_path = dir.join("settings.ini");
        let controls_path = dir.join("controls.ini");
        fs::write(
            &settings_path,
            "[picture]\nupscaler = fsr\nframe_rate = 60\nmotion_blur = off\n",
        )
        .unwrap();

        let mut patch = SettingsPatch::default();
        patch.settings.insert("language".into(), "de".into());
        patch.settings.insert("upscaler".into(), "xess".into());

        let snap = save_settings_patch(Some(&settings_path), None, None, &patch, true)
            .expect("targeted save_settings_patch must succeed while larp.exe is running");
        assert_eq!(snap.settings.get("language").map(String::as_str), Some("de"));
        assert_eq!(snap.settings.get("upscaler").map(String::as_str), Some("xess"));
        assert_eq!(snap.settings.get("frame_rate").map(String::as_str), Some("60"));
        assert_eq!(snap.settings.get("motion_blur").map(String::as_str), Some("off"));

        // Bulk/repair locks remain enforced while larp.exe is running.
        assert!(ensure_write_unlocked(true).is_err());
        assert!(apply_controls_profile(&controls_path, "modern", true).is_err());
        assert!(!controls_path.exists());
        assert!(ensure_patch_write_unlocked(true).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uma_igpu_128mb_scales_by_ram_and_prevents_wddm_reset() {
        // 16 GB laptop UMA (Arc 130V) -> performance, 2 levels down, FG off, stream_budget=2560
        let mut uma16 = mock_hw(GpuVendor::Intel, 128);
        uma16.gpu_name = Some("Intel(R) Arc(TM) 130V GPU".into());
        uma16.is_uma = true;
        uma16.local_budget_mb = 8382;
        uma16.total_ram_mb = 16384;

        assert_eq!(vram_tier(&uma16), VramTier::Vram8GbOrUnknown);
        assert_eq!(safe_texture_detail(&uma16), "1 level down");

        let patch = compute_preset_patch(PresetId::Recommended, &uma16, true, true);
        assert_eq!(
            patch.settings.get("global_illumination_quality").map(String::as_str),
            Some("medium")
        );
        assert_eq!(
            patch.settings.get("directional_shadow_quality").map(String::as_str),
            Some("medium")
        );
        assert_eq!(
            patch.settings.get("object_detail_distance").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            patch.settings.get("texture_detail").map(String::as_str),
            Some("2 levels down")
        );
        assert_eq!(patch.settings.get("upscaler").map(String::as_str), Some("xess"));
        assert_eq!(patch.settings.get("upscaler_mode").map(String::as_str), Some("performance"));
        assert_eq!(patch.settings.get("frame_generation").map(String::as_str), Some("off"));
        assert_eq!(patch.settings.get("motion_blur").map(String::as_str), Some("off"));
        assert_eq!(patch.settings.get("frame_rate").map(String::as_str), Some("60"));
        assert_eq!(patch.menu.get("console").map(String::as_str), Some("series-s"));
        assert_eq!(patch.menu.get("stream_budget").map(String::as_str), Some("2560"));

        // 24 GB+ UMA (Arc B390) -> balanced, 1 level down, XeSS 2x FG when DLLs installed, Auto stream_budget
        let mut uma24 = mock_hw(GpuVendor::Intel, 128);
        uma24.gpu_name = Some("Intel(R) Arc(TM) B390 GPU".into());
        uma24.is_uma = true;
        uma24.local_budget_mb = 12288;
        uma24.total_ram_mb = 24576;

        let patch24 = compute_preset_patch(PresetId::Recommended, &uma24, true, true);
        assert_eq!(patch24.settings.get("upscaler_mode").map(String::as_str), Some("balanced"));
        assert_eq!(patch24.settings.get("texture_detail").map(String::as_str), Some("1 level down"));
        assert_eq!(patch24.settings.get("frame_generator").map(String::as_str), Some("xess"));
        assert_eq!(patch24.settings.get("frame_generation").map(String::as_str), Some("2x"));
        assert_eq!(patch24.settings.get("object_detail_distance").map(String::as_str), Some("1"));
        assert_eq!(patch24.settings.get("directional_shadow_quality").map(String::as_str), Some("medium"));
        assert_eq!(patch24.menu.get("stream_budget").map(String::as_str), Some(""));

        let patch24_nofg = compute_preset_patch(PresetId::Recommended, &uma24, true, false);
        assert_eq!(patch24_nofg.settings.get("frame_generator").map(String::as_str), Some("default"));
        assert_eq!(patch24_nofg.settings.get("frame_generation").map(String::as_str), Some("off"));
    }

    #[test]
    fn failed_menu_validation_leaves_settings_ini_byte_identical() {
        let dir = temp_dir("tx-fail");
        let settings_path = dir.join("settings.ini");
        let menu_path = dir.join("menu_style.ini");
        let controls_path = dir.join("controls.ini");

        let orig_settings = b"; keep header\n[picture]\nupscaler = fsr\nframe_rate = 60\n";
        let orig_menu = b"console = series-x\n";
        let orig_controls = b"profile = modern\nsensitivity = 1.0\n";
        fs::write(&settings_path, orig_settings).unwrap();
        fs::write(&menu_path, orig_menu).unwrap();
        fs::write(&controls_path, orig_controls).unwrap();

        // 1. Valid settings.ini change + invalid menu_style.ini stream_budget -> zero disk writes
        let mut bad_menu = SettingsPatch::default();
        bad_menu.settings.insert("upscaler".into(), "xess".into());
        bad_menu.menu.insert("stream_budget".into(), "2000000".into());
        let err = save_settings_patch(
            Some(&settings_path),
            Some(&menu_path),
            Some(&controls_path),
            &bad_menu,
            false,
        )
        .expect_err("out-of-range stream_budget must fail");
        assert!(err.contains("stream_budget"), "{err}");
        assert_eq!(fs::read(&settings_path).unwrap(), orig_settings);
        assert_eq!(fs::read(&menu_path).unwrap(), orig_menu);
        assert_eq!(fs::read(&controls_path).unwrap(), orig_controls);

        // 2. Valid settings.ini + valid menu_style.ini + invalid controls.ini profile -> zero disk writes
        let mut bad_controls = SettingsPatch::default();
        bad_controls.settings.insert("upscaler".into(), "xess".into());
        bad_controls.menu.insert("console".into(), "series-s".into());
        bad_controls.controls.insert("profile".into(), "bogus".into());
        let err2 = save_settings_patch(
            Some(&settings_path),
            Some(&menu_path),
            Some(&controls_path),
            &bad_controls,
            false,
        )
        .expect_err("unknown controls profile must fail");
        assert!(err2.contains("Unknown controls profile"), "{err2}");
        assert_eq!(fs::read(&settings_path).unwrap(), orig_settings);
        assert_eq!(fs::read(&menu_path).unwrap(), orig_menu);
        assert_eq!(fs::read(&controls_path).unwrap(), orig_controls);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_all_settings_never_writes_disk() {
        let dir = temp_dir("read-only");
        let settings_path = dir.join("settings.ini");
        let menu_path = dir.join("menu_style.ini");
        let controls_path = dir.join("controls.ini");

        // Populate legacy/corrupt display labels that an older scrub-on-read would have rewritten.
        let orig_settings =
            b"[picture]\nexposure = 0.0 EV\nhdr_paper_white = 150 nits\nfov_third_on_foot = the title's own\nupscaler = xess\n";
        let orig_menu = b"console = series-s\n";
        let orig_controls = b"profile = modern\n";
        fs::write(&settings_path, orig_settings).unwrap();
        fs::write(&menu_path, orig_menu).unwrap();
        fs::write(&controls_path, orig_controls).unwrap();

        let snap = load_all_settings(
            Some(&settings_path),
            Some(&menu_path),
            Some(&controls_path),
        )
        .unwrap();
        assert_eq!(snap.settings.get("upscaler").map(String::as_str), Some("xess"));
        assert_eq!(
            snap.settings.get("exposure").map(String::as_str),
            Some("0.0 EV"),
            "load_all_settings must read verbatim without scrubbing on disk"
        );
        assert_eq!(fs::read(&settings_path).unwrap(), orig_settings);
        assert_eq!(fs::read(&menu_path).unwrap(), orig_menu);
        assert_eq!(fs::read(&controls_path).unwrap(), orig_controls);

        // Ensure no stray temp files were created in the directory.
        let mut entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["controls.ini", "menu_style.ini", "settings.ini"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_ui_contains_no_stale_3400_b580_guidance() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("src-tauri parent")
            .join("src");
        assert!(src_dir.is_dir(), "expected launcher src dir at {}", src_dir.display());
        let mut stack = vec![src_dir];
        let mut hits = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("ts" | "tsx" | "js" | "jsx" | "css" | "html")
                ) {
                    let body = fs::read_to_string(&path).unwrap();
                    if body.contains("3400") {
                        hits.push(path.display().to_string());
                    }
                }
            }
        }
        assert!(
            hits.is_empty(),
            "stale 3400 MiB B580 guidance must not remain in apps/larp-launcher/src/: {hits:?}"
        );
    }

    #[test]
    fn first_edit_on_fresh_or_implicit_classic_materializes_classic_and_keyboard_driving() {
        let dir = temp_dir("classic_mat");
        let controls_path = dir.join("controls.ini");
        // Fresh/implicit Classic with only sensitivity set and no bindings/keyboard_driving.
        fs::write(&controls_path, "sensitivity = 1.5\n# keep comment\nunknown_opt = xyz\n").unwrap();

        let initial = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(initial.controls_effective_profile, "classic");
        assert!(initial.controls_effective_keyboard_driving);

        let mut patch = SettingsPatch::default();
        patch.controls.insert("view".to_owned(), "N".to_owned());
        patch.controls.insert("profile".to_owned(), "custom".to_owned());

        let after = save_settings_patch(None, None, Some(&controls_path), &patch, false).unwrap();
        assert_eq!(after.controls.get("profile").map(String::as_str), Some("custom"));
        assert_eq!(after.controls.get("view").map(String::as_str), Some("N"));
        assert_eq!(after.controls.get("sprint").map(String::as_str), Some("SPACE"));
        assert_eq!(after.controls.get("crouch").map(String::as_str), Some("SHIFT"));
        assert_eq!(after.controls.get("enter_vehicle").map(String::as_str), Some("F, E"));
        assert_eq!(after.controls.get("keyboard_driving").map(String::as_str), Some("1"));
        assert_eq!(after.controls.get("sensitivity").map(String::as_str), Some("1.5"));
        assert_eq!(after.controls.get("unknown_opt").map(String::as_str), Some("xyz"));
        assert!(after.controls_effective_keyboard_driving);
        assert_eq!(after.controls_effective_profile, "custom");

        let raw = fs::read_to_string(&controls_path).unwrap();
        assert!(raw.contains("# keep comment"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_write_removes_losing_spellings_and_reads_runtime_priority() {
        let dir = temp_dir("alias_write");
        let controls_path = dir.join("controls.ini");
        fs::write(
            &controls_path,
            "profile = custom\nmenu = Esc ; keep menu comment\nstart = N\nview = V\nback = B\nselect = S\nflight_fire = Space\nflightfire = F\nflight_gear = G\nflightgear = H\n",
        )
        .unwrap();

        let mut patch = SettingsPatch::default();
        patch.controls.insert("start".to_owned(), "K".to_owned());
        patch.controls.insert("select".to_owned(), "none".to_owned());
        patch.controls.insert("flightfire".to_owned(), "Num0".to_owned());
        patch.controls.insert("flightgear".to_owned(), "J".to_owned());

        let snap = save_settings_patch(None, None, Some(&controls_path), &patch, false).unwrap();
        assert_eq!(snap.controls.get("menu").map(String::as_str), Some("K"));
        assert!(!snap.controls.contains_key("start"));
        assert_eq!(snap.controls.get("view").map(String::as_str), Some("none"));
        assert!(!snap.controls.contains_key("back"));
        assert!(!snap.controls.contains_key("select"));
        assert_eq!(snap.controls.get("flight_fire").map(String::as_str), Some("Num0"));
        assert!(!snap.controls.contains_key("flightfire"));
        assert_eq!(snap.controls.get("flight_gear").map(String::as_str), Some("J"));
        assert!(!snap.controls.contains_key("flightgear"));

        let raw = fs::read_to_string(&controls_path).unwrap();
        assert!(raw.contains("; keep menu comment"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scalar_clamping_bool_normalization_and_effective_profile_inference() {
        let dir = temp_dir("scalar_clamp");
        let controls_path = dir.join("controls.ini");

        // profile = default => modern, bare sprint=N => custom
        let mut map_default = BTreeMap::new();
        map_default.insert("profile".to_owned(), "default".to_owned());
        assert_eq!(resolve_controls_profile(&map_default), "modern");
        assert!(!resolve_controls_keyboard_driving(&map_default, "modern"));

        let mut map_bare_edit = BTreeMap::new();
        map_bare_edit.insert("sprint".to_owned(), "N".to_owned());
        assert_eq!(resolve_controls_profile(&map_bare_edit), "custom");

        // Scalar clamping and 0/1 bool normalization (rejecting "yes")
        let mut bad_bool = SettingsPatch::default();
        bad_bool.controls.insert("keyboard_driving".to_owned(), "yes".to_owned());
        assert!(save_settings_patch(None, None, Some(&controls_path), &bad_bool, false).is_err());

        let mut patch = SettingsPatch::default();
        patch.controls.insert("sensitivity".to_owned(), "0.001".to_owned());
        patch.controls.insert("ads_sensitivity".to_owned(), "9".to_owned());
        patch.controls.insert("walk_scale".to_owned(), "0.02".to_owned());
        patch.controls.insert("stick_drag_range".to_owned(), "99999".to_owned());
        patch.controls.insert("keyboard_driving".to_owned(), "true".to_owned());
        patch.controls.insert("lmb_melee".to_owned(), "off".to_owned());

        let snap = save_settings_patch(None, None, Some(&controls_path), &patch, false).unwrap();
        assert_eq!(snap.controls.get("sensitivity").map(String::as_str), Some("0.01"));
        assert_eq!(snap.controls.get("ads_sensitivity").map(String::as_str), Some("2"));
        assert_eq!(snap.controls.get("walk_scale").map(String::as_str), Some("0.1"));
        assert_eq!(snap.controls.get("stick_drag_range").map(String::as_str), Some("5000"));
        assert_eq!(snap.controls.get("keyboard_driving").map(String::as_str), Some("1"));
        assert_eq!(snap.controls.get("lmb_melee").map(String::as_str), Some("0"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ini_patch_rejects_cr_lf_and_nul_in_keys_and_values() {
        let dir = temp_dir("ini_crlf_nul");
        let settings_path = dir.join("settings.ini");
        let menu_path = dir.join("menu_style.ini");
        let controls_path = dir.join("controls.ini");

        for bad in ["a\nb", "a\rb", "a\0b"] {
            let mut p_menu_val = SettingsPatch::default();
            p_menu_val.menu.insert("card_budget".to_owned(), bad.to_owned());
            assert!(
                save_settings_patch(
                    Some(&settings_path),
                    Some(&menu_path),
                    Some(&controls_path),
                    &p_menu_val,
                    false
                )
                .is_err()
            );

            let mut p_menu_key = SettingsPatch::default();
            p_menu_key.menu.insert(bad.to_owned(), "100".to_owned());
            assert!(
                save_settings_patch(
                    Some(&settings_path),
                    Some(&menu_path),
                    Some(&controls_path),
                    &p_menu_key,
                    false
                )
                .is_err()
            );

            let mut p_ctrl_val = SettingsPatch::default();
            p_ctrl_val.controls.insert("sprint".to_owned(), bad.to_owned());
            assert!(
                save_settings_patch(
                    Some(&settings_path),
                    Some(&menu_path),
                    Some(&controls_path),
                    &p_ctrl_val,
                    false
                )
                .is_err()
            );

            let mut p_set_val = SettingsPatch::default();
            p_set_val.settings.insert("language".to_owned(), bad.to_owned());
            assert!(
                save_settings_patch(
                    Some(&settings_path),
                    Some(&menu_path),
                    Some(&controls_path),
                    &p_set_val,
                    false
                )
                .is_err()
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_44_controls_ini_keys_round_trip_without_dropping() {
        let dir = temp_dir("all_44_controls");
        let controls_path = dir.join("controls.ini");

        let all_44: &[(&str, &str)] = &[
            ("move_up", "W"),
            ("move_down", "S"),
            ("move_left", "A"),
            ("move_right", "D"),
            ("sprint", "SHIFT"),
            ("jump", "SPACE"),
            ("reload", "R"),
            ("enter_vehicle", "F"),
            ("interact", "E"),
            ("weapon_wheel", "TAB"),
            ("cover", "Q"),
            ("crouch", "CTRL"),
            ("look_behind", "C"),
            ("focus", "CAPSLOCK"),
            ("menu", "ESC"),
            ("view", "V"),
            ("dpad_up", "UP"),
            ("dpad_down", "DOWN"),
            ("dpad_left", "LEFT"),
            ("dpad_right", "RIGHT"),
            ("shoot_key", "X"),
            ("aim_key", "Z"),
            ("handbrake", "SPACE"),
            ("right_stick_mouse", "ALT"),
            ("right_stick_up", "I"),
            ("right_stick_down", "K"),
            ("right_stick_left", "J"),
            ("right_stick_right", "L"),
            ("walk", "CAPSLOCK"),
            ("horn", "G"),
            ("radio_wheel", "Q"),
            ("headlights", "H"),
            ("left_stick_drag", "MOUSE4"),
            ("right_stick_drag", "R, MOUSE5"),
            ("flight_throttle_up", "W, NUMADD"),
            ("flight_throttle_down", "S, NUMSUBTRACT"),
            ("flight_yaw_left", "A, NUM7"),
            ("flight_yaw_right", "D, NUM9"),
            ("flight_pitch_down", "I, NUM8"),
            ("flight_pitch_up", "K, NUM5"),
            ("flight_roll_left", "J, NUM4"),
            ("flight_roll_right", "L, NUM6"),
            ("flight_fire", "SPACE, NUM0"),
            ("flight_gear", "G"),
        ];
        assert_eq!(all_44.len(), 44);

        let mut seed = String::from("profile = custom\n# keep comment\n");
        for &(k, v) in all_44 {
            seed.push_str(&format!("{k} = {v}\n"));
        }
        fs::write(&controls_path, &seed).unwrap();

        let loaded = load_all_settings(None, None, Some(&controls_path)).unwrap();
        for &(k, v) in all_44 {
            assert_eq!(
                loaded.controls.get(k).map(String::as_str),
                Some(v),
                "initial load missing/corrupted {k}"
            );
        }

        // Editing one aircraft axis preserves all other 43 keys and comments.
        let mut edit = SettingsPatch::default();
        edit.controls.insert("flight_pitch_down".to_owned(), "U, NUM8".to_owned());
        let saved = save_settings_patch(None, None, Some(&controls_path), &edit, false).unwrap();
        for &(k, v) in all_44 {
            let expected = if k == "flight_pitch_down" { "U, NUM8" } else { v };
            assert_eq!(
                saved.controls.get(k).map(String::as_str),
                Some(expected),
                "round-trip after edit missing/corrupted {k}"
            );
        }
        let raw = fs::read_to_string(&controls_path).unwrap();
        assert!(raw.contains("# keep comment"));

        // Resetting to Classic writes every Classic preset key cleanly (all 10 flight_* included).
        apply_controls_profile(&controls_path, "classic", false).unwrap();
        let classic = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(classic.controls_effective_profile, "classic");
        for &(k, v) in CLASSIC_CONTROLS_PRESET {
            assert_eq!(
                classic.controls.get(k).map(String::as_str),
                Some(v),
                "classic reset mismatch for {k}"
            );
        }

        // Resetting to Modern strips custom bindings and resolves to modern.
        apply_controls_profile(&controls_path, "modern", false).unwrap();
        let modern = load_all_settings(None, None, Some(&controls_path)).unwrap();
        assert_eq!(modern.controls_effective_profile, "modern");
        for &(k, _) in all_44 {
            assert!(!modern.controls.contains_key(k), "modern reset left {k}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
