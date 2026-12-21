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

fn matching(dir: &Path, prefix: &str, ext: &str, start: u64, end: u64) -> Option<PathBuf> {
    if start == 0
        || fs::symlink_metadata(dir)
            .ok()
            .is_none_or(|m| is_reparse_point(&m))
    {
        return None;
    }
    fs::read_dir(dir)
        .ok()?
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
            if !m.is_file()
                || is_reparse_point(&m)
                || !(start..=end).contains(&t)
                || !p.file_name()?.to_str()?.starts_with(prefix)
                || p.extension()? != ext
            {
                return None;
            }
            if ext == "bmp" {
                let side = fs::symlink_metadata(p.with_extension("txt")).ok()?;
                let time = side
                    .modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_secs();
                if is_reparse_point(&side)
                    || !side.is_file()
                    || !(start..=end).contains(&time)
                    || m.len() > 64 * 1024 * 1024
                {
                    return None;
                }
            }
            Some((t, p))
        })
        .max()
        .map(|(_, p)| p)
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

fn prepare(r: &ResolvedPaths, data: &Path, symptom: &str, mut check: Value) -> IncidentReport {
    let logs = r
        .logs_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("logs"));
    let dir = source(&logs, symptom == "Crashed or froze");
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
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .unwrap_or("manual")
        .to_string();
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
    let mut history: Value = fs::read(data.join("repair-history.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!([]));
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
    let d = &meta["diagnosis"];
    let summary = sanitize_privacy(&format!(
        "Battlemage {} · {} · {}\n{} · {} · {} · {}\n{}\n{}",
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
        d["evidenceLine"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect::<String>()
    ));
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
    files.insert(
        "REPORT.md",
        format!("# Incident report\n\n{summary}\n\nRecent repairs: {history}\n").into_bytes(),
    );
    let mut snapshot = Files::new();
    if let Some(title) = &r.title_data_dir
        && let Some(p) = matching(
            &Path::new(title).join("snapshots"),
            "snap-",
            "bmp",
            start,
            end,
        )
        && let Ok(b) = fs::read(&p)
        && b.starts_with(b"BM")
        && thumbnail(&b).is_some()
        && let Ok(t) = doctor::read_file_or_tail(&p.with_extension("txt"), 65536)
    {
        snapshot.insert("optional/snapshot.bmp", b);
        snapshot.insert("optional/snapshot.txt", text(&t));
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
    fn save(mut self, note: String, shot: bool, metrics: bool) -> Reply<String> {
        if shot {
            self.files.append(&mut self.snapshot)
        }
        if metrics && let Some(bytes) = self.csv {
            self.files.insert("optional/presentmon.csv", bytes);
        }
        self.files.get_mut("REPORT.md").unwrap().extend_from_slice(
            sanitize_privacy(&note.chars().take(300).collect::<String>()).as_bytes(),
        );
        let mut names: Vec<_> = self.files.keys().copied().collect();
        names.push("contents.json");
        self.files.insert(
            "contents.json",
            json!({"files":names}).to_string().into_bytes(),
        );
        let path = self.logs.join(format!("Battlemage-Report-{}.zip", self.id));
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, b) in self.files {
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
        let logs = r.logs_dir.as_ref().map(PathBuf::from)
            .unwrap_or_else(|| st.data_dir.join("logs"));
        let repairs = match st.settings_io.try_lock() {
            Ok(_guard) => {
                let dir = source(&logs, symptom == "Crashed or froze");
                crate::repair::proposals(&st.data_dir, &r, &dir, symptom == "Graphics look wrong")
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
        let report = REVIEW
            .lock()
            .unwrap()
            .take_if(|p| p.token == token)
            .ok_or("Review the report again before saving.")?;
        report.save(note, shot, metrics)
    })
    .await
}

#[test]
fn archive_and_clipboard_share_redaction_without_runtime() {
    let data = std::env::temp_dir().join(format!("report-{}", std::process::id()));
    let logs = data.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let secret = format!(
        "C:\\Users\\PrivateName\\game {} OTHER_ENV=notpublic",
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
