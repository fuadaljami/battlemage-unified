use crate::{doctor, paths::ResolvedPaths, state::atomic_write};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn play(logs: &Path) -> std::io::Result<Vec<u8>> {
    const HEAD_BYTES: u64 = 128 * 1024;
    const TAIL_BYTES: u64 = 524_288;
    const MAX_FULL_BYTES: u64 = HEAD_BYTES + TAIL_BYTES;
    const TRUNCATION_MARKER: &str = "\n...[truncated]...\n";

    let mut f = fs::File::open(logs.join("play.log"))?;
    let len = f.metadata()?.len();
    let mut bytes = Vec::new();
    (&mut f).take(HEAD_BYTES).read_to_end(&mut bytes)?;

    let utf16_le = bytes.starts_with(&[0xFF, 0xFE]);
    let utf16_be = bytes.starts_with(&[0xFE, 0xFF]);
    let is_utf16 = utf16_le || utf16_be;

    if len > MAX_FULL_BYTES {
        if is_utf16 && bytes.len() % 2 == 1 {
            bytes.pop();
        }
        if utf16_le {
            for unit in TRUNCATION_MARKER.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
        } else if utf16_be {
            for unit in TRUNCATION_MARKER.encode_utf16() {
                bytes.extend_from_slice(&unit.to_be_bytes());
            }
        } else {
            bytes.extend_from_slice(TRUNCATION_MARKER.as_bytes());
        }
        let mut tail_start = len.saturating_sub(TAIL_BYTES);
        if is_utf16 {
            tail_start = tail_start.saturating_add(tail_start & 1);
        }
        f.seek(SeekFrom::Start(tail_start))?;
    }
    f.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn crashes(logs: &Path, r: &ResolvedPaths) -> Vec<u8> {
    [
        r.settings_ini
            .as_deref()
            .and_then(|s| Path::new(s).parent()),
        Some(logs),
        r.larp_root.as_deref().map(Path::new),
    ]
    .into_iter()
    .flatten()
    .find_map(|p| doctor::read_file_or_tail(&p.join("crashes.log"), 256 * 1024).ok())
    .unwrap_or_default()
}

pub fn begin(
    data: &Path,
    logs: &Path,
    r: &ResolvedPaths,
    pid: u32,
    profile: Option<&str>,
) -> Result<(), String> {
    let active = logs.join("incidents/active");
    fs::create_dir_all(&active).map_err(|e| e.to_string())?;
    for (name, path) in [
        ("settings.ini", &r.settings_ini),
        ("menu_style.ini", &r.menu_style_ini),
    ] {
        let bytes = path
            .as_ref()
            .and_then(|p| fs::read(p).ok())
            .unwrap_or_default();
        atomic_write(&active.join(name), &bytes)?;
    }
    let menu = fs::read_to_string(active.join("menu_style.ini")).unwrap_or_default();
    let console = profile
        .or_else(|| {
            menu.trim_start_matches('\u{feff}')
                .lines()
                .map(str::trim_start)
                .filter(|l| !l.starts_with([';', '#', '[']))
                .filter_map(|l| l.split_once('='))
                .filter(|(k, _)| k.trim().eq_ignore_ascii_case("console"))
                .map(|(_, v)| crate::settings_io::split_value(v).0.trim())
                .filter(|v| !v.is_empty())
                .last()
        })
        .unwrap_or("series-x");
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let start = timestamp.as_secs();
    let mut meta = json!({
        "schema_version": 1, "incident_id": format!("{start:012}-{:09}-{pid}",timestamp.subsec_nanos()),
        "utc": doctor::format_utc_timestamp(start), "started": start, "pid": pid,
        "larp_exe": r.larp_exe, "profile": console, "runtime_commit": null,
        "effective_settings_known": false, "repair_attempted": false
    });
    if let Err(e) = crate::repair::retry(data, &active, &mut meta, true, r) {
        eprintln!("Repair tracking unavailable: {e}");
    }
    atomic_write(&active.join("incident.json"), meta.to_string().as_bytes())
}

fn parse_header(m: &mut Value, line: &str) -> bool {
    if !line.contains("larp ") {
        return false;
    }
    let Some((build, commit)) = line
        .split_once("build ")
        .and_then(|(_, v)| v.split_once(", commit "))
    else {
        return false;
    };
    m["runtime_commit"] = json!(commit.split_whitespace().next());
    m["runtime_build"] = json!(build.split_whitespace().next());
    true
}

pub fn record_header(logs: &Path, line: &str) {
    let path = logs.join("incidents/active/incident.json");
    if let Ok(bytes) = fs::read(&path)
        && let Ok(mut m) = serde_json::from_slice::<Value>(&bytes)
        && m.is_object()
        && parse_header(&mut m, line)
    {
        let _ = atomic_write(&path, m.to_string().as_bytes());
    }
}

pub fn failed(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.split('-').count() == 3 && n.split('-').all(|s| s.parse::<u64>().is_ok())
            }) && p.join("incident.json").is_file()
        })
        .collect();
    dirs.sort();
    dirs
}

pub fn finish(
    data: &Path,
    logs: &Path,
    r: &ResolvedPaths,
    code: Option<i32>,
) -> Result<(), String> {
    let root = logs.join("incidents");
    let active = root.join("active");
    let path = active.join("incident.json");
    if !path.exists() {
        if active.exists() {
            let _ = fs::remove_dir_all(&active);
        }
        return Ok(());
    }
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Unreadable active incident metadata ({e}); clearing active incident.");
            let _ = fs::remove_dir_all(&active);
            return Ok(());
        }
    };
    let mut m: Value = match serde_json::from_slice::<Value>(&raw) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            eprintln!("Non-object active incident metadata; clearing active incident.");
            let _ = fs::remove_dir_all(&active);
            return Ok(());
        }
        Err(e) => {
            eprintln!("Corrupt active incident metadata ({e}); clearing active incident.");
            let _ = fs::remove_dir_all(&active);
            return Ok(());
        }
    };
    let bytes = match play(logs) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.to_string()),
    };
    let log = doctor::decode_log_bytes(&bytes);
    let crash = crashes(logs, r);
    let started = m["started"].as_u64();
    let pid = m["pid"].as_u64().and_then(|v| u32::try_from(v).ok());
    let diagnosis = doctor::diagnose_crash_logs_for_run(
        "",
        &log,
        &doctor::decode_log_bytes(&crash),
        code,
        started,
        pid,
    );
    for line in log.lines().take(128) {
        if parse_header(&mut m, line) {
            break;
        }
    }
    m["ended"] = json!(if code.is_some() {
        now()
    } else {
        fs::metadata(logs.join("play.log"))
            .and_then(|s| s.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(now(), |d| d.as_secs())
    });
    m["exit_code"] = json!(code);
    m["diagnosis"] = json!(diagnosis);
    let dest = if diagnosis.is_some() {
        let hw = doctor::detect_hardware();
        m["gpu"] = json!(hw.gpu_name);
        m["driver"] = json!(hw.driver_version);
        m["uma"] = json!(hw.is_uma);
        let id = m["incident_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
            .ok_or("Invalid incident ID")?;
        root.join(id)
    } else {
        let last = root.join("last");
        if last.exists() {
            fs::remove_dir_all(&last).map_err(|e| e.to_string())?;
        }
        last
    };
    if let Err(e) = crate::repair::retry(data, &active, &mut m, false, r) {
        eprintln!("Repair tracking unavailable: {e}");
    }
    atomic_write(&active.join("play.log"), &bytes)?;
    atomic_write(&active.join("crashes.log"), &crash)?;
    atomic_write(&path, m.to_string().as_bytes())?;
    fs::rename(active, dest).map_err(|e| e.to_string())?;
    for old in failed(&root).into_iter().rev().skip(3) {
        fs::remove_dir_all(old).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[test]
fn recovery_before_truncation_and_retention() {
    let logs = std::env::temp_dir().join(format!("incident-test-{}-{}", std::process::id(), now()));
    let r = ResolvedPaths::default();
    for pid in 1..=4 {
        begin(&logs, &logs, &r, pid, None).unwrap();
        fs::write(
            logs.join("play.log"),
            format!(
                "larp           build dev (test), commit abc123\n{}\nunhandled exception {pid}",
                ".".repeat(700000)
            ),
        )
        .unwrap();
        finish(&logs, &logs, &r, None).unwrap();
        fs::write(logs.join("play.log"), "").unwrap();
    }
    let dirs = failed(&logs.join("incidents"));
    assert_eq!(dirs.len(), 3);
    for (pid, d) in (2..=4).zip(dirs) {
        let log = fs::read_to_string(d.join("play.log")).unwrap();
        assert!(log.contains("\n...[truncated]...\n"));
        assert!(log.len() <= 640 * 1024 + 64);
        assert!(log.ends_with(&pid.to_string()));
        assert!(
            fs::read_to_string(d.join("incident.json"))
                .unwrap()
                .contains("abc123")
        );
    }
    fs::remove_dir_all(logs).unwrap();
}

#[test]
fn corrupt_active_incident_and_missing_play_log_do_not_fail_finish() {
    let logs = std::env::temp_dir().join(format!(
        "incident-corrupt-{}-{}",
        std::process::id(),
        now()
    ));
    let active = logs.join("incidents/active");
    let r = ResolvedPaths::default();

    // Corrupt JSON in active/incident.json is cleared cleanly without failing finish().
    fs::create_dir_all(&active).unwrap();
    fs::write(active.join("incident.json"), b"{not valid json").unwrap();
    finish(&logs, &logs, &r, None).unwrap();
    assert!(!active.exists());

    // Non-object JSON in active/incident.json is also cleared cleanly.
    fs::create_dir_all(&active).unwrap();
    fs::write(active.join("incident.json"), b"[1, 2, 3]").unwrap();
    finish(&logs, &logs, &r, None).unwrap();
    assert!(!active.exists());

    // Valid active/incident.json with missing play.log finalizes cleanly without NotFound failure.
    begin(&logs, &logs, &r, 4242, None).unwrap();
    assert!(!logs.join("play.log").exists());
    finish(&logs, &logs, &r, Some(0)).unwrap();
    assert!(!active.exists());
    assert!(logs.join("incidents/last/incident.json").is_file());

    // Comment lines and inline comments/quotes in menu_style.ini are handled when reading console.
    let menu_path = logs.join("menu_style.ini");
    fs::write(
        &menu_path,
        "\u{feff}; console = broken\n# console = also-broken\nconsole = \"series-s\" ; inline comment\n",
    )
    .unwrap();
    let r_menu = ResolvedPaths {
        menu_style_ini: Some(menu_path.display().to_string()),
        ..Default::default()
    };
    begin(&logs, &logs, &r_menu, 4243, None).unwrap();
    let meta: Value = serde_json::from_slice(&fs::read(active.join("incident.json")).unwrap()).unwrap();
    assert_eq!(meta["profile"].as_str(), Some("series-s"));

    fs::remove_dir_all(logs).unwrap();
}

#[test]
fn odd_length_utf16le_play_log_decodes_tail_cleanly() {
    let logs = std::env::temp_dir().join(format!(
        "incident-utf16-{}-{}",
        std::process::id(),
        now()
    ));
    fs::create_dir_all(&logs).unwrap();

    let mut raw = vec![0xFFu8, 0xFEu8];
    let push_u16le = |buf: &mut Vec<u8>, s: &str| {
        for u in s.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
    };
    push_u16le(&mut raw, "larp build dev (test), commit def456\n");
    // Pad past 640 KiB so head+tail truncation engages.
    let pad_line = "INFO frame=100 ok\n";
    while raw.len() < 700_000 {
        push_u16le(&mut raw, pad_line);
    }
    push_u16le(&mut raw, "ERROR 0x887A0006 DXGI_ERROR_DEVICE_HUNG tail-marker\n");
    // Append a single stray byte so total file length is strictly odd.
    raw.push(0x00);
    assert_eq!(raw.len() % 2, 1);
    assert!(raw.len() > 640 * 1024);

    fs::write(logs.join("play.log"), &raw).unwrap();
    let sliced = play(&logs).unwrap();
    let decoded = doctor::decode_log_bytes(&sliced);
    assert!(decoded.contains("commit def456"), "head missing");
    assert!(decoded.contains("...[truncated]..."), "truncation marker missing");
    assert!(
        decoded.contains("ERROR 0x887A0006 DXGI_ERROR_DEVICE_HUNG tail-marker"),
        "UTF-16 LE tail suffered mojibake or loss"
    );
    assert!(
        !decoded.contains('\u{FFFD}'),
        "unexpected replacement characters in decoded UTF-16 LE log"
    );

    fs::remove_dir_all(logs).unwrap();
}
