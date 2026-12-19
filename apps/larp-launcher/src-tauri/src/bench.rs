//! Step 4A benchmark report loader (`schema_version: 1`), route validator/discovery,
//! live stdout progress parser, and safe zone screenshot reader.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::paths::{ResolvedPaths, is_reparse_point, read_image_data_uri};

const MAX_BENCH_JSON_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BENCH_SHOT_BYTES: u64 = 12 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchFrameStats {
    pub samples: usize,
    pub avg_fps: f64,
    pub low_1pct_fps: f64,
    pub median_ms: f64,
    pub p99_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchZoneReport {
    pub name: String,
    pub samples: usize,
    pub avg_fps: f64,
    pub low_1pct_fps: f64,
    pub median_ms: f64,
    pub p99_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

/// On-disk Step 4A `schema_version: 1` JSON report format (`snake_case`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
struct DiskBenchReport {
    schema_version: u32,
    timestamp_utc: String,
    commit_sha: String,
    route_name: String,
    #[serde(default)]
    adapter_name: Option<String>,
    #[serde(default)]
    driver_version: Option<String>,
    console_profile: String,
    shots_enabled: bool,
    zones: Vec<BenchZoneReport>,
    #[serde(default)]
    total: Option<BenchFrameStats>,
}

/// Launcher DTO sent to the React frontend (`camelCase`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchZoneDto {
    pub index: usize,
    pub name: String,
    pub samples: usize,
    pub avg_fps: f64,
    pub low_1pct_fps: f64,
    pub median_ms: f64,
    pub p99_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub shot_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchStatsDto {
    pub samples: usize,
    pub avg_fps: f64,
    pub low_1pct_fps: f64,
    pub median_ms: f64,
    pub p99_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

impl From<BenchFrameStats> for BenchStatsDto {
    fn from(s: BenchFrameStats) -> Self {
        Self {
            samples: s.samples,
            avg_fps: s.avg_fps,
            low_1pct_fps: s.low_1pct_fps,
            median_ms: s.median_ms,
            p99_ms: s.p99_ms,
            min_ms: s.min_ms,
            max_ms: s.max_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReportDto {
    pub id: String,
    pub file_name: String,
    pub path: String,
    pub schema_version: u32,
    pub timestamp_utc: String,
    pub commit_sha: String,
    pub route_name: String,
    pub adapter_name: Option<String>,
    pub driver_version: Option<String>,
    pub console_profile: String,
    pub shots_enabled: bool,
    pub shots_dir: Option<String>,
    pub zones: Vec<BenchZoneDto>,
    pub total: Option<BenchStatsDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchRouteInfo {
    pub path: String,
    pub name: String,
    pub zone_count: usize,
    pub zone_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BenchRunStatus {
    Idle,
    Running,
    Done,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchProgressPayload {
    pub running: bool,
    pub status: BenchRunStatus,
    pub route_name: String,
    pub current_zone_index: usize,
    pub total_zones: usize,
    pub current_zone_name: String,
    pub completed_zones: Vec<BenchZoneDto>,
    pub elapsed_ms: u64,
    pub shots_enabled: bool,
    pub report_path: Option<String>,
    pub message: String,
}

impl Default for BenchProgressPayload {
    fn default() -> Self {
        Self {
            running: false,
            status: BenchRunStatus::Idle,
            route_name: String::new(),
            current_zone_index: 0,
            total_zones: 0,
            current_zone_name: String::new(),
            completed_zones: Vec::new(),
            elapsed_ms: 0,
            shots_enabled: false,
            report_path: None,
            message: String::new(),
        }
    }
}

/// Mirrors `crates/larp-game/src/bench.rs::sanitize_filename_segment`.
pub fn sanitize_filename_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "zone".to_owned()
    } else {
        trimmed
    }
}

/// Mirrors `crates/larp-game/src/bench.rs::zone_shot_filename`.
pub fn zone_shot_filename(zone_index_1based: usize, zone_name: &str) -> String {
    format!(
        "{zone_index_1based:02}-{}.png",
        sanitize_filename_segment(zone_name)
    )
}

fn find_matching_shots_dir(logs_dir: &Path, report_stem: &str, route_name: &str) -> Option<PathBuf> {
    let shots_root = logs_dir.join("bench-shots");
    if !shots_root.is_dir() {
        return None;
    }
    // Extract `YYYYMMDD-HHMMSS` prefix from `<stamp>-<shortsha>-<route>.json`
    let stamp_prefix: Option<String> = {
        let parts: Vec<&str> = report_stem.splitn(3, '-').collect();
        if parts.len() >= 2 && parts[0].len() == 8 && parts[1].len() == 6 {
            Some(format!("{}-{}", parts[0], parts[1]))
        } else {
            None
        }
    };
    let route_slug = sanitize_filename_segment(route_name);
    let expected = stamp_prefix.as_deref().map(|s| format!("{s}-{route_slug}"));
    if let Some(ref name) = expected {
        let exact = shots_root.join(name);
        if exact.is_dir() {
            return Some(exact);
        }
    }
    if let Some(ref stamp) = stamp_prefix {
        let ok = fs::read_dir(&shots_root).ok()?;
        for entry in ok.flatten() {
            let p = entry.path();
            if p.is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(stamp))
            {
                return Some(p);
            }
        }
    }
    None
}

/// Parses a Step 4A `schema_version: 1` JSON report string into a `BenchReportDto`.
pub fn parse_bench_report_json(
    text: &str,
    path: &Path,
    logs_dir: Option<&Path>,
) -> Result<BenchReportDto, String> {
    let disk: DiskBenchReport = serde_json::from_str(text)
        .map_err(|e| format!("Invalid benchmark JSON ({}): {e}", path.display()))?;
    if disk.schema_version != 1 {
        return Err(format!(
            "Unsupported benchmark report schema_version {} (expected 1).",
            disk.schema_version
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report.json")
        .to_owned();
    let stem = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("report");
    let shots_dir_path = if disk.shots_enabled {
        logs_dir.and_then(|l| find_matching_shots_dir(l, stem, &disk.route_name))
    } else {
        None
    };

    let zones = disk
        .zones
        .into_iter()
        .enumerate()
        .map(|(i, z)| {
            let idx = i + 1;
            let shot_file = shots_dir_path.as_ref().and_then(|dir| {
                let candidate = zone_shot_filename(idx, &z.name);
                let full = dir.join(&candidate);
                full.is_file().then_some(candidate)
            });
            BenchZoneDto {
                index: idx,
                name: z.name,
                samples: z.samples,
                avg_fps: z.avg_fps,
                low_1pct_fps: z.low_1pct_fps,
                median_ms: z.median_ms,
                p99_ms: z.p99_ms,
                min_ms: z.min_ms,
                max_ms: z.max_ms,
                shot_file,
            }
        })
        .collect();

    Ok(BenchReportDto {
        id: file_name.clone(),
        file_name,
        path: path.to_string_lossy().into_owned(),
        schema_version: disk.schema_version,
        timestamp_utc: disk.timestamp_utc,
        commit_sha: disk.commit_sha,
        route_name: disk.route_name,
        adapter_name: disk.adapter_name,
        driver_version: disk.driver_version,
        console_profile: disk.console_profile,
        shots_enabled: disk.shots_enabled,
        shots_dir: shots_dir_path.map(|p| p.to_string_lossy().into_owned()),
        zones,
        total: disk.total.map(Into::into),
    })
}

pub fn read_bench_report_file(path: &Path, logs_dir: Option<&Path>) -> Result<BenchReportDto, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to stat benchmark report {}: {e}", path.display()))?;
    if !meta.is_file() || is_reparse_point(&meta) {
        return Err("Refusing non-regular or symlinked benchmark report.".to_owned());
    }
    if meta.len() > MAX_BENCH_JSON_BYTES {
        return Err("Benchmark report exceeds 4 MiB safety limit.".to_owned());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading benchmark report {}: {e}", path.display()))?;
    parse_bench_report_json(&text, path, logs_dir)
}

/// Lists all valid `schema_version: 1` benchmark JSON reports under `<logs_dir>/bench-results/`,
/// sorted newest-first by `timestamp_utc` (tie-broken by mtime descending).
pub fn list_bench_reports(logs_dir: &Path) -> Vec<BenchReportDto> {
    let dir = logs_dir.join("bench-results");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut items: Vec<(String, u128, BenchReportDto)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension()
            .and_then(|e| e.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        if let Ok(dto) = read_bench_report_file(&p, Some(logs_dir)) {
            items.push((dto.timestamp_utc.clone(), mtime, dto));
        }
    }
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    items.into_iter().map(|(_, _, dto)| dto).collect()
}

/// Safely reads a captured zone screenshot inside `<logs_dir>/bench-shots/` as a PNG data URI.
pub fn read_bench_screenshot(
    logs_dir: &Path,
    shots_dir: &str,
    shot_file: &str,
) -> Result<String, String> {
    if shot_file.contains(['/', '\\']) || shot_file.contains("..") {
        return Err("Invalid screenshot filename.".to_owned());
    }
    let root = fs::canonicalize(logs_dir.join("bench-shots"))
        .map_err(|_| "bench-shots directory does not exist.".to_owned())?;
    let candidate = fs::canonicalize(Path::new(shots_dir).join(shot_file))
        .map_err(|_| "Screenshot file not found.".to_owned())?;
    if !candidate.starts_with(&root) {
        return Err("Refusing screenshot path outside logs/bench-shots.".to_owned());
    }
    if candidate
        .extension()
        .and_then(|e| e.to_str())
        .is_none_or(|ext| !ext.eq_ignore_ascii_case("png"))
    {
        return Err("Only PNG benchmark screenshots are supported.".to_owned());
    }
    read_image_data_uri(&candidate, MAX_BENCH_SHOT_BYTES)
}

/// Validates a benchmark route JSON file and returns summary metadata.
pub fn validate_bench_route(path: &Path) -> Result<BenchRouteInfo, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Route file not accessible ({}): {e}", path.display()))?;
    if !meta.is_file() || is_reparse_point(&meta) {
        return Err("Route must be a plain local JSON file.".to_owned());
    }
    if meta.len() > MAX_BENCH_JSON_BYTES {
        return Err("Route JSON exceeds 4 MiB limit.".to_owned());
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading route JSON {}: {e}", path.display()))?;
    let val: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid route JSON syntax: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "Route JSON root must be an object.".to_owned())?;
    let route_obj = if obj.get("zones").is_some() {
        obj
    } else if let Some(first) = obj
        .get("routes")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_object())
    {
        first
    } else {
        return Err(
            "Route JSON must contain a 'zones' array or non-empty 'routes' array.".to_owned(),
        );
    };
    fn non_empty_str(v: &serde_json::Value) -> Option<&str> {
        v.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let name = route_obj
        .get("name")
        .and_then(non_empty_str)
        .or_else(|| obj.get("name").and_then(non_empty_str))
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("unnamed-route")
        .to_owned();
    let zones_arr = route_obj
        .get("zones")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Route JSON must contain a 'zones' array.".to_owned())?;
    if zones_arr.is_empty() {
        return Err("Route JSON contains zero zones.".to_owned());
    }
    let zone_names: Vec<String> = zones_arr
        .iter()
        .enumerate()
        .map(|(i, z)| {
            z.get("name")
                .and_then(non_empty_str)
                .or_else(|| z.get("part").and_then(non_empty_str))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("zone-{}", i + 1))
        })
        .collect();
    Ok(BenchRouteInfo {
        path: path.to_string_lossy().into_owned(),
        name,
        zone_count: zone_names.len(),
        zone_names,
    })
}

/// Auto-discovers `virage-reference.json` relative to resolved launcher/data directories.
pub fn discover_bench_route(resolved: &ResolvedPaths) -> Option<BenchRouteInfo> {
    let mut candidates = Vec::new();
    if let Some(root) = resolved.larp_root.as_deref() {
        let r = Path::new(root);
        candidates.push(r.join("routes").join("virage-reference.json"));
        candidates.push(r.join("virage-reference.json"));
        candidates.push(r.join("bench").join("virage-reference.json"));
    }
    if let Some(exe) = resolved.larp_exe.as_deref()
        && let Some(dir) = Path::new(exe).parent()
    {
        candidates.push(dir.join("routes").join("virage-reference.json"));
        candidates.push(dir.join("virage-reference.json"));
    }
    if let Some(data) = resolved.data_dir.as_deref() {
        let d = Path::new(data);
        candidates.push(d.join("routes").join("virage-reference.json"));
        candidates.push(d.join("virage-reference.json"));
    }
    if let Some(logs) = resolved.logs_dir.as_deref() {
        let l = Path::new(logs);
        candidates.push(l.join("virage-reference.json"));
    }
    for cand in candidates {
        if cand.is_file()
            && let Ok(info) = validate_bench_route(&cand)
        {
            return Some(info);
        }
    }
    None
}

/// Parsed live stdout events emitted by Step 4A (`crates/larp-game/src/bench.rs` & `apps/larp/src/bench.rs`).
#[derive(Debug, Clone, PartialEq)]
pub enum BenchLineEvent {
    Started { route: String, total_zones: usize },
    ZoneReady { zone_name: String },
    ZoneStats { zone: BenchZoneDto },
    Finished { route: String },
    ReportWritten { path: String },
}

fn parse_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=");
    let pos = line.find(&needle)?;
    let rest = &line[pos + needle.len()..];
    Some(rest.split_whitespace().next().unwrap_or(""))
}

pub fn parse_bench_line(raw: &str) -> Option<BenchLineEvent> {
    let line = raw.trim();
    if let Some(pos) = line.find("bench: route=") {
        let seg = &line[pos..];
        let route = parse_kv(seg, "route")?.to_owned();
        if seg.contains(" started ")
            && let Some(z_str) = parse_kv(seg, "zones")
            && let Ok(total_zones) = z_str.parse::<usize>()
        {
            return Some(BenchLineEvent::Started { route, total_zones });
        }
        if seg.ends_with(" finished") || seg.contains(" finished ") {
            return Some(BenchLineEvent::Finished { route });
        }
    }
    if line.contains("LARP_BENCH_ROUTE: zone camera ready")
        && let Some(z) = parse_kv(line, "zone")
    {
        return Some(BenchLineEvent::ZoneReady {
            zone_name: z.trim_matches('"').to_owned(),
        });
    }
    if let Some(pos) = line.find("bench: zone=") {
        let seg = &line[pos..];
        let name = parse_kv(seg, "zone")?.to_owned();
        if name.eq_ignore_ascii_case("TOTAL") {
            return None;
        }
        let samples = parse_kv(seg, "samples")?.parse::<usize>().ok()?;
        let avg_fps = parse_kv(seg, "avg_fps")?.parse::<f64>().ok()?;
        let low_1pct_fps = parse_kv(seg, "low_1pct_fps")?.parse::<f64>().ok()?;
        let median_ms = parse_kv(seg, "median_ms")?.parse::<f64>().ok()?;
        let p99_ms = parse_kv(seg, "p99_ms")?.parse::<f64>().ok()?;
        let min_ms = parse_kv(seg, "min_ms")?.parse::<f64>().ok()?;
        let max_ms = parse_kv(seg, "max_ms")?.parse::<f64>().ok()?;
        return Some(BenchLineEvent::ZoneStats {
            zone: BenchZoneDto {
                index: 0,
                name,
                samples,
                avg_fps,
                low_1pct_fps,
                median_ms,
                p99_ms,
                min_ms,
                max_ms,
                shot_file: None,
            },
        });
    }
    if let Some(pos) = line.find("bench: report written path=") {
        let p = line[pos + "bench: report written path=".len()..].trim();
        if !p.is_empty() {
            return Some(BenchLineEvent::ReportWritten {
                path: p.to_owned(),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "larp-launcher-bench-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const SAMPLE_REPORT: &str = r#"{
  "schema_version": 1,
  "timestamp_utc": "2026-12-19T12:00:00Z",
  "commit_sha": "8425938",
  "route_name": "virage-reference",
  "adapter_name": "Intel(R) Arc(TM) B580 Graphics",
  "driver_version": "32.0.101.9175",
  "console_profile": "series-s",
  "shots_enabled": true,
  "zones": [
    {
      "name": "island-road",
      "samples": 300,
      "avg_fps": 26.41,
      "low_1pct_fps": 15.40,
      "median_ms": 37.850,
      "p99_ms": 64.930,
      "min_ms": 28.100,
      "max_ms": 79.200
    },
    {
      "name": "coast",
      "samples": 280,
      "avg_fps": 29.10,
      "low_1pct_fps": 18.25,
      "median_ms": 34.360,
      "p99_ms": 54.790,
      "min_ms": 25.000,
      "max_ms": 68.400
    }
  ],
  "total": {
    "samples": 580,
    "avg_fps": 27.71,
    "low_1pct_fps": 16.30,
    "median_ms": 36.100,
    "p99_ms": 61.200,
    "min_ms": 25.000,
    "max_ms": 79.200
  }
}"#;

    #[test]
    fn parses_step4a_schema_v1_report_and_links_shots() {
        let root = temp_dir("report-v1");
        let results = root.join("bench-results");
        let shots = root.join("bench-shots").join("20261219-120000-virage-reference");
        fs::create_dir_all(&results).unwrap();
        fs::create_dir_all(&shots).unwrap();
        let report_path = results.join("20261219-120000-8425938-virage-reference.json");
        fs::write(&report_path, SAMPLE_REPORT).unwrap();
        fs::write(shots.join("01-island-road.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();

        let dto = read_bench_report_file(&report_path, Some(&root)).expect("parse ok");
        assert_eq!(dto.schema_version, 1);
        assert_eq!(dto.commit_sha, "8425938");
        assert_eq!(dto.route_name, "virage-reference");
        assert_eq!(
            dto.adapter_name.as_deref(),
            Some("Intel(R) Arc(TM) B580 Graphics")
        );
        assert_eq!(dto.driver_version.as_deref(), Some("32.0.101.9175"));
        assert_eq!(dto.console_profile, "series-s");
        assert!(dto.shots_enabled);
        assert_eq!(dto.zones.len(), 2);
        assert_eq!(dto.zones[0].index, 1);
        assert_eq!(dto.zones[0].shot_file.as_deref(), Some("01-island-road.png"));
        assert!(dto.zones[1].shot_file.is_none());
        assert!((dto.zones[0].avg_fps - 26.41).abs() < 0.001);
        assert!((dto.zones[0].low_1pct_fps - 15.40).abs() < 0.001);
        assert!(dto.total.is_some());

        let listed = list_bench_reports(&root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, dto.id);

        // Screenshot reader enforces containment inside logs/bench-shots.
        let uri = read_bench_screenshot(&root, dto.shots_dir.as_deref().unwrap(), "01-island-road.png")
            .expect("screenshot readable");
        assert!(uri.starts_with("data:image/png;base64,"));
        assert!(read_bench_screenshot(&root, dto.shots_dir.as_deref().unwrap(), "../escape.png").is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_wrong_schema_version() {
        let bad = SAMPLE_REPORT.replace("\"schema_version\": 1", "\"schema_version\": 99");
        let err = parse_bench_report_json(&bad, Path::new("bad.json"), None).unwrap_err();
        assert!(err.contains("99"));
    }

    #[test]
    fn parses_live_bench_stdout_events() {
        assert_eq!(
            parse_bench_line("2026-12-19T12:00:00Z INFO bench: route=virage-reference started zones=6"),
            Some(BenchLineEvent::Started {
                route: "virage-reference".to_owned(),
                total_zones: 6
            })
        );
        assert_eq!(
            parse_bench_line("INFO LARP_BENCH_ROUTE: zone camera ready zone=coast cam=1"),
            Some(BenchLineEvent::ZoneReady {
                zone_name: "coast".to_owned()
            })
        );
        match parse_bench_line(
            "INFO bench: zone=coast samples=300 avg_fps=29.10 low_1pct_fps=18.25 median_ms=34.360 p99_ms=54.790 min_ms=25.000 max_ms=68.400",
        ) {
            Some(BenchLineEvent::ZoneStats { zone }) => {
                assert_eq!(zone.name, "coast");
                assert_eq!(zone.samples, 300);
                assert!((zone.low_1pct_fps - 18.25).abs() < 0.001);
            }
            other => panic!("unexpected parse result: {other:?}"),
        }
        assert_eq!(
            parse_bench_line("INFO bench: zone=TOTAL samples=1800 avg_fps=27.0 low_1pct_fps=15.0 median_ms=37.0 p99_ms=60.0 min_ms=20.0 max_ms=80.0"),
            None
        );
        assert_eq!(
            parse_bench_line("INFO bench: report written path=D:\\Runners\\logs\\bench-results\\out.json"),
            Some(BenchLineEvent::ReportWritten {
                path: r"D:\Runners\logs\bench-results\out.json".to_owned()
            })
        );
    }

    #[test]
    fn validates_route_json_metadata() {
        let root = temp_dir("route");
        let p = root.join("virage-reference.json");
        fs::write(
            &p,
            r#"{"name":"virage-reference","zones":[{"name":"downtown"},{"name":"coast"}]}"#,
        )
        .unwrap();
        let info = validate_bench_route(&p).expect("valid route");
        assert_eq!(info.name, "virage-reference");
        assert_eq!(info.zone_count, 2);
        assert_eq!(info.zone_names, vec!["downtown", "coast"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validates_kelvaroq_virage_tracks_route_json() {
        let root = temp_dir("route-virage-tracks");
        let p = root.join("virage-reference.json");
        fs::write(
            &p,
            r#"{
                "format": "kelvaroq-virage-tracks",
                "version": 1,
                "routes": [
                    {
                        "name": "virage-reference",
                        "zones": [
                            { "part": "island-road", "pass": "day-night", "seconds": 60 },
                            { "part": "downtown", "pass": "day-night", "seconds": 60 },
                            { "name": "named-override", "part": "ignored-part" },
                            { "pass": "day-night" }
                        ]
                    }
                ]
            }"#,
        )
        .unwrap();
        let info = validate_bench_route(&p).expect("valid kelvaroq-virage-tracks route");
        assert_eq!(info.name, "virage-reference");
        assert_eq!(info.zone_count, 4);
        assert_eq!(
            info.zone_names,
            vec!["island-road", "downtown", "named-override", "zone-4"]
        );

        let fallback = root.join("my-custom-route.json");
        fs::write(
            &fallback,
            r#"{"format":"kelvaroq-virage-tracks","routes":[{"name":"  ","zones":[{"part":"coast"}]}]}"#,
        )
        .unwrap();
        let info = validate_bench_route(&fallback).expect("valid route with file-stem fallback");
        assert_eq!(info.name, "my-custom-route");
        assert_eq!(info.zone_count, 1);
        assert_eq!(info.zone_names, vec!["coast"]);

        let empty_routes = root.join("empty-routes.json");
        fs::write(&empty_routes, r#"{"format":"kelvaroq-virage-tracks","routes":[]}"#).unwrap();
        assert!(validate_bench_route(&empty_routes).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
