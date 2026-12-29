//! Opt-in automated benchmark route runner (`LARP_BENCH_ROUTE=<path>`).
//!
//! Strictly disabled when `LARP_BENCH_ROUTE` is unset or empty: zero hooks
//! installed, zero allocations, and zero per-frame work. Supports both simple
//! zone/path route JSON files and `kelvaroq-virage-tracks` (`virage-reference.json`)
//! routes without external dependencies or VISE plugins.
//!
//! Deterministic settle/hold/fly benchmark runner wired into the title's
//! `PLAYER_PED_ID` script handler strictly when `LARP_BENCH_ROUTE` is set.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Default frame count for `LARP_BENCH_SHOTS=burst`.
pub const DEFAULT_BURST_FRAMES: u8 = 8;
/// Upper cap on consecutive frames captured per zone burst.
pub const MAX_BURST_FRAMES: u8 = 16;

/// Screenshot capture mode parsed from `LARP_BENCH_SHOTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchShots {
    /// Disabled (perf runs): zero captures regardless of route JSON `burst_frames`.
    Off,
    /// Enabled (`1`/`on`/`true`/`yes`): uses route/zone `burst_frames` (default `1`).
    RouteDefault,
    /// Explicit burst (`burst` -> `8`, or decimal `n >= 2` clamped to `MAX_BURST_FRAMES`).
    Burst(u8),
}

/// Runtime configuration parsed from `LARP_BENCH_ROUTE`, `LARP_BENCH_SHOTS`,
/// `LARP_BENCH_SHOTS_DIR`, and `LARP_BENCH_OUT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BenchConfig {
    pub route_path: PathBuf,
    pub shots: bool,
    pub shot_mode: BenchShots,
    pub shots_dir: Option<PathBuf>,
    pub out_path: Option<PathBuf>,
}

/// Parses `LARP_BENCH_SHOTS` fail-closed into [`BenchShots`].
pub fn parse_shots_mode(value: Option<&OsStr>) -> BenchShots {
    let Some(raw) = value.and_then(OsStr::to_str).map(str::trim) else {
        return BenchShots::Off;
    };
    if raw.is_empty() {
        return BenchShots::Off;
    }
    match raw.to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => BenchShots::Off,
        "1" | "on" | "true" | "yes" => BenchShots::RouteDefault,
        "burst" => BenchShots::Burst(DEFAULT_BURST_FRAMES),
        other => match other.parse::<u32>() {
            Ok(0) => BenchShots::Off,
            Ok(1) => BenchShots::RouteDefault,
            Ok(n) => BenchShots::Burst(n.min(u32::from(MAX_BURST_FRAMES)) as u8),
            Err(_) => BenchShots::Off,
        },
    }
}

fn parse_optional_path(value: Option<&OsStr>) -> Option<PathBuf> {
    value
        .and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Pure env-var parser so disabled-by-default invariance is directly unit-testable.
pub fn parse_config(route: Option<&OsStr>, shots: Option<&OsStr>) -> Option<BenchConfig> {
    parse_config_with_paths(route, shots, None, None)
}

/// Full env-var parser including optional `LARP_BENCH_SHOTS_DIR` and `LARP_BENCH_OUT`.
pub fn parse_config_with_paths(
    route: Option<&OsStr>,
    shots: Option<&OsStr>,
    shots_dir: Option<&OsStr>,
    out_path: Option<&OsStr>,
) -> Option<BenchConfig> {
    let route_path = parse_optional_path(route)?;
    let shot_mode = parse_shots_mode(shots);
    Some(BenchConfig {
        route_path,
        shots: shot_mode != BenchShots::Off,
        shot_mode,
        shots_dir: parse_optional_path(shots_dir),
        out_path: parse_optional_path(out_path),
    })
}

/// Reads `LARP_BENCH_*`; returns `None` when `LARP_BENCH_ROUTE` is unset or empty.
pub fn config_from_env() -> Option<BenchConfig> {
    parse_config_with_paths(
        std::env::var_os("LARP_BENCH_ROUTE").as_deref(),
        std::env::var_os("LARP_BENCH_SHOTS").as_deref(),
        std::env::var_os("LARP_BENCH_SHOTS_DIR").as_deref(),
        std::env::var_os("LARP_BENCH_OUT").as_deref(),
    )
}

/// Sanitizes a zone or route name for safe, deterministic filenames.
pub fn sanitize_filename_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { "zone".to_owned() } else { out }
}

/// Builds a sanitized per-zone screenshot filename (e.g. `01-island-road.png`).
pub fn zone_shot_filename(zone_index_1based: usize, zone_name: &str) -> String {
    format!("{zone_index_1based:02}-{}.png", sanitize_filename_segment(zone_name))
}

/// Builds a sanitized per-zone screenshot or burst frame filename
/// (`01-island-road.png` when `burst_count <= 1`, `01-island-road_f00.png` when `burst_count > 1`).
pub fn zone_burst_filename(
    zone_index_1based: usize,
    zone_name: &str,
    frame_idx: u8,
    burst_count: u8,
) -> String {
    if burst_count <= 1 {
        zone_shot_filename(zone_index_1based, zone_name)
    } else {
        format!(
            "{zone_index_1based:02}-{}_f{frame_idx:02}.png",
            sanitize_filename_segment(zone_name)
        )
    }
}

/// Converts Unix epoch seconds into `("YYYYMMDD-HHMMSS", "YYYY-MM-DDTHH:MM:SSZ")`.
pub fn utc_stamp_and_iso(secs: u64) -> (String, String) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (
        format!("{year:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}"),
        format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z"),
    )
}

/// Returns the current UTC `(compact_stamp, iso8601_utc)`.
pub fn utc_now_stamp_and_iso() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    utc_stamp_and_iso(secs)
}

/// Resolves the output path for the structured benchmark JSON report.
///
/// If `out_env` is set and looks like a `.json` file (not an existing directory),
/// it is used verbatim; if it is a directory, the default filename is placed
/// inside it. Otherwise defaults to `<logs_dir>/bench-results/<stamp>-<shortsha>-<route>.json`.
pub fn resolve_report_path(
    out_env: Option<&Path>,
    logs_dir: &Path,
    stamp: &str,
    commit_sha: &str,
    route_name: &str,
) -> PathBuf {
    let short_sha: String = commit_sha
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(7)
        .collect();
    let short_sha = if short_sha.is_empty() { "unknown" } else { short_sha.as_str() };
    let fname = format!(
        "{stamp}-{short_sha}-{}.json",
        sanitize_filename_segment(route_name)
    );
    match out_env {
        Some(p) => {
            let is_json_file = !p.is_dir()
                && p.extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if is_json_file { p.to_path_buf() } else { p.join(fname) }
        }
        None => logs_dir.join("bench-results").join(fname),
    }
}

/// Resolves the directory where opt-in `LARP_BENCH_SHOTS=1` PNG captures are saved.
pub fn resolve_shots_dir(
    shots_dir_env: Option<&Path>,
    logs_dir: &Path,
    stamp: &str,
    route_name: &str,
) -> PathBuf {
    match shots_dir_env {
        Some(p) => p.to_path_buf(),
        None => logs_dir
            .join("bench-shots")
            .join(format!("{stamp}-{}", sanitize_filename_segment(route_name))),
    }
}

/// A parsed benchmark route consisting of sequential camera zones/flights.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub name: String,
    pub zones: Vec<Zone>,
}

/// One stationary or linear-flight measurement zone.
#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    pub name: String,
    pub seconds: f64,
    pub settle_s: f64,
    pub start: [f32; 3],
    pub end: [f32; 3],
    pub rot: [f32; 3],
    pub hour: Option<i32>,
    pub hour_after_half: Option<i32>,
    pub weather: Option<u32>,
    pub weather_after_half: Option<u32>,
    pub step_ms: u32,
    pub burst_frames: Option<u8>,
    pub shot_offset_s: Option<f64>,
}

impl Zone {
    pub fn position_at(&self, t: f32) -> [f32; 3] {
        let u = t.clamp(0.0, 1.0);
        self.position_at_unclamped(u)
    }

    pub fn position_at_unclamped(&self, t: f32) -> [f32; 3] {
        [
            self.start[0] + (self.end[0] - self.start[0]) * t,
            self.start[1] + (self.end[1] - self.start[1]) * t,
            self.start[2] + (self.end[2] - self.start[2]) * t,
        ]
    }

    pub fn is_moving(&self) -> bool {
        let dx = self.end[0] - self.start[0];
        let dy = self.end[1] - self.start[1];
        let dz = self.end[2] - self.start[2];
        dx * dx + dy * dy + dz * dz > 1e-6
    }

    pub fn resolved_burst_frames(&self, mode: BenchShots) -> u8 {
        match mode {
            BenchShots::Off => 0,
            BenchShots::RouteDefault => self.burst_frames.unwrap_or(1).min(MAX_BURST_FRAMES),
            BenchShots::Burst(n) => {
                if self.burst_frames == Some(0) {
                    0
                } else {
                    n.clamp(1, MAX_BURST_FRAMES)
                }
            }
        }
    }
}

/// Summary frame-time statistics for one zone or an entire route.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameStats {
    pub samples: usize,
    pub avg_fps: f64,
    pub median_ms: f64,
    pub p99_ms: f64,
    pub low_1pct_fps: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

impl FrameStats {
    pub fn format_summary(&self, label: &str) -> String {
        format!(
            "bench: zone={label} samples={} avg_fps={:.2} low_1pct_fps={:.2} median_ms={:.3} p99_ms={:.3} min_ms={:.3} max_ms={:.3}",
            self.samples, self.avg_fps, self.low_1pct_fps, self.median_ms, self.p99_ms, self.min_ms, self.max_ms
        )
    }

    fn write_json(&self, out: &mut String, indent: &str) {
        use std::fmt::Write;
        let _ = writeln!(out, "{{");
        let _ = writeln!(out, "{indent}  \"samples\": {},", self.samples);
        let _ = writeln!(out, "{indent}  \"avg_fps\": {:.2},", self.avg_fps);
        let _ = writeln!(out, "{indent}  \"low_1pct_fps\": {:.2},", self.low_1pct_fps);
        let _ = writeln!(out, "{indent}  \"median_ms\": {:.3},", self.median_ms);
        let _ = writeln!(out, "{indent}  \"p99_ms\": {:.3},", self.p99_ms);
        let _ = writeln!(out, "{indent}  \"min_ms\": {:.3},", self.min_ms);
        let _ = writeln!(out, "{indent}  \"max_ms\": {:.3}", self.max_ms);
        let _ = write!(out, "{indent}}}");
    }
}

/// Per-zone benchmark statistics stored in [`BenchReport`].
#[derive(Clone, Debug, PartialEq)]
pub struct ZoneReport {
    pub name: String,
    pub stats: FrameStats,
}

/// Runtime metadata attached when serializing a completed [`BenchReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportMeta {
    pub timestamp_utc: String,
    pub commit_sha: String,
    pub adapter_name: Option<String>,
    pub driver_version: Option<String>,
    pub console_profile: String,
}

/// Structured JSON benchmark report (`schema_version: 1`) consumed by the Launcher.
///
/// Schema fields (`snake_case`):
/// - `schema_version`: `1`
/// - `timestamp_utc`: ISO-8601 UTC string (`YYYY-MM-DDTHH:MM:SSZ`)
/// - `commit_sha`: git SHA baked into the binary (or `"unknown"`)
/// - `route_name`: route name from the route JSON
/// - `adapter_name`: host D3D12 adapter description string, or `null`
/// - `driver_version`: host driver package version string, or `null`
/// - `console_profile`: `"series-s"` or `"series-x"`
/// - `shots_enabled`: bool
/// - `zones`: `[{ name, samples, avg_fps, low_1pct_fps, median_ms, p99_ms, min_ms, max_ms }]`
/// - `total`: `{ samples, avg_fps, low_1pct_fps, median_ms, p99_ms, min_ms, max_ms } | null`
#[derive(Clone, Debug, PartialEq)]
pub struct BenchReport {
    pub schema_version: u32,
    pub timestamp_utc: String,
    pub commit_sha: String,
    pub route_name: String,
    pub adapter_name: Option<String>,
    pub driver_version: Option<String>,
    pub console_profile: String,
    pub shots_enabled: bool,
    pub zones: Vec<ZoneReport>,
    pub total: Option<FrameStats>,
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_opt_json_str(out: &mut String, val: Option<&str>) {
    match val {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

impl BenchReport {
    /// Serializes this report as clean, deterministic UTF-8 JSON.
    pub fn to_json(&self) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(512 + self.zones.len() * 192);
        let _ = writeln!(out, "{{");
        let _ = writeln!(out, "  \"schema_version\": {},", self.schema_version);
        out.push_str("  \"timestamp_utc\": ");
        push_json_str(&mut out, &self.timestamp_utc);
        out.push_str(",\n  \"commit_sha\": ");
        push_json_str(&mut out, &self.commit_sha);
        out.push_str(",\n  \"route_name\": ");
        push_json_str(&mut out, &self.route_name);
        out.push_str(",\n  \"adapter_name\": ");
        push_opt_json_str(&mut out, self.adapter_name.as_deref());
        out.push_str(",\n  \"driver_version\": ");
        push_opt_json_str(&mut out, self.driver_version.as_deref());
        out.push_str(",\n  \"console_profile\": ");
        push_json_str(&mut out, &self.console_profile);
        let _ = writeln!(out, ",\n  \"shots_enabled\": {},", self.shots_enabled);
        out.push_str("  \"zones\": [");
        for (i, z) in self.zones.iter().enumerate() {
            if i == 0 {
                out.push('\n');
            } else {
                out.push_str(",\n");
            }
            out.push_str("    {\n      \"name\": ");
            push_json_str(&mut out, &z.name);
            let _ = writeln!(out, ",");
            let _ = writeln!(out, "      \"samples\": {},", z.stats.samples);
            let _ = writeln!(out, "      \"avg_fps\": {:.2},", z.stats.avg_fps);
            let _ = writeln!(out, "      \"low_1pct_fps\": {:.2},", z.stats.low_1pct_fps);
            let _ = writeln!(out, "      \"median_ms\": {:.3},", z.stats.median_ms);
            let _ = writeln!(out, "      \"p99_ms\": {:.3},", z.stats.p99_ms);
            let _ = writeln!(out, "      \"min_ms\": {:.3},", z.stats.min_ms);
            let _ = writeln!(out, "      \"max_ms\": {:.3}", z.stats.max_ms);
            out.push_str("    }");
        }
        if !self.zones.is_empty() {
            out.push_str("\n  ");
        }
        out.push_str("],\n  \"total\": ");
        match &self.total {
            Some(total) => total.write_json(&mut out, "  "),
            None => out.push_str("null"),
        }
        out.push_str("\n}\n");
        out
    }

    /// Parses a JSON report written by [`Self::to_json`].
    pub fn from_json(text: &str) -> Result<Self, String> {
        let root = Json::parse(text)?;
        let obj = root.as_obj().ok_or("report root must be an object")?;
        let req_str = |k: &str| {
            obj.get(k)
                .and_then(Json::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing string field {k}"))
        };
        let opt_str = |k: &str| match obj.get(k) {
            Some(Json::Str(s)) => Ok(Some(s.clone())),
            Some(Json::Null) | None => Ok(None),
            _ => Err(format!("field {k} must be string or null")),
        };
        let parse_stats = |o: &BTreeMap<String, Json>| -> Result<FrameStats, String> {
            let num = |k: &str| {
                o.get(k)
                    .and_then(Json::as_f64)
                    .ok_or_else(|| format!("missing numeric field {k}"))
            };
            Ok(FrameStats {
                samples: num("samples")? as usize,
                avg_fps: num("avg_fps")?,
                low_1pct_fps: num("low_1pct_fps")?,
                median_ms: num("median_ms")?,
                p99_ms: num("p99_ms")?,
                min_ms: num("min_ms")?,
                max_ms: num("max_ms")?,
            })
        };
        let zones_arr = obj
            .get("zones")
            .and_then(Json::as_arr)
            .ok_or("missing zones array")?;
        let mut zones = Vec::with_capacity(zones_arr.len());
        for (i, z) in zones_arr.iter().enumerate() {
            let zo = z
                .as_obj()
                .ok_or_else(|| format!("zones[{i}] must be an object"))?;
            let name = zo
                .get("name")
                .and_then(Json::as_str)
                .ok_or_else(|| format!("zones[{i}] missing name"))?
                .to_owned();
            zones.push(ZoneReport {
                name,
                stats: parse_stats(zo)?,
            });
        }
        let total = match obj.get("total") {
            Some(Json::Obj(o)) => Some(parse_stats(o)?),
            Some(Json::Null) | None => None,
            _ => return Err("total must be object or null".to_owned()),
        };
        let shots_enabled = match obj.get("shots_enabled") {
            Some(Json::Bool(b)) => *b,
            _ => return Err("missing bool field shots_enabled".to_owned()),
        };
        Ok(Self {
            schema_version: obj
                .get("schema_version")
                .and_then(Json::as_f64)
                .ok_or("missing schema_version")? as u32,
            timestamp_utc: req_str("timestamp_utc")?,
            commit_sha: req_str("commit_sha")?,
            route_name: req_str("route_name")?,
            adapter_name: opt_str("adapter_name")?,
            driver_version: opt_str("driver_version")?,
            console_profile: req_str("console_profile")?,
            shots_enabled,
            zones,
            total,
        })
    }
}

/// Atomically writes `contents` to `path` via a sibling temporary file + rename.
pub fn write_report_atomic(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, contents.as_bytes())
        .map_err(|e| format!("write temp {}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} -> {}: {e}", tmp.display(), path.display()));
    }
    Ok(())
}

/// Computes `median_ms`, `p99_ms`, `low_1pct_fps`, and `avg_fps` from positive finite frame times.
pub fn compute_stats(frame_times_ms: &[f64]) -> Option<FrameStats> {
    let mut vals: Vec<f64> = frame_times_ms
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f64::total_cmp);
    let n = vals.len();
    let sum: f64 = vals.iter().sum();
    let avg_ms = sum / n as f64;
    let median_ms = if n % 2 == 1 {
        vals[n / 2]
    } else {
        0.5 * (vals[n / 2 - 1] + vals[n / 2])
    };
    let p99_idx = ((n as f64 * 0.99).ceil() as usize).clamp(1, n) - 1;
    let p99_ms = vals[p99_idx];
    let tail_n = ((n as f64 * 0.01).ceil() as usize).clamp(1, n);
    let tail_avg_ms = vals[n - tail_n..].iter().sum::<f64>() / tail_n as f64;
    Some(FrameStats {
        samples: n,
        avg_fps: 1000.0 / avg_ms,
        median_ms,
        p99_ms,
        low_1pct_fps: 1000.0 / tail_avg_ms,
        min_ms: vals[0],
        max_ms: vals[n - 1],
    })
}

/// Computes GTA/RAGE Euler rotation `[pitch_deg, 0.0, yaw_deg]` aiming from `start` to `end`.
///
/// Matches the game's heading convention (`0° = +Y`, `+90° = -X`, `-90° = +X`, `±180° = -Y`).
/// Returns `[0.0, 0.0, 0.0]` when `start` and `end` coincide.
pub fn heading_rot(start: [f32; 3], end: [f32; 3]) -> [f32; 3] {
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];
    let dz = end[2] - start[2];
    let horiz = (dx * dx + dy * dy).sqrt();
    if horiz < 1e-4 && dz.abs() < 1e-4 {
        return [0.0, 0.0, 0.0];
    }
    let pitch = dz.atan2(horiz).to_degrees();
    let yaw = (-dx).atan2(dy).to_degrees();
    [pitch, 0.0, yaw]
}

/// Host callbacks decoupling `BenchRunner` from native dispatch and capture.
pub trait BenchHost {
    fn is_faded_in(&mut self) -> bool;
    fn setup_zone(&mut self, zone: &Zone, pos: [f32; 3]);
    fn set_camera(&mut self, pos: [f32; 3], rot: [f32; 3]);
    /// Lightweight per-tick camera health check (re-assert / recreate if overridden).
    fn maintain_camera(&mut self, _pos: [f32; 3], _rot: [f32; 3]) {}
    fn set_env(&mut self, hour: Option<i32>, weather: Option<u32>);
    fn capture_shot(&mut self, zone_name: &str);
    /// Per-zone capture callback including 1-based zone index for sanitized filenames.
    fn capture_shot_at(&mut self, _zone_index_1based: usize, zone_name: &str) {
        self.capture_shot(zone_name);
    }
    /// Per-zone burst capture callback (`count == 1` delegates to single-shot capture).
    fn capture_burst_at(&mut self, zone_index_1based: usize, zone_name: &str, count: u8) {
        if count > 0 {
            self.capture_shot_at(zone_index_1based, zone_name);
        }
    }
    /// True while a queued present-driven burst still has uncaptured frames.
    fn is_burst_active(&self) -> bool {
        false
    }
    /// Cancels any uncaptured tail frames before moving to the next zone or releasing the camera.
    fn cancel_burst(&mut self) {}
    fn release_camera(&mut self);
    fn log(&mut self, line: &str);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    WaitFadeIn,
    Settle { zone: usize, elapsed_s: f64 },
    Measure { zone: usize, elapsed_s: f64, half_switched: bool, shot_taken: bool },
    Done,
}

/// Snapshot of [`BenchRunner`] state for the live in-game HUD pill.
#[derive(Clone, Debug, PartialEq)]
pub struct RunnerStatus {
    pub route_name: String,
    pub zone_index: usize,
    pub zone_count: usize,
    pub zone_name: String,
    pub phase_kind: RunnerPhaseKind,
    pub progress_pct: f32,
    pub running_fps: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerPhaseKind {
    WaitFadeIn,
    Settle,
    Sampling,
    Done,
}

const MIN_SHOT_SETTLE_S: f64 = 0.5;
const MIN_MOTION_SHOT_DELAY_S: f64 = 0.5;
const MAX_BURST_GRACE_S: f64 = 5.0;

/// Computes the extra settle wait inside `Phase::Measure` before taking a
/// benchmark screenshot so zones with short/zero `settle_s` don't capture
/// mid-stream or black right after teleporting.
pub fn shot_delay_in_measure_s(zone_settle_s: f64, zone_seconds: f64) -> f64 {
    let remaining = (MIN_SHOT_SETTLE_S - zone_settle_s.max(0.0)).max(0.0);
    if zone_seconds > 0.0 {
        remaining.min(zone_seconds * 0.5)
    } else {
        0.0
    }
}

/// Computes the trigger delay inside `Phase::Measure` for a zone, ensuring
/// moving zones delay past `t = 0` so camera motion is established and capping
/// the offset before `zone.seconds` so bursts do not spill unnecessarily into grace.
pub fn zone_shot_delay_s(zone: &Zone) -> f64 {
    let secs = if zone.seconds.is_finite() && zone.seconds > 0.0 {
        zone.seconds
    } else {
        0.0
    };
    if zone.is_moving() {
        let cap = if secs >= 1.0 { secs - 0.5 } else { secs * 0.5 };
        if let Some(off) = zone.shot_offset_s.filter(|v| v.is_finite() && *v >= 0.0) {
            off.min(cap)
        } else {
            shot_delay_in_measure_s(zone.settle_s, secs)
                .max(MIN_MOTION_SHOT_DELAY_S.min(secs * 0.5))
                .min(cap)
        }
    } else if let Some(off) = zone.shot_offset_s.filter(|v| v.is_finite() && *v >= 0.0) {
        off.min(secs * 0.9)
    } else {
        shot_delay_in_measure_s(zone.settle_s, secs)
    }
}

/// Deterministic settle/hold/fly benchmark state machine.
pub struct BenchRunner {
    route: Route,
    shot_mode: BenchShots,
    phase: Phase,
    zone_samples_ms: Vec<f64>,
    zone_samples_sum_ms: f64,
    all_samples_ms: Vec<f64>,
    completed_zones: Vec<ZoneReport>,
    step_accum_ms: f64,
}

impl BenchRunner {
    pub fn new(route: Route, shots: bool) -> Self {
        Self::new_with_mode(
            route,
            if shots { BenchShots::RouteDefault } else { BenchShots::Off },
        )
    }

    pub fn new_with_mode(route: Route, shot_mode: BenchShots) -> Self {
        let phase = if route.zones.is_empty() { Phase::Done } else { Phase::WaitFadeIn };
        Self {
            route,
            shot_mode,
            phase,
            zone_samples_ms: Vec::new(),
            zone_samples_sum_ms: 0.0,
            all_samples_ms: Vec::new(),
            completed_zones: Vec::new(),
            step_accum_ms: 0.0,
        }
    }

    pub fn shots_enabled(&self) -> bool {
        self.shot_mode != BenchShots::Off
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Done)
    }

    pub fn route_name(&self) -> &str {
        &self.route.name
    }

    /// Returns a lightweight HUD snapshot reflecting the active zone, phase, progress, and FPS.
    pub fn status_snapshot(&self) -> RunnerStatus {
        let zone_count = self.route.zones.len();
        match &self.phase {
            Phase::WaitFadeIn => RunnerStatus {
                route_name: self.route.name.clone(),
                zone_index: 0,
                zone_count,
                zone_name: String::new(),
                phase_kind: RunnerPhaseKind::WaitFadeIn,
                progress_pct: 0.0,
                running_fps: None,
            },
            Phase::Settle { zone, elapsed_s } => {
                let z = &self.route.zones[*zone];
                let pct = if z.settle_s > 0.0 {
                    ((*elapsed_s / z.settle_s) * 100.0).clamp(0.0, 100.0) as f32
                } else {
                    100.0
                };
                RunnerStatus {
                    route_name: self.route.name.clone(),
                    zone_index: *zone + 1,
                    zone_count,
                    zone_name: z.name.clone(),
                    phase_kind: RunnerPhaseKind::Settle,
                    progress_pct: pct,
                    running_fps: None,
                }
            }
            Phase::Measure { zone, elapsed_s, .. } => {
                let z = &self.route.zones[*zone];
                let pct = if z.seconds > 0.0 {
                    ((*elapsed_s / z.seconds) * 100.0).clamp(0.0, 100.0) as f32
                } else {
                    100.0
                };
                let running_fps = (!self.zone_samples_ms.is_empty() && self.zone_samples_sum_ms > 0.0)
                    .then(|| 1000.0 * self.zone_samples_ms.len() as f64 / self.zone_samples_sum_ms);
                RunnerStatus {
                    route_name: self.route.name.clone(),
                    zone_index: *zone + 1,
                    zone_count,
                    zone_name: z.name.clone(),
                    phase_kind: RunnerPhaseKind::Sampling,
                    progress_pct: pct,
                    running_fps,
                }
            }
            Phase::Done => RunnerStatus {
                route_name: self.route.name.clone(),
                zone_index: zone_count,
                zone_count,
                zone_name: self.route.zones.last().map(|z| z.name.clone()).unwrap_or_default(),
                phase_kind: RunnerPhaseKind::Done,
                progress_pct: 100.0,
                running_fps: compute_stats(&self.all_samples_ms).map(|s| s.avg_fps),
            },
        }
    }

    /// Builds a structured [`BenchReport`] from the completed zones and total samples.
    pub fn build_report(&self, meta: ReportMeta) -> BenchReport {
        BenchReport {
            schema_version: 1,
            timestamp_utc: meta.timestamp_utc,
            commit_sha: meta.commit_sha,
            route_name: self.route.name.clone(),
            adapter_name: meta.adapter_name,
            driver_version: meta.driver_version,
            console_profile: meta.console_profile,
            shots_enabled: self.shots_enabled(),
            zones: self.completed_zones.clone(),
            total: compute_stats(&self.all_samples_ms),
        }
    }

    /// Advances the runner by one frame (`dt_s` in seconds).
    pub fn tick(&mut self, dt_s: f64, host: &mut impl BenchHost) {
        let dt = if dt_s.is_finite() && dt_s > 0.0 { dt_s } else { 0.0 };
        match self.phase.clone() {
            Phase::Done => {}
            Phase::WaitFadeIn => {
                if host.is_faded_in() {
                    let zone = &self.route.zones[0];
                    host.setup_zone(zone, zone.start);
                    host.set_env(zone.hour, zone.weather);
                    host.set_camera(zone.start, zone.rot);
                    host.log(&format!("bench: route={} started zones={}", self.route.name, self.route.zones.len()));
                    self.step_accum_ms = 0.0;
                    self.phase = Phase::Settle { zone: 0, elapsed_s: 0.0 };
                }
            }
            Phase::Settle { zone: idx, elapsed_s } => {
                let zone = &self.route.zones[idx];
                host.maintain_camera(zone.start, zone.rot);
                let next_s = elapsed_s + dt;
                let settle_s = zone.settle_s.max(0.0);
                if next_s >= settle_s {
                    self.zone_samples_ms.clear();
                    self.zone_samples_sum_ms = 0.0;
                    self.step_accum_ms = 0.0;
                    self.phase = Phase::Measure {
                        zone: idx,
                        elapsed_s: 0.0,
                        half_switched: false,
                        shot_taken: false,
                    };
                } else {
                    self.phase = Phase::Settle { zone: idx, elapsed_s: next_s };
                }
            }
            Phase::Measure { zone: idx, elapsed_s, mut half_switched, mut shot_taken } => {
                let zone = self.route.zones[idx].clone();
                let burst_n = zone.resolved_burst_frames(self.shot_mode);
                let shot_delay_s = zone_shot_delay_s(&zone);
                if burst_n > 0 && !shot_taken && elapsed_s >= shot_delay_s {
                    host.capture_burst_at(idx + 1, &zone.name, burst_n);
                    shot_taken = true;
                }
                if dt > 0.0 && elapsed_s < zone.seconds {
                    let ms = dt * 1000.0;
                    self.zone_samples_ms.push(ms);
                    self.zone_samples_sum_ms += ms;
                    self.all_samples_ms.push(ms);
                }
                let next_s = elapsed_s + dt;
                if !half_switched
                    && next_s >= zone.seconds * 0.5
                    && (zone.hour_after_half.is_some() || zone.weather_after_half.is_some())
                {
                    host.set_env(zone.hour_after_half.or(zone.hour), zone.weather_after_half.or(zone.weather));
                    half_switched = true;
                }
                let in_grace = next_s >= zone.seconds
                    && burst_n > 0
                    && shot_taken
                    && host.is_burst_active()
                    && next_s < zone.seconds + MAX_BURST_GRACE_S;
                let pos = if in_grace && zone.is_moving() && zone.seconds > 0.0 {
                    zone.position_at_unclamped((next_s / zone.seconds) as f32)
                } else {
                    let frac = if zone.seconds > 0.0 { (next_s / zone.seconds).clamp(0.0, 1.0) } else { 1.0 };
                    zone.position_at(frac as f32)
                };
                self.step_accum_ms += dt * 1000.0;
                if zone.step_ms == 0 || self.step_accum_ms >= zone.step_ms as f64 || next_s >= zone.seconds {
                    host.set_camera(pos, zone.rot);
                    self.step_accum_ms = 0.0;
                } else {
                    host.maintain_camera(pos, zone.rot);
                }
                if in_grace {
                    self.phase = Phase::Measure { zone: idx, elapsed_s: next_s, half_switched, shot_taken };
                } else if next_s >= zone.seconds {
                    if burst_n > 0 {
                        host.cancel_burst();
                    }
                    if let Some(stats) = compute_stats(&self.zone_samples_ms) {
                        host.log(&stats.format_summary(&zone.name));
                        self.completed_zones.push(ZoneReport {
                            name: zone.name.clone(),
                            stats,
                        });
                    }
                    let next_idx = idx + 1;
                    if next_idx < self.route.zones.len() {
                        let next_zone = &self.route.zones[next_idx];
                        host.setup_zone(next_zone, next_zone.start);
                        host.set_env(next_zone.hour, next_zone.weather);
                        host.set_camera(next_zone.start, next_zone.rot);
                        self.step_accum_ms = 0.0;
                        self.phase = Phase::Settle { zone: next_idx, elapsed_s: 0.0 };
                    } else {
                        if let Some(total) = compute_stats(&self.all_samples_ms) {
                            host.log(&total.format_summary("TOTAL"));
                        }
                        host.release_camera();
                        host.log(&format!("bench: route={} finished", self.route.name));
                        self.phase = Phase::Done;
                    }
                } else {
                    self.phase = Phase::Measure { zone: idx, elapsed_s: next_s, half_switched, shot_taken };
                }
            }
        }
    }
}

/// Tracks which script thread runs most consistently across 60 distinct frames,
/// matching `larc-linux`'s single-tick-per-frame election rule.
#[derive(Clone, Debug, Default)]
pub struct ScriptElection {
    last_frame: Option<u32>,
    start_frame: Option<u32>,
    votes: BTreeMap<i32, (u32, u32)>,
    elected: Option<(i32, u32)>,
    serviced_frame: Option<u32>,
}

impl ScriptElection {
    pub fn admits(&mut self, frame: u32, thread_id: i32) -> bool {
        if self.last_frame.is_some_and(|last| frame < last || frame.saturating_sub(last) > 90)
            || self.elected.is_some_and(|(_, seen)| frame.saturating_sub(seen) > 90)
        {
            *self = Self::default();
        }
        self.last_frame = Some(frame);
        if thread_id <= 0 || self.serviced_frame == Some(frame) {
            return false;
        }
        if self.elected.is_none() {
            let start = *self.start_frame.get_or_insert(frame);
            if frame.saturating_sub(start) < 60 {
                let vote = self.votes.entry(thread_id).or_insert((0, frame));
                if vote.0 == 0 || vote.1 != frame {
                    *vote = (vote.0 + 1, frame);
                }
                return false;
            }
            let Some((&winner, &(_, last))) = self
                .votes
                .iter()
                .max_by_key(|&(id, (count, _))| (*count, std::cmp::Reverse(*id)))
            else {
                return false;
            };
            self.elected = Some((winner, last));
            self.votes.clear();
        }
        if self.elected.map(|e| e.0) != Some(thread_id) {
            return false;
        }
        self.elected = Some((thread_id, frame));
        self.serviced_frame = Some(frame);
        true
    }
}

/// Logs how many of the 19 required 1.0.2.1 benchmark natives carry metadata.
pub fn report_native_readiness() {
    let populated = crate::bench_natives::populated_count();
    let total = crate::bench_natives::ALL.len();
    if populated < total {
        tracing::warn!(
            populated,
            total,
            "LARP_BENCH_ROUTE: camera/env native signatures are incomplete for 1.0.2.1; runner stays inert"
        );
    } else {
        tracing::info!(
            populated,
            total,
            "LARP_BENCH_ROUTE: all 1.0.2.1 benchmark native signatures populated; image check runs before hooking"
        );
    }
}

/// Loads and parses a route JSON file from disk.
pub fn load_route_file(path: &Path) -> Result<Route, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_route_json(&text)
}

/// Parses either a simple zone/path route JSON or `kelvaroq-virage-tracks` v1 JSON.
pub fn parse_route_json(text: &str) -> Result<Route, String> {
    let root = Json::parse(text)?;
    let obj = root.as_obj().ok_or("route root must be a JSON object")?;
    if obj.get("format").and_then(Json::as_str) == Some("kelvaroq-virage-tracks") {
        let routes = obj.get("routes").and_then(Json::as_arr).ok_or("missing routes array")?;
        let first = routes.first().and_then(Json::as_obj).ok_or("routes array is empty")?;
        let name = first.get("name").and_then(Json::as_str).unwrap_or("virage-reference").to_owned();
        let zones_json = first.get("zones").and_then(Json::as_arr).ok_or("missing route.zones array")?;
        let mut zones = Vec::with_capacity(zones_json.len());
        for (i, z) in zones_json.iter().enumerate() {
            let zo = z.as_obj().ok_or_else(|| format!("zone[{i}] must be an object"))?;
            let settings = zo.get("settings").and_then(Json::as_obj);
            let sget = |k: &str| settings.and_then(|s| s.get(k)).and_then(Json::as_str);
            let start = sget("FLIGHT_START")
                .ok_or_else(|| format!("zone[{i}] missing FLIGHT_START"))
                .and_then(parse_vec3_str)?;
            let end = sget("FLIGHT_END").map(parse_vec3_str).transpose()?.unwrap_or(start);
            let seconds = zo
                .get("seconds")
                .and_then(Json::as_f64)
                .or_else(|| sget("SCENARIO_SECONDS").and_then(|s| s.parse().ok()))
                .ok_or_else(|| format!("zone[{i}] missing seconds"))?;
            zones.push(Zone {
                name: zo.get("part").and_then(Json::as_str).unwrap_or("zone").to_owned(),
                seconds,
                settle_s: 2.0,
                start,
                end,
                rot: heading_rot(start, end),
                hour: sget("FLIGHT_HOUR").and_then(|s| s.parse().ok()),
                hour_after_half: sget("FLIGHT_HOUR_AFTER_HALF").and_then(|s| s.parse().ok()),
                weather: sget("FLIGHT_WEATHER").and_then(|s| s.parse().ok()),
                weather_after_half: sget("FLIGHT_WEATHER_AFTER_HALF").and_then(|s| s.parse().ok()),
                step_ms: sget("FLIGHT_STEP_MS").and_then(|s| s.parse().ok()).unwrap_or(50),
                burst_frames: None,
                shot_offset_s: None,
            });
        }
        return Ok(Route { name, zones });
    }

    let name = obj.get("name").and_then(Json::as_str).unwrap_or("custom").to_owned();
    let default_settle = obj.get("settle_s").and_then(Json::as_f64).unwrap_or(2.0);
    let default_burst = obj
        .get("burst_frames")
        .and_then(Json::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, f64::from(MAX_BURST_FRAMES)) as u8);
    let zones_json = obj.get("zones").and_then(Json::as_arr).ok_or("missing zones array")?;
    let mut zones = Vec::with_capacity(zones_json.len());
    for (i, z) in zones_json.iter().enumerate() {
        let zo = z.as_obj().ok_or_else(|| format!("zone[{i}] must be an object"))?;
        let start = parse_vec3_json(zo.get("start").ok_or_else(|| format!("zone[{i}] missing start"))?)?;
        let end = zo.get("end").map(parse_vec3_json).transpose()?.unwrap_or(start);
        let rot = zo.get("rot").map(parse_vec3_json).transpose()?.unwrap_or([0.0, 0.0, 0.0]);
        let seconds = zo.get("seconds").and_then(Json::as_f64).ok_or_else(|| format!("zone[{i}] missing seconds"))?;
        let burst_frames = zo
            .get("burst_frames")
            .and_then(Json::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, f64::from(MAX_BURST_FRAMES)) as u8)
            .or(default_burst);
        let shot_offset_s = zo
            .get("shot_offset_s")
            .and_then(Json::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        zones.push(Zone {
            name: zo.get("name").and_then(Json::as_str).unwrap_or("zone").to_owned(),
            seconds,
            settle_s: zo.get("settle_s").and_then(Json::as_f64).unwrap_or(default_settle),
            start,
            end,
            rot,
            hour: zo.get("hour").and_then(Json::as_f64).map(|v| v as i32),
            hour_after_half: zo.get("hour_after_half").and_then(Json::as_f64).map(|v| v as i32),
            weather: zo.get("weather").and_then(Json::as_f64).map(|v| v as u32),
            weather_after_half: zo.get("weather_after_half").and_then(Json::as_f64).map(|v| v as u32),
            step_ms: zo.get("step_ms").and_then(Json::as_f64).map_or(50, |v| v.max(0.0) as u32),
            burst_frames,
            shot_offset_s,
        });
    }
    Ok(Route { name, zones })
}

fn parse_vec3_str(s: &str) -> Result<[f32; 3], String> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(format!("expected 3 floats in {s:?}"));
    }
    Ok([
        parts[0].parse::<f32>().map_err(|e| format!("{s:?}: {e}"))?,
        parts[1].parse::<f32>().map_err(|e| format!("{s:?}: {e}"))?,
        parts[2].parse::<f32>().map_err(|e| format!("{s:?}: {e}"))?,
    ])
}

fn parse_vec3_json(v: &Json) -> Result<[f32; 3], String> {
    let arr = v.as_arr().ok_or("vec3 must be a 3-element array")?;
    if arr.len() != 3 {
        return Err("vec3 must have exactly 3 elements".to_owned());
    }
    let get = |idx: usize| arr[idx].as_f64().ok_or("vec3 element must be a number").map(|n| n as f32);
    Ok([get(0)?, get(1)?, get(2)?])
}

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn parse(input: &str) -> Result<Self, String> {
        let mut p = Parser { bytes: input.as_bytes(), pos: 0 };
        p.ws();
        let val = p.value()?;
        p.ws();
        if p.pos != p.bytes.len() {
            return Err(format!("trailing bytes at offset {}", p.pos));
        }
        Ok(val)
    }
    fn as_str(&self) -> Option<&str> {
        match self { Self::Str(s) => Some(s), _ => None }
    }
    fn as_f64(&self) -> Option<f64> {
        match self { Self::Num(n) => Some(*n), _ => None }
    }
    fn as_arr(&self) -> Option<&[Json]> {
        match self { Self::Arr(a) => Some(a), _ => None }
    }
    fn as_obj(&self) -> Option<&BTreeMap<String, Json>> {
        match self { Self::Obj(o) => Some(o), _ => None }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn expect(&mut self, b: u8) -> Result<(), String> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at offset {}", b as char, self.pos))
        }
    }
    fn value(&mut self) -> Result<Json, String> {
        self.ws();
        match self.peek().ok_or("unexpected EOF")? {
            b'"' => self.string().map(Json::Str),
            b'[' => self.array(),
            b'{' => self.object(),
            b't' => self.lit(b"true", Json::Bool(true)),
            b'f' => self.lit(b"false", Json::Bool(false)),
            b'n' => self.lit(b"null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("unexpected byte 0x{c:02x} at offset {}", self.pos)),
        }
    }
    fn lit(&mut self, word: &[u8], val: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return String::from_utf8(out).map_err(|e| e.to_string()),
                b'\\' => {
                    let esc = self.peek().ok_or("unterminated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' | b'\\' | b'/' => out.push(esc),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("truncated \\u escape".to_owned());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).map_err(|e| e.to_string())?;
                            let code = u16::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
                            self.pos += 4;
                            let ch = char::from_u32(code as u32).ok_or("invalid unicode escape")?;
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(format!("invalid escape at offset {}", self.pos)),
                    }
                }
                _ => out.push(b),
            }
        }
        Err("unterminated string".to_owned())
    }
    fn number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|e| e.to_string())?;
        let n = s.parse::<f64>().map_err(|e| format!("invalid number {s:?}: {e}"))?;
        if !n.is_finite() {
            return Err(format!("non-finite number {s:?}"));
        }
        Ok(Json::Num(n))
    }
    fn array(&mut self) -> Result<Json, String> {
        self.expect(b'[')?;
        let mut out = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(out));
        }
        loop {
            out.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(out));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }
    fn object(&mut self) -> Result<Json, String> {
        self.expect(b'{')?;
        let mut out = BTreeMap::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Obj(out));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            self.expect(b':')?;
            let v = self.value()?;
            out.insert(k, v);
            self.ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(out));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_when_env_unset_or_empty() {
        assert_eq!(parse_config(None, None), None);
        assert_eq!(parse_config(Some(OsStr::new("")), Some(OsStr::new("1"))), None);
        assert_eq!(parse_config(Some(OsStr::new("   ")), None), None);
        assert_eq!(
            parse_config(Some(OsStr::new("route.json")), None),
            Some(BenchConfig {
                route_path: PathBuf::from("route.json"),
                shots: false,
                shot_mode: BenchShots::Off,
                shots_dir: None,
                out_path: None,
            })
        );
        assert_eq!(
            parse_config(Some(OsStr::new("route.json")), Some(OsStr::new("1"))),
            Some(BenchConfig {
                route_path: PathBuf::from("route.json"),
                shots: true,
                shot_mode: BenchShots::RouteDefault,
                shots_dir: None,
                out_path: None,
            })
        );
        assert_eq!(
            parse_config_with_paths(
                Some(OsStr::new("route.json")),
                Some(OsStr::new("false")),
                Some(OsStr::new("  ")),
                Some(OsStr::new("out/r.json")),
            ),
            Some(BenchConfig {
                route_path: PathBuf::from("route.json"),
                shots: false,
                shot_mode: BenchShots::Off,
                shots_dir: None,
                out_path: Some(PathBuf::from("out/r.json")),
            })
        );
    }

    #[test]
    fn sanitize_and_shot_filename_are_deterministic() {
        assert_eq!(sanitize_filename_segment("Island Road / North!"), "island-road-north");
        assert_eq!(sanitize_filename_segment("  ...  "), "zone");
        assert_eq!(zone_shot_filename(1, "Island Road"), "01-island-road.png");
        assert_eq!(zone_shot_filename(12, "Downtown_Loop"), "12-downtown_loop.png");
    }

    #[test]
    fn report_json_round_trips_and_writes_atomically() {
        let stats = compute_stats(&[10.0, 20.0, 15.0, 15.0]).expect("stats");
        let report = BenchReport {
            schema_version: 1,
            timestamp_utc: "2026-12-19T12:00:00Z".to_owned(),
            commit_sha: "d0ccde035729eaba25d37bbfd3ce5561c9d2aed2".to_owned(),
            route_name: "virage \"test\"".to_owned(),
            adapter_name: Some("Intel(R) Arc(TM) B580 Graphics".to_owned()),
            driver_version: None,
            console_profile: "series-x".to_owned(),
            shots_enabled: true,
            zones: vec![ZoneReport {
                name: "island-road".to_owned(),
                stats: stats.clone(),
            }],
            total: Some(stats),
        };
        let json = report.to_json();
        let parsed = BenchReport::from_json(&json).expect("round-trip parse");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.route_name, "virage \"test\"");
        assert_eq!(parsed.adapter_name.as_deref(), Some("Intel(R) Arc(TM) B580 Graphics"));
        assert_eq!(parsed.driver_version, None);
        assert_eq!(parsed.console_profile, "series-x");
        assert!(parsed.shots_enabled);
        assert_eq!(parsed.zones.len(), 1);
        assert_eq!(parsed.zones[0].name, "island-road");
        assert_eq!(parsed.zones[0].stats.samples, 4);
        assert!(parsed.total.is_some());

        let (stamp, iso) = utc_stamp_and_iso(0);
        assert_eq!(stamp, "19700101-000000");
        assert_eq!(iso, "1970-01-01T00:00:00Z");

        let dir = std::env::temp_dir().join(format!("larp-bench-report-test-{}", std::process::id()));
        let default_path = resolve_report_path(None, &dir, "20261219-120000", "d0ccde035729", "Coast Run");
        assert!(default_path.ends_with(Path::new("bench-results").join("20261219-120000-d0ccde0-coast-run.json")));
        let explicit_file = dir.join("custom.json");
        assert_eq!(
            resolve_report_path(Some(&explicit_file), &dir, "s", "abc", "r"),
            explicit_file
        );
        write_report_atomic(&explicit_file, &json).expect("atomic write");
        assert_eq!(std::fs::read_to_string(&explicit_file).expect("read back"), json);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_simple_and_virage_route_json() {
        let simple = r#"{
            "name": "smoke",
            "settle_s": 1.5,
            "zones": [
                {
                    "name": "downtown",
                    "seconds": 10,
                    "start": [-765.25, -810.5, 15.8],
                    "end": [-710.0, -515.5, 15.8],
                    "hour": 12,
                    "hour_after_half": 22,
                    "weather": 1632247697,
                    "step_ms": 50
                }
            ]
        }"#;
        let r = parse_route_json(simple).expect("simple route");
        assert_eq!(r.name, "smoke");
        assert_eq!(r.zones.len(), 1);
        assert_eq!(r.zones[0].settle_s, 1.5);
        assert_eq!(r.zones[0].hour_after_half, Some(22));
        assert_eq!(r.zones[0].weather, Some(1632247697));

        let virage = r#"{
            "format": "kelvaroq-virage-tracks",
            "version": 1,
            "routes": [{
                "name": "virage-reference",
                "zones": [{
                    "part": "island-road",
                    "seconds": 60,
                    "settings": {
                        "FLIGHT_START": "-6322.322 -6898.066 17.42",
                        "FLIGHT_END": "-6031.066 -6969.968 17.01",
                        "FLIGHT_HOUR": "12",
                        "FLIGHT_HOUR_AFTER_HALF": "22",
                        "FLIGHT_WEATHER": "1632247697",
                        "FLIGHT_WEATHER_AFTER_HALF": "0",
                        "FLIGHT_STEP_MS": "50"
                    }
                }]
            }]
        }"#;
        let vr = parse_route_json(virage).expect("virage route");
        assert_eq!(vr.name, "virage-reference");
        assert_eq!(vr.zones[0].name, "island-road");
        assert_eq!(vr.zones[0].seconds, 60.0);
        assert_eq!(vr.zones[0].start, [-6322.322, -6898.066, 17.42]);
        assert!((vr.zones[0].rot[0] - (-0.08)).abs() < 0.02, "pitch={}", vr.zones[0].rot[0]);
        assert_eq!(vr.zones[0].rot[1], 0.0);
        assert!((vr.zones[0].rot[2] - (-103.87)).abs() < 0.05, "yaw={}", vr.zones[0].rot[2]);
        assert_eq!(vr.zones[0].weather_after_half, Some(0));
        assert!(parse_route_json("{\"zones\": []}").is_ok());
        assert!(parse_route_json("{bad").is_err());
    }

    #[test]
    fn heading_rot_matches_rage_yaw_and_pitch_convention() {
        assert_eq!(heading_rot([1.0, 2.0, 3.0], [1.0, 2.0, 3.0]), [0.0, 0.0, 0.0]);
        assert!((heading_rot([0.0, 0.0, 0.0], [0.0, 10.0, 0.0])[2] - 0.0).abs() < 1e-4);
        assert!((heading_rot([0.0, 0.0, 0.0], [-10.0, 0.0, 0.0])[2] - 90.0).abs() < 1e-4);
        assert!((heading_rot([0.0, 0.0, 0.0], [10.0, 0.0, 0.0])[2] - (-90.0)).abs() < 1e-4);
        assert!((heading_rot([0.0, 0.0, 0.0], [0.0, -10.0, 0.0])[2].abs() - 180.0).abs() < 1e-4);
        // `virage-reference.json` fast-drive initial segment moves (+4.07, +49.82, 0).
        let fast = heading_rot([0.0, 0.0, 0.0], [4.07, 49.82, 0.0]);
        assert!((fast[2] - (-4.67)).abs() < 0.05, "fast yaw={}", fast[2]);
        let pitched = heading_rot([0.0, 0.0, 0.0], [0.0, 10.0, 10.0]);
        assert!((pitched[0] - 45.0).abs() < 1e-4);
    }

    #[test]
    fn runner_maintains_camera_every_tick_during_settle_and_throttled_measure() {
        struct MaintainHost {
            maintained: usize,
            set_calls: usize,
        }
        impl BenchHost for MaintainHost {
            fn is_faded_in(&mut self) -> bool { true }
            fn setup_zone(&mut self, _zone: &Zone, _pos: [f32; 3]) {}
            fn set_camera(&mut self, _pos: [f32; 3], _rot: [f32; 3]) { self.set_calls += 1; }
            fn maintain_camera(&mut self, _pos: [f32; 3], _rot: [f32; 3]) { self.maintained += 1; }
            fn set_env(&mut self, _hour: Option<i32>, _weather: Option<u32>) {}
            fn capture_shot(&mut self, _zone_name: &str) {}
            fn release_camera(&mut self) {}
            fn log(&mut self, _line: &str) {}
        }
        let route = Route {
            name: "maintain".to_owned(),
            zones: vec![Zone {
                name: "z0".to_owned(),
                seconds: 1.0,
                settle_s: 0.2,
                start: [0.0, 0.0, 0.0],
                end: [10.0, 0.0, 0.0],
                rot: [0.0, 0.0, -90.0],
                hour: None,
                hour_after_half: None,
                weather: None,
                weather_after_half: None,
                step_ms: 500,
                burst_frames: None,
                shot_offset_s: None,
            }],
        };
        let mut runner = BenchRunner::new(route, false);
        let mut host = MaintainHost { maintained: 0, set_calls: 0 };
        runner.tick(0.05, &mut host); // WaitFadeIn -> Settle (set_camera #1)
        runner.tick(0.10, &mut host); // Settle (maintain #1)
        runner.tick(0.15, &mut host); // Settle -> Measure (maintain #2)
        runner.tick(0.10, &mut host); // Measure throttled (maintain #3)
        assert_eq!(host.set_calls, 1);
        assert_eq!(host.maintained, 3);
    }

    #[test]
    fn computes_median_p99_and_low_1pct_stats() {
        let mut samples: Vec<f64> = (0..99).map(|_| 10.0).collect();
        samples.push(50.0);
        samples.push(f64::NAN);
        samples.push(-1.0);
        let s = compute_stats(&samples).expect("stats");
        assert_eq!(s.samples, 100);
        assert!((s.median_ms - 10.0).abs() < 1e-9);
        assert!((s.p99_ms - 10.0).abs() < 1e-9);
        assert!((s.low_1pct_fps - 20.0).abs() < 1e-9);
        assert!((s.max_ms - 50.0).abs() < 1e-9);
        assert!(compute_stats(&[0.0, f64::INFINITY]).is_none());
    }

    #[test]
    fn runner_settles_measures_switches_env_shots_and_releases() {
        struct MockHost {
            faded: bool,
            shots: Vec<String>,
            envs: Vec<(Option<i32>, Option<u32>)>,
            logs: Vec<String>,
            released: bool,
            last_cam: [f32; 3],
        }
        impl BenchHost for MockHost {
            fn is_faded_in(&mut self) -> bool { self.faded }
            fn setup_zone(&mut self, _zone: &Zone, pos: [f32; 3]) { self.last_cam = pos; }
            fn set_camera(&mut self, pos: [f32; 3], _rot: [f32; 3]) { self.last_cam = pos; }
            fn set_env(&mut self, hour: Option<i32>, weather: Option<u32>) { self.envs.push((hour, weather)); }
            fn capture_shot(&mut self, zone_name: &str) { self.shots.push(zone_name.to_owned()); }
            fn release_camera(&mut self) { self.released = true; }
            fn log(&mut self, line: &str) { self.logs.push(line.to_owned()); }
        }
        let route = Route {
            name: "test".to_owned(),
            zones: vec![Zone {
                name: "z0".to_owned(),
                seconds: 2.0,
                settle_s: 1.0,
                start: [0.0, 0.0, 0.0],
                end: [10.0, 0.0, 0.0],
                rot: [0.0, 0.0, 0.0],
                hour: Some(12),
                hour_after_half: Some(22),
                weather: Some(1),
                weather_after_half: Some(2),
                step_ms: 0,
                burst_frames: None,
                shot_offset_s: None,
            }],
        };
        let mut runner = BenchRunner::new(route, true);
        let mut host = MockHost { faded: false, shots: vec![], envs: vec![], logs: vec![], released: false, last_cam: [0.0; 3] };
        runner.tick(0.5, &mut host);
        assert!(matches!(runner.phase(), Phase::WaitFadeIn));
        host.faded = true;
        runner.tick(0.5, &mut host); // enters Settle
        runner.tick(1.0, &mut host); // completes Settle -> Measure
        runner.tick(1.0, &mut host); // half-way -> shot + env switch
        runner.tick(1.0, &mut host); // completes -> Done
        assert!(runner.is_done());
        assert!(host.released);
        assert_eq!(host.shots, vec!["z0"]);
        assert_eq!(host.envs, vec![(Some(12), Some(1)), (Some(22), Some(2))]);
        assert!((host.last_cam[0] - 10.0).abs() < 1e-4);
        assert!(host.logs.iter().any(|l| l.contains("zone=z0 samples=2")));
    }

    #[test]
    fn shot_waits_for_minimum_settle_when_zone_settle_is_zero() {
        struct ShotHost {
            shots: Vec<String>,
        }
        impl BenchHost for ShotHost {
            fn is_faded_in(&mut self) -> bool { true }
            fn setup_zone(&mut self, _zone: &Zone, _pos: [f32; 3]) {}
            fn set_camera(&mut self, _pos: [f32; 3], _rot: [f32; 3]) {}
            fn set_env(&mut self, _hour: Option<i32>, _weather: Option<u32>) {}
            fn capture_shot(&mut self, zone_name: &str) { self.shots.push(zone_name.to_owned()); }
            fn release_camera(&mut self) {}
            fn log(&mut self, _line: &str) {}
        }
        assert!((shot_delay_in_measure_s(0.0, 4.0) - 0.5).abs() < 1e-9);
        assert!((shot_delay_in_measure_s(0.2, 4.0) - 0.3).abs() < 1e-9);
        assert_eq!(shot_delay_in_measure_s(1.0, 4.0), 0.0);
        assert!((shot_delay_in_measure_s(0.0, 0.6) - 0.3).abs() < 1e-9);

        let route = Route {
            name: "settle-shot".to_owned(),
            zones: vec![Zone {
                name: "z0".to_owned(),
                seconds: 2.0,
                settle_s: 0.0,
                start: [0.0; 3],
                end: [1.0, 0.0, 0.0],
                rot: [0.0; 3],
                hour: None,
                hour_after_half: None,
                weather: None,
                weather_after_half: None,
                step_ms: 0,
                burst_frames: None,
                shot_offset_s: None,
            }],
        };
        let mut runner = BenchRunner::new(route, true);
        let mut host = ShotHost { shots: vec![] };
        runner.tick(0.016, &mut host); // WaitFadeIn -> Settle
        runner.tick(0.016, &mut host); // Settle -> Measure (elapsed_s = 0.0)
        runner.tick(0.25, &mut host); // Measure tick at 0.0s -> still settling, no shot yet
        assert!(host.shots.is_empty(), "shot fired before minimum settle delay");
        runner.tick(0.30, &mut host); // Measure tick at 0.25s -> still < 0.5s
        assert!(host.shots.is_empty(), "shot fired at 0.25s < 0.5s");
        runner.tick(0.10, &mut host); // Measure tick at 0.55s >= 0.5s -> captures shot
        assert_eq!(host.shots, vec!["z0"]);
    }

    #[test]
    fn parse_shots_mode_supports_legacy_bool_burst_and_clamps() {
        assert_eq!(parse_shots_mode(None), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new(""))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("0"))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("off"))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("false"))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("no"))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("invalid"))), BenchShots::Off);
        assert_eq!(parse_shots_mode(Some(OsStr::new("1"))), BenchShots::RouteDefault);
        assert_eq!(parse_shots_mode(Some(OsStr::new("ON"))), BenchShots::RouteDefault);
        assert_eq!(parse_shots_mode(Some(OsStr::new("true"))), BenchShots::RouteDefault);
        assert_eq!(parse_shots_mode(Some(OsStr::new("yes"))), BenchShots::RouteDefault);
        assert_eq!(parse_shots_mode(Some(OsStr::new("burst"))), BenchShots::Burst(DEFAULT_BURST_FRAMES));
        assert_eq!(parse_shots_mode(Some(OsStr::new(" BURST "))), BenchShots::Burst(DEFAULT_BURST_FRAMES));
        assert_eq!(parse_shots_mode(Some(OsStr::new("2"))), BenchShots::Burst(2));
        assert_eq!(parse_shots_mode(Some(OsStr::new("8"))), BenchShots::Burst(8));
        assert_eq!(parse_shots_mode(Some(OsStr::new("64"))), BenchShots::Burst(MAX_BURST_FRAMES));
        assert_eq!(parse_shots_mode(Some(OsStr::new("99999"))), BenchShots::Burst(MAX_BURST_FRAMES));
    }

    #[test]
    fn perf_mode_off_overrides_route_burst_frames() {
        let mut z = Zone {
            name: "z0".to_owned(),
            seconds: 5.0,
            settle_s: 1.0,
            start: [0.0; 3],
            end: [0.0; 3],
            rot: [0.0; 3],
            hour: None,
            hour_after_half: None,
            weather: None,
            weather_after_half: None,
            step_ms: 0,
            burst_frames: Some(8),
            shot_offset_s: None,
        };
        assert_eq!(z.resolved_burst_frames(BenchShots::Off), 0);
        assert_eq!(z.resolved_burst_frames(BenchShots::RouteDefault), 8);
        assert_eq!(z.resolved_burst_frames(BenchShots::Burst(6)), 6);
        z.burst_frames = Some(0);
        assert_eq!(z.resolved_burst_frames(BenchShots::RouteDefault), 0);
        assert_eq!(z.resolved_burst_frames(BenchShots::Burst(8)), 0);
        z.burst_frames = None;
        assert_eq!(z.resolved_burst_frames(BenchShots::RouteDefault), 1);
        assert_eq!(z.resolved_burst_frames(BenchShots::Burst(8)), 8);
    }

    #[test]
    fn route_json_parses_burst_frames_and_shot_offset_s() {
        let raw = r#"{
            "name": "burst-route",
            "burst_frames": 8,
            "zones": [
                { "name": "warmup", "seconds": 3, "start": [0, 0, 0], "burst_frames": 0 },
                { "name": "pan", "seconds": 4, "start": [0, 0, 0], "end": [10, 0, 0], "shot_offset_s": 1.25 },
                { "name": "clamped", "seconds": 4, "start": [0, 0, 0], "burst_frames": 99 }
            ]
        }"#;
        let r = parse_route_json(raw).expect("burst route");
        assert_eq!(r.zones[0].burst_frames, Some(0));
        assert_eq!(r.zones[0].shot_offset_s, None);
        assert_eq!(r.zones[1].burst_frames, Some(8));
        assert_eq!(r.zones[1].shot_offset_s, Some(1.25));
        assert_eq!(r.zones[2].burst_frames, Some(MAX_BURST_FRAMES));
    }

    #[test]
    fn zone_burst_filename_preserves_legacy_single_and_formats_burst() {
        assert_eq!(zone_burst_filename(1, "Island Road", 0, 1), "01-island-road.png");
        assert_eq!(zone_burst_filename(1, "Island Road", 0, 8), "01-island-road_f00.png");
        assert_eq!(zone_burst_filename(12, "Downtown_Loop", 7, 8), "12-downtown_loop_f07.png");
    }

    #[test]
    fn motion_zone_delays_burst_past_zero_even_when_settled() {
        assert_eq!(shot_delay_in_measure_s(1.0, 4.0), 0.0);
        let moving = Zone {
            name: "pan".to_owned(),
            seconds: 4.0,
            settle_s: 2.0,
            start: [0.0, 0.0, 0.0],
            end: [20.0, 0.0, 0.0],
            rot: [0.0; 3],
            hour: None,
            hour_after_half: None,
            weather: None,
            weather_after_half: None,
            step_ms: 0,
            burst_frames: Some(8),
            shot_offset_s: None,
        };
        assert!((zone_shot_delay_s(&moving) - 0.5).abs() < 1e-9);

        let mut capped = moving.clone();
        capped.shot_offset_s = Some(3.9);
        assert!((zone_shot_delay_s(&capped) - 3.5).abs() < 1e-9);

        let mut stationary = moving;
        stationary.end = stationary.start;
        assert_eq!(zone_shot_delay_s(&stationary), 0.0);
        stationary.shot_offset_s = Some(3.9);
        assert!((zone_shot_delay_s(&stationary) - 3.6).abs() < 1e-9);
    }

    #[test]
    fn runner_grace_wait_preserves_samples_and_extrapolates_moving_camera() {
        struct GraceHost {
            bursts: Vec<(usize, String, u8)>,
            remaining: u8,
            cancels: usize,
            cams: Vec<[f32; 3]>,
        }
        impl BenchHost for GraceHost {
            fn is_faded_in(&mut self) -> bool { true }
            fn setup_zone(&mut self, _zone: &Zone, _pos: [f32; 3]) {}
            fn set_camera(&mut self, pos: [f32; 3], _rot: [f32; 3]) { self.cams.push(pos); }
            fn set_env(&mut self, _hour: Option<i32>, _weather: Option<u32>) {}
            fn capture_shot(&mut self, _zone_name: &str) {}
            fn capture_burst_at(&mut self, idx: usize, zone_name: &str, count: u8) {
                self.bursts.push((idx, zone_name.to_owned(), count));
                self.remaining = count;
            }
            fn is_burst_active(&self) -> bool { self.remaining > 0 }
            fn cancel_burst(&mut self) {
                self.cancels += 1;
                self.remaining = 0;
            }
            fn release_camera(&mut self) {}
            fn log(&mut self, _line: &str) {}
        }

        let route = Route {
            name: "grace".to_owned(),
            zones: vec![Zone {
                name: "pan".to_owned(),
                seconds: 2.0,
                settle_s: 0.0,
                start: [0.0, 0.0, 0.0],
                end: [20.0, 0.0, 0.0],
                rot: [0.0; 3],
                hour: None,
                hour_after_half: None,
                weather: None,
                weather_after_half: None,
                step_ms: 0,
                burst_frames: Some(8),
                shot_offset_s: Some(1.5),
            }],
        };
        let mut runner = BenchRunner::new_with_mode(route, BenchShots::Burst(8));
        let mut host = GraceHost { bursts: vec![], remaining: 0, cancels: 0, cams: vec![] };
        runner.tick(0.016, &mut host); // WaitFadeIn -> Settle
        runner.tick(0.016, &mut host); // Settle -> Measure
        runner.tick(1.0, &mut host); // Measure [0.0 -> 1.0]: sample #1
        runner.tick(0.6, &mut host); // Measure [1.0 -> 1.6]: sample #2 (not >= 1.5 at start yet)
        assert!(host.bursts.is_empty());
        runner.tick(0.5, &mut host); // Measure [1.6 -> 2.1]: triggers burst, sample #3, enters grace!
        assert_eq!(host.bursts, vec![(1, "pan".to_owned(), 8)]);
        assert!(!runner.is_done(), "must stay in grace while burst is active");
        let cam_grace_1 = *host.cams.last().unwrap();
        assert!((cam_grace_1[0] - 21.0).abs() < 1e-3, "expected extrapolated x=21, got {}", cam_grace_1[0]);

        // Tick further into grace: samples must NOT grow, camera keeps extrapolating linearly.
        runner.tick(0.5, &mut host); // [2.1 -> 2.6]
        assert!(!runner.is_done());
        let cam_grace_2 = *host.cams.last().unwrap();
        assert!((cam_grace_2[0] - 26.0).abs() < 1e-3, "expected extrapolated x=26, got {}", cam_grace_2[0]);

        // Exceed MAX_BURST_GRACE_S (2.0 + 5.0 = 7.0): exits grace and cancels burst.
        runner.tick(4.5, &mut host); // [2.6 -> 7.1] >= 7.0
        assert!(runner.is_done());
        assert_eq!(host.cancels, 1);

        let report = runner.build_report(ReportMeta {
            timestamp_utc: "2026-12-29T00:00:00Z".to_owned(),
            commit_sha: "abc1234".to_owned(),
            adapter_name: None,
            driver_version: None,
            console_profile: "series-x".to_owned(),
        });
        assert_eq!(report.zones[0].stats.samples, 3);
        assert_eq!(report.total.as_ref().unwrap().samples, 3);
    }
}
