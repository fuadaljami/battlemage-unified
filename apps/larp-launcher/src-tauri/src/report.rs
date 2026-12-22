use crate::{
    AppState, Reply, blocking,
    doctor::{self, sanitize_privacy},
    incidents,
    paths::{ResolvedPaths, base64_encode, is_reparse_point},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, UNIX_EPOCH},
};
use tauri::State;

type Files = BTreeMap<&'static str, Vec<u8>>;
struct IncidentReport {
    token: u64,
    logs: PathBuf,
    files: Files,
    summary: String,
    snapshot: Files,
    csv: Option<Vec<u8>>,
    id: String,
}
static REVIEW: Mutex<Option<IncidentReport>> = Mutex::new(None);

fn scrub(v: &mut Value) {
    match v {
        Value::String(s) => *s = sanitize_privacy(s),
        Value::Object(o) => o.values_mut().for_each(scrub),
        Value::Array(a) => a.iter_mut().for_each(scrub),
        _ => {}
    }
}
fn text(bytes: &[u8]) -> Vec<u8> {
    sanitize_privacy(&doctor::decode_log_bytes(bytes)).into_bytes()
}

pub fn source(logs: &Path, crash: bool) -> PathBuf {
    let root = logs.join("incidents");
    let failed = incidents::failed(&root).pop();
    if root.join("active/incident.json").is_file() {
        return root.join("active");
    }
    if crash && let Some(p) = &failed {
        return p.clone();
    }
    [failed, Some(root.join("last"))]
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some((
                fs::metadata(d.join("incident.json"))
                    .ok()?
                    .modified()
                    .ok()?,
                d,
            ))
        })
        .max()
        .map(|(_, d)| d)
        .unwrap_or_else(|| logs.to_owned())
}

fn matching_all(dir: &Path, prefix: &str, ext: &str, start: u64, end: u64) -> Vec<PathBuf> {
    if start == 0
        || fs::symlink_metadata(dir)
            .ok()
            .is_none_or(|m| is_reparse_point(&m))
    {
        return Vec::new();
    }
    let win_start = start.saturating_sub(2);
    let win_end = end.saturating_add(5);
    let prefix_low = prefix.to_ascii_lowercase();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let m = e.metadata().ok()?;
            let t = m
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs();
            let fname = p.file_name()?.to_str()?;
            let ext_str = p.extension()?.to_str()?;
            if !m.is_file()
                || is_reparse_point(&m)
                || !(win_start..=win_end).contains(&t)
                || !fname.to_ascii_lowercase().starts_with(&prefix_low)
                || !ext_str.eq_ignore_ascii_case(ext)
            {
                return None;
            }
            if ext.eq_ignore_ascii_case("bmp") {
                let side = fs::symlink_metadata(p.with_extension("txt")).ok()?;
                let time = side
                    .modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_secs();
                if is_reparse_point(&side)
                    || !side.is_file()
                    || !(win_start..=win_end).contains(&time)
                    || m.len() > 64 * 1024 * 1024
                {
                    return None;
                }
            }
            Some((t, p))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, p)| p).collect()
}

fn matching(dir: &Path, prefix: &str, ext: &str, start: u64, end: u64) -> Option<PathBuf> {
    matching_all(dir, prefix, ext, start, end).into_iter().next()
}

// F12 produces bottom-up, 24-bit BI_RGB. Keep the full image on the backend.
fn thumbnail(b: &[u8]) -> Option<String> {
    let mut out = b.get(..54)?.to_vec();
    let w = u32::from_le_bytes(b[18..22].try_into().ok()?) as usize;
    let h = u32::from_le_bytes(b[22..26].try_into().ok()?) as usize;
    if w == 0 || h == 0 || w > 16384 || h > 16384 || b[28] != 24 {
        return None;
    }
    let stride = (w * 3 + 3) & !3;
    if b.len() != 54 + stride * h {
        return None;
    }
    let width = 192usize;
    let height = (h * width / w).clamp(1, 384);
    for y in 0..height {
        for x in 0..width {
            let offset = 54 + (y * h / height) * stride + (x * w / width) * 3;
            out.extend_from_slice(&b[offset..offset + 3]);
        }
    }
    let size = out.len() as u32;
    for (i, n) in [
        (2, size),
        (18, width as u32),
        (22, height as u32),
        (34, size - 54),
    ] {
        out[i..i + 4].copy_from_slice(&n.to_le_bytes());
    }
    Some(format!("data:image/bmp;base64,{}", base64_encode(&out)))
}

fn csv(path: &Path) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = doctor::read_file_or_tail(path, LIMIT).ok()?;
    if file.metadata().ok()?.len() > LIMIT {
        let mut header = Vec::new();
        std::io::BufReader::new(file.take(16384))
            .read_until(b'\n', &mut header)
            .ok()?;
        if !header.ends_with(b"\n") {
            return None;
        }
        header.extend_from_slice(&bytes[bytes.iter().position(|b| *b == b'\n')? + 1..]);
        bytes = header;
    }
    Some(text(&bytes))
}

fn load_incident_meta(dir: &Path) -> (Value, String) {
    let mut meta: Value = fs::read(dir.join("incident.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| {
            json!({
                "schema_version": 1, "incident_id": format!("manual-{}", incidents::now()),
                "utc": doctor::format_utc_timestamp(incidents::now()), "pid": null,
                "runtime_commit": null, "exit_code": null, "profile": null, "diagnosis": null,
                "effective_settings_known": false, "repair_attempted": false
            })
        });
    if !meta.is_object() {
        meta = json!({"schema_version":1,"incident_id":"manual"});
    }
    let id = meta["incident_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .unwrap_or("manual")
        .to_string();
    (meta, id)
}

fn format_summary(id: &str, symptom: &str, meta: &Value) -> String {
    let d = &meta["diagnosis"];
    let mut facts = Vec::new();
    if let Some(code) = d["reasonCode"].as_str() {
        facts.push(format!("Reason {code}"));
    }
    if let Some(vram) = d["vramSummary"].as_str() {
        facts.push(format!("VRAM {vram}"));
    }
    if let Some(inf) = d["inFlightSummary"].as_str() {
        facts.push(format!("In-flight {inf}"));
    }
    if let Some(shader) = d["hangingShader"].as_str() {
        facts.push(format!("DRED {shader}"));
    } else if let Some(dred) = d["dredEnabled"].as_bool() {
        facts.push(if dred { "DRED on".to_owned() } else { "DRED off".to_owned() });
    }
    let facts_line = if facts.is_empty() {
        String::new()
    } else {
        format!("\n{}", facts.join(" · "))
    };
    sanitize_privacy(&format!(
        "Battlemage {} · {} · {}\n{} · {} · {} · {}\n{}{}\n{}",
        env!("CARGO_PKG_VERSION"),
        id,
        symptom,
        meta["runtime_commit"].as_str().unwrap_or("Unknown runtime"),
        meta["gpu"].as_str().unwrap_or("Unknown GPU"),
        meta["driver"].as_str().unwrap_or("Unknown driver"),
        meta["profile"].as_str().unwrap_or("Unknown profile"),
        d["title"]
            .as_str()
            .unwrap_or("No confirmed crash diagnosis"),
        facts_line,
        d["evidenceLine"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect::<String>()
    ))
}

fn build_readonly_summary(r: &ResolvedPaths, data: &Path, symptom: &str) -> String {
    let logs = r
        .logs_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("logs"));
    let dir = source(&logs, symptom == "Crashed or froze");
    let (mut meta, id) = load_incident_meta(&dir);
    if meta["gpu"].is_null() || meta["driver"].is_null() {
        let hw = doctor::detect_hardware();
        if meta["gpu"].is_null() {
            meta["gpu"] = json!(hw.gpu_name);
        }
        if meta["driver"].is_null() {
            meta["driver"] = json!(hw.driver_version);
        }
    }
    scrub(&mut meta);
    format_summary(&id, symptom, &meta)
}

fn prepare(r: &ResolvedPaths, data: &Path, symptom: &str, mut check: Value) -> IncidentReport {
    let logs = r
        .logs_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("logs"));
    let dir = source(&logs, symptom == "Crashed or froze");
    let (mut meta, id) = load_incident_meta(&dir);
    let start = meta["started"].as_u64().unwrap_or(0);
    let end = meta["ended"].as_u64().unwrap_or_else(incidents::now);
    meta["symptom"] = json!(symptom);
    for (key, field) in [
        ("gpu", "gpuName"),
        ("driver", "driverVersion"),
        ("uma", "isUma"),
    ] {
        if meta[key].is_null() {
            meta[key] = check["hardware"][field].clone();
        }
    }
    let mut history = crate::repair::history_value(data);
    if history.as_array().is_some_and(|records| {
        records
            .iter()
            .any(|rec| rec["incident_id"] == id && rec["applied_sha256"].is_string())
    }) {
        meta["repair_attempted"] = json!(true);
    }
    for v in [&mut meta, &mut check, &mut history] {
        scrub(v)
    }
    let summary = format_summary(&id, symptom, &meta);
    let mut files = Files::new();
    let live = dir == logs || dir.ends_with("active");
    let play = incidents::play(if live { &logs } else { &dir }).unwrap_or_default();
    let crash = if live {
        incidents::crashes(&logs, r)
    } else {
        fs::read(dir.join("crashes.log")).unwrap_or_default()
    };
    files.insert("logs/play.log", text(&play));
    files.insert("logs/crashes.log", text(&crash));
    if let Some(cache_root) = r.cache_dir.as_deref().map(Path::new)
        && fs::symlink_metadata(cache_root).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m))
    {
        let pipelines = cache_root.join("pipelines");
        if fs::symlink_metadata(&pipelines).is_ok_and(|m| m.is_dir() && !is_reparse_point(&m))
            && let Some(warm_bad) = find_warm_bad_for_report(&pipelines)
            && let Ok(bytes) = doctor::read_file_or_tail(&warm_bad, 65536)
        {
            files.insert("logs/warm-bad.txt", text(&bytes));
        }
    }
    for (name, path) in [
        ("settings.ini", &r.settings_ini),
        ("menu_style.ini", &r.menu_style_ini),
    ] {
        let p = if dir == logs {
            path.as_ref().map(PathBuf::from)
        } else {
            Some(dir.join(name))
        };
        files.insert(
            if name == "settings.ini" {
                "config/settings.ini"
            } else {
                "config/menu_style.ini"
            },
            text(&p.and_then(|p| fs::read(p).ok()).unwrap_or_default()),
        );
    }
    files.insert("incident.json", meta.to_string().into_bytes());
    files.insert(
        "diagnostics/system-check.json",
        check.to_string().into_bytes(),
    );
    files.insert(
        "diagnostics/repair-history.json",
        history.to_string().into_bytes(),
    );
    let warm_bad_note = if files.contains_key("logs/warm-bad.txt") {
        "\nQuarantined shaders: logs/warm-bad.txt included\n"
    } else {
        ""
    };
    files.insert(
        "REPORT.md",
        format!("# Incident report\n\n{summary}\n\nRecent repairs: {history}\n{warm_bad_note}")
            .into_bytes(),
    );
    let mut snapshot = Files::new();
    if let Some(title) = &r.title_data_dir {
        for p in matching_all(
            &Path::new(title).join("snapshots"),
            "snap-",
            "bmp",
            start,
            end,
        ) {
            if let Ok(b) = fs::read(&p)
                && b.starts_with(b"BM")
                && thumbnail(&b).is_some()
                && let Ok(t) = doctor::read_file_or_tail(&p.with_extension("txt"), 65536)
            {
                snapshot.insert("optional/snapshot.bmp", b);
                snapshot.insert("optional/snapshot.txt", text(&t));
                break;
            }
        }
    }
    let csv = matching(&logs, "presentmon-", "csv", start, end).and_then(|p| csv(&p));
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    IncidentReport {
        token: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        logs,
        files,
        summary,
        snapshot,
        csv,
        id,
    }
}

impl IncidentReport {
    fn save(&self, note: String, shot: bool, metrics: bool) -> Reply<String> {
        let mut files = self.files.clone();
        if shot {
            for (k, v) in &self.snapshot {
                files.insert(*k, v.clone());
            }
        }
        if metrics && let Some(bytes) = &self.csv {
            files.insert("optional/presentmon.csv", bytes.clone());
        }
        files.get_mut("REPORT.md").unwrap().extend_from_slice(
            sanitize_privacy(&note.chars().take(300).collect::<String>()).as_bytes(),
        );
        let mut names: Vec<_> = files.keys().copied().collect();
        names.push("contents.json");
        files.insert(
            "contents.json",
            json!({"files":names}).to_string().into_bytes(),
        );
        let path = self.logs.join(format!("Battlemage-Report-{}.zip", self.id));
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, b) in files {
            zip.start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .map_err(|e| e.to_string())?;
            zip.write_all(&b).map_err(|e| e.to_string())?;
        }
        crate::state::atomic_write(
            &path,
            &zip.finish().map_err(|e| e.to_string())?.into_inner(),
        )?;
        Ok(path.display().to_string())
    }
}

#[tauri::command]
pub async fn copy_support_summary(app: State<'_, AppState>, symptom: String) -> Reply<String> {
    let st = app.inner().clone();
    blocking(move || {
        let r = st.resolved_paths();
        Ok(build_readonly_summary(&r, &st.data_dir, &symptom))
    })
    .await
}

#[tauri::command]
pub async fn clear_report_review() -> Reply<()> {
    *REVIEW.lock().unwrap() = None;
    Ok(())
}

#[tauri::command]
pub async fn preview_report(app: State<'_, AppState>, symptom: String) -> Reply<Value> {
    let st = app.inner().clone();
    blocking(move || {
        let r = st.resolved_paths();
        let (tx, rx) = std::sync::mpsc::channel();
        let paths = r.clone();
        std::thread::spawn(move || {
            let _ = tx.send(json!(doctor::run_doctor(&paths)));
        });
        let mut check = rx.recv_timeout(Duration::from_millis(2400))
            .unwrap_or(json!({"status": "timed_out"}));
        check["cache"] = json!("deferred");
        scrub(&mut check);
        let logs = r.logs_dir.as_ref().map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        let repairs = match st.settings_io.try_lock() {
            Ok(_guard) => {
                let dir = source(&logs, symptom == "Crashed or froze");
                crate::repair::proposals(&st.data_dir, &logs, &r, &dir, symptom == "Graphics look wrong")
            }
            Err(_) => Err("Settings are busy. Try again after the current operation.".to_owned()),
        };
        let report = prepare(&r, &st.data_dir, &symptom, check.clone());
        let (proposals, notice) = match repairs {
            Ok(list) => (list, None),
            Err(message) => (Vec::new(), Some(message)),
        };
        let preview = json!({
            "repairNotice": notice, "repairs": proposals,
            "token": report.token, "summary": report.summary,
            "files": report.files.keys().chain(std::iter::once(&"contents.json")).collect::<Vec<_>>(),
            "bytes": report.files.values().map(Vec::len).sum::<usize>() + 512,
            "snapshot": report.snapshot.get("optional/snapshot.bmp").and_then(|b|thumbnail(b)),
            "shotBytes": report.snapshot.values().map(Vec::len).sum::<usize>(),
            "csvBytes": report.csv.as_ref().map_or(0, Vec::len), "check": check
        });
        *REVIEW.lock().unwrap() = Some(report);
        Ok(preview)
    }).await
}

#[tauri::command]
pub async fn save_report(token: u64, note: String, shot: bool, metrics: bool) -> Reply<String> {
    blocking(move || {
        let mut guard = REVIEW.lock().unwrap();
        let Some(report) = guard.as_ref().filter(|p| p.token == token) else {
            return Err("Review the report again before saving.".into());
        };
        let path = report.save(note, shot, metrics)?;
        *guard = None;
        Ok(path)
    })
    .await
}

#[test]
fn archive_and_clipboard_share_redaction_without_runtime() {
    let data = std::env::temp_dir().join(format!("report-{}", std::process::id()));
    let logs = data.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let secret = format!(
        "C:\\Users\\PrivateName\\game {} env: OTHER_ENV=notpublic",
        std::env::var("USERNAME").unwrap_or_default()
    );
    let ini = data.join("settings.ini");
    for file in [&ini, &logs.join("play.log"), &data.join("crashes.log")] {
        fs::write(file, &secret).unwrap();
    }
    let r = ResolvedPaths {
        settings_ini: Some(ini.display().to_string()),
        ..Default::default()
    };
    let incident = logs.join("incidents/last");
    fs::create_dir_all(&incident).unwrap();
    let evidence =
        json!({"incident_id":"test","diagnosis":{"evidenceLine":secret},"larp_exe":secret});
    fs::write(incident.join("incident.json"), evidence.to_string()).unwrap();
    for name in ["settings.ini", "menu_style.ini", "play.log", "crashes.log"] {
        fs::write(incident.join(name), &secret).unwrap();
    }
    fs::write(
        data.join("repair-history.json"),
        json!([{"note":secret}]).to_string(),
    )
    .unwrap();
    let report = prepare(&r, &data, "Graphics look wrong", json!({"info":secret}));
    assert!(report.summary.contains("<REDACTED>"));
    let clean = |s: &str| {
        assert!(!s.contains("PrivateName") && !s.contains("notpublic"));
        if let Ok(user) = std::env::var("USERNAME") {
            assert!(!s.contains(&user))
        }
    };
    clean(&report.summary);
    let path = report.save(secret.clone(), false, false).unwrap();
    let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    assert_eq!(zip.len(), 9);
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut s = String::new();
        entry.read_to_string(&mut s).unwrap();
        clean(&s);
        if entry.name().ends_with(".json") {
            serde_json::from_str::<Value>(&s).unwrap();
        }
        if entry.name() == "logs/crashes.log" {
            assert!(s.contains(r"C:\Users\<REDACTED>\"));
        }
    }
    drop(zip);
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn optional_files_match_window_and_csv_retains_header() {
    let dir = std::env::temp_dir().join(format!("attachments-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join("snap-test.bmp");
    fs::write(&p, b"BM").unwrap();
    assert!(matching(&dir, "snap-", "bmp", 1, u64::MAX).is_none());
    fs::write(p.with_extension("txt"), "frame=1").unwrap();
    assert!(matching(&dir, "snap-", "bmp", 1, 2).is_none());
    assert_eq!(matching(&dir, "snap-", "bmp", 1, u64::MAX), Some(p));
    let metrics = dir.join("presentmon-0.csv");
    fs::write(
        &metrics,
        format!("Frame,Time\n{}", "1,16.6\n".repeat(160000)),
    )
    .unwrap();
    let data = csv(&metrics).unwrap();
    assert!(data.starts_with(b"Frame,Time\n1,16.6\n") && data.len() < 1050000);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn report_bmp_fallback_case_insensitive_and_empty_incident_id() {
    let base = std::env::temp_dir().join(format!("report-edge-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let last = logs.join("incidents/last");
    let snaps = base.join("title/snapshots");
    fs::create_dir_all(&last).unwrap();
    fs::create_dir_all(&snaps).unwrap();

    // Valid 1x1 24-bit BI_RGB BMP (54-byte header + 4-byte padded row = 58 bytes).
    let mut valid_bmp = vec![0u8; 58];
    valid_bmp[0..2].copy_from_slice(b"BM");
    valid_bmp[2..6].copy_from_slice(&(58u32).to_le_bytes());
    valid_bmp[10..14].copy_from_slice(&(54u32).to_le_bytes());
    valid_bmp[14..18].copy_from_slice(&(40u32).to_le_bytes());
    valid_bmp[18..22].copy_from_slice(&(1u32).to_le_bytes());
    valid_bmp[22..26].copy_from_slice(&(1u32).to_le_bytes());
    valid_bmp[26..28].copy_from_slice(&(1u16).to_le_bytes());
    valid_bmp[28..30].copy_from_slice(&(24u16).to_le_bytes());
    valid_bmp[34..38].copy_from_slice(&(4u32).to_le_bytes());

    let older_valid = snaps.join("SNAP-01.BMP");
    fs::write(&older_valid, &valid_bmp).unwrap();
    fs::write(older_valid.with_extension("txt"), "ok").unwrap();

    // Newer BMP with same mtime (or lexicographically newer) is corrupt so thumbnail() fails.
    let newer_bad = snaps.join("SNAP-99.BMP");
    fs::write(&newer_bad, b"BMbad").unwrap();
    fs::write(newer_bad.with_extension("txt"), "bad").unwrap();

    let now_s = incidents::now();
    // Window starts 1s AFTER file mtime (-2s tolerance allows it) and ends 1s BEFORE (+5s tolerance).
    fs::write(
        last.join("incident.json"),
        json!({
            "incident_id": "",
            "started": now_s.saturating_add(1),
            "ended": now_s.saturating_sub(1),
            "gpu": "Arc B580",
            "driver": "32.0.101.9175"
        })
        .to_string(),
    )
    .unwrap();

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        title_data_dir: Some(base.join("title").display().to_string()),
        ..Default::default()
    };
    let report = prepare(&r, &base, "Graphics look wrong", json!({}));
    assert_eq!(report.id, "manual");
    assert_eq!(
        report.snapshot.get("optional/snapshot.bmp").map(Vec::as_slice),
        Some(valid_bmp.as_slice())
    );

    // Read-only summary does not touch repair-history.json or REVIEW.
    let summary = build_readonly_summary(&r, &base, "Graphics look wrong");
    assert!(summary.contains("manual"));
    assert!(summary.contains("Arc B580"));
    assert!(!base.join("repair-history.json").exists());

    fs::remove_dir_all(base).unwrap();
}

fn find_warm_bad_for_report(pipelines_dir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<(PathBuf, bool, Option<std::time::SystemTime>)> = Vec::new();
    if let Ok(entries) = fs::read_dir(pipelines_dir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if is_reparse_point(&dir_meta) || !dir_meta.is_dir() {
                continue;
            }
            let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !lower.starts_with("blobs") {
                continue;
            }
            let wb = dir.join("warm-bad.txt");
            let Ok(wb_meta) = fs::symlink_metadata(&wb) else {
                continue;
            };
            if is_reparse_point(&wb_meta) || !wb_meta.is_file() {
                continue;
            }
            let is_pix = lower.ends_with("-pix") || lower == "blobs-pix";
            candidates.push((wb, is_pix, wb_meta.modified().ok()));
        }
    }
    if !candidates.is_empty() {
        let has_plain = candidates.iter().any(|(_, is_pix, _)| !*is_pix);
        let mut preferred: Vec<(PathBuf, Option<std::time::SystemTime>)> = candidates
            .into_iter()
            .filter(|(_, is_pix, _)| if has_plain { !*is_pix } else { true })
            .map(|(p, _, m)| (p, m))
            .collect();
        preferred.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        return preferred.into_iter().next().map(|(p, _)| p);
    }
    let legacy = pipelines_dir.join("warm-bad.txt");
    fs::symlink_metadata(&legacy)
        .is_ok_and(|m| m.is_file() && !is_reparse_point(&m))
        .then_some(legacy)
}

#[test]
fn report_bundles_warm_bad_when_present_and_omits_when_absent() {
    let base = std::env::temp_dir().join(format!("report-warm-bad-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let cache = base.join("cache");
    let pipes = cache.join("pipelines");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&pipes).unwrap();

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        cache_dir: Some(cache.display().to_string()),
        ..Default::default()
    };

    // Absent: cleanly omitted from ZIP, contents.json, and REPORT.md.
    let rep_absent = prepare(&r, &base, "Graphics look wrong", json!({}));
    assert!(!rep_absent.files.contains_key("logs/warm-bad.txt"));
    let zip_absent_path = rep_absent.save(String::new(), false, false).unwrap();
    let mut zip_absent = zip::ZipArchive::new(fs::File::open(zip_absent_path).unwrap()).unwrap();
    assert!(zip_absent.by_name("logs/warm-bad.txt").is_err());
    let mut contents_absent = String::new();
    zip_absent
        .by_name("contents.json")
        .unwrap()
        .read_to_string(&mut contents_absent)
        .unwrap();
    assert!(!contents_absent.contains("logs/warm-bad.txt"));
    drop(zip_absent);

    // Present (>64 KiB with redactable path at tail): capped at 64 KiB, redacted, listed.
    let warm_bad = pipes.join("warm-bad.txt");
    let mut payload = "0123456789abcdef timeout\n".repeat(3000);
    payload.push_str(r"C:\Users\PrivateName\shader.bin");
    assert!(payload.len() > 65536);
    fs::write(&warm_bad, &payload).unwrap();

    let rep_present = prepare(&r, &base, "Graphics look wrong", json!({}));
    assert!(rep_present.files.contains_key("logs/warm-bad.txt"));
    let zip_present_path = rep_present.save(String::new(), false, false).unwrap();
    let mut zip_present = zip::ZipArchive::new(fs::File::open(zip_present_path).unwrap()).unwrap();
    let mut wb = String::new();
    zip_present
        .by_name("logs/warm-bad.txt")
        .unwrap()
        .read_to_string(&mut wb)
        .unwrap();
    assert!(wb.len() <= 65536);
    assert!(wb.contains(r"C:\Users\<REDACTED>\shader.bin"));
    assert!(!wb.contains("PrivateName"));

    let mut contents_present = String::new();
    zip_present
        .by_name("contents.json")
        .unwrap()
        .read_to_string(&mut contents_present)
        .unwrap();
    let contents_json: Value = serde_json::from_str(&contents_present).unwrap();
    assert!(
        contents_json["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "logs/warm-bad.txt")
    );

    let mut report_md = String::new();
    zip_present
        .by_name("REPORT.md")
        .unwrap()
        .read_to_string(&mut report_md)
        .unwrap();
    assert!(report_md.contains("logs/warm-bad.txt"));
    drop(zip_present);

    // Scoped blobs* layout: prefers -plain over -pix (even if -pix is newer) and over legacy root.
    let pix_dir = pipes.join("blobs-windows-v1-abcd-1234-pix");
    let plain_dir = pipes.join("blobs-windows-v1-abcd-1234-plain");
    fs::create_dir_all(&pix_dir).unwrap();
    fs::create_dir_all(&plain_dir).unwrap();
    let pix_wb = pix_dir.join("warm-bad.txt");
    let plain_wb = plain_dir.join("warm-bad.txt");
    fs::write(&pix_wb, "pix-marker\n").unwrap();
    fs::write(&plain_wb, "plain-marker\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&pix_wb)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_900))
        .unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&plain_wb)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_100))
        .unwrap();

    let rep_scoped = prepare(&r, &base, "Graphics look wrong", json!({}));
    let scoped_wb = String::from_utf8(rep_scoped.files["logs/warm-bad.txt"].clone()).unwrap();
    assert!(scoped_wb.contains("plain-marker"));
    assert!(!scoped_wb.contains("pix-marker"));

    let _ = fs::remove_dir_all(&base);
}
