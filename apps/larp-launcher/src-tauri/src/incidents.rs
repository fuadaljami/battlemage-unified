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
    let mut f = fs::File::open(logs.join("play.log"))?;
    let mut bytes = Vec::new();
    (&mut f).take(128 * 1024).read_to_end(&mut bytes)?;
    if f.metadata()?.len() > 640 * 1024 {
        f.seek(SeekFrom::End(-524288))?;
    }
    f.take(524288).read_to_end(&mut bytes)?;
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
            menu.lines()
                .filter_map(|l| l.split_once('='))
                .filter(|(k, _)| k.trim() == "console")
                .map(|(_, v)| v.trim())
                .last()
        })
        .unwrap_or("series-x");
    let start = now();
    let meta = json!({"schema_version":1,"incident_id":format!("{start:012}-{pid}-{}",SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos()),"utc":doctor::format_utc_timestamp(start),"started":start,"pid":pid,"larp_exe":r.larp_exe,"profile":console,"runtime_commit":null,"effective_settings_known":false,"repair_attempted":false});
    atomic_write(&active.join("incident.json"), meta.to_string().as_bytes())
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

pub fn finish(logs: &Path, r: &ResolvedPaths, code: Option<i32>) -> Result<(), String> {
    let root = logs.join("incidents");
    let active = root.join("active");
    let path = active.join("incident.json");
    if !path.exists() {
        return Ok(());
    }
    let mut m: Value = serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let bytes = play(logs).map_err(|e| e.to_string())?;
    let log = doctor::decode_log_bytes(&bytes);
    let crash = crashes(logs, r);
    let diagnosis = doctor::diagnose_crash_logs(&log, &doctor::decode_log_bytes(&crash), code);
    if let Some(line) = log
        .lines()
        .take(128)
        .find(|l| l.contains("larp ") && l.contains("build ") && l.contains(", commit "))
    {
        m["runtime_commit"] = json!(
            line.split(", commit ")
                .nth(1)
                .and_then(|v| v.split_whitespace().next())
        );
        m["runtime_build"] = json!(
            line.split("build ")
                .nth(1)
                .and_then(|v| v.split_whitespace().next())
        );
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
        begin(&logs, &r, pid, None).unwrap();
        fs::write(
            logs.join("play.log"),
            format!(
                "larp           build dev (test), commit abc123\n{}\nunhandled exception {pid}",
                ".".repeat(700000)
            ),
        )
        .unwrap();
        finish(&logs, &r, None).unwrap();
        fs::write(logs.join("play.log"), "").unwrap();
    }
    let dirs = failed(&logs.join("incidents"));
    assert_eq!(dirs.len(), 3);
    for (pid, d) in (2..=4).zip(dirs) {
        let log = fs::read_to_string(d.join("play.log")).unwrap();
        assert_eq!(log.len(), 640 * 1024);
        assert!(log.ends_with(&pid.to_string()));
        assert!(
            fs::read_to_string(d.join("incident.json"))
                .unwrap()
                .contains("abc123")
        );
    }
    fs::remove_dir_all(logs).unwrap();
}
