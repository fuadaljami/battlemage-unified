//! Only settings.ini schema entries participate. Never serialize a whole INI.
use crate::{
    AppState, Reply, blocking, incidents::now, paths::ResolvedPaths, schema, state::atomic_write,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::State;

fn sha(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}
fn read(p: &Path) -> Reply<Vec<u8>> {
    fs::read(p).map_err(|e| e.to_string())
}
fn trusted(r: &ResolvedPaths) -> Reply<PathBuf> {
    let dir = Path::new(r.title_data_dir.as_deref().ok_or("No title selected")?);
    let p = dir.join("settings.ini");
    if r.settings_ini.as_deref().map(Path::new) != Some(&p)
        || [dir, p.as_path()]
            .iter()
            .any(|q| fs::symlink_metadata(q).map_or(true, |m| crate::paths::is_reparse_point(&m)))
        || !p.is_file()
    {
        return Err("Missing or redirected settings.ini".into());
    }
    Ok(p)
}

fn ini(bytes: &[u8]) -> Reply<&str> {
    let s = std::str::from_utf8(bytes).map_err(|_| "Only UTF-8 settings can be repaired")?;
    if s.contains('\0') || s.replace("\r\n", "\n").contains('\r') {
        return Err("Unsupported encoding or line endings".into());
    }
    Ok(s.trim_start_matches('\u{feff}'))
}
fn value<'a>(bytes: &'a [u8], key: &str) -> Reply<&'a str> {
    let mut found = None;
    for line in ini(bytes)?.lines() {
        let l = line.trim_start();
        if l.starts_with([';', '#', '[']) {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        if schema::renamed_key(&k).unwrap_or(&k) != key {
            continue;
        }
        let (token, _) = crate::settings_io::split_value(v);
        if found.is_some() || k != key || token.is_empty() || token.contains(['"', '=']) {
            return Err(format!("Ambiguous {key}"));
        }
        found = Some(token);
    }
    found.ok_or_else(|| format!("Missing {key}"))
}
fn patch(bytes: &[u8], expected: &str, key: &str, old: &str, new: &str) -> Reply<Vec<u8>> {
    if sha(bytes) != expected {
        return Err("Settings changed. Review again.".into());
    }
    let current = value(bytes, key)?;
    if current != old || old == new || new.contains(['\r', '\n', '\0']) {
        return Err("Preview no longer matches".into());
    }
    let offset = current.as_ptr() as usize - bytes.as_ptr() as usize;
    let mut out = bytes.to_vec();
    out.splice(offset..offset + old.len(), new.bytes());
    if value(&out, key)? != new
        || out[..offset] != bytes[..offset]
        || out[offset + new.len()..] != bytes[offset + old.len()..]
    {
        return Err("Unexpected repair diff".into());
    }
    Ok(out)
}

fn confirmed_fg(log: &str, old: &str) -> bool {
    let mut active = None;
    let mut failure = false;
    for l in log.lines() {
        let l = l.to_ascii_lowercase();
        let fg = l.contains("xess frame generation:") || l.contains("xefg:");
        if fg {
            let number = |label: &str| {
                l.split_once(label).and_then(|(_, v)| {
                    v.split(|c: char| !c.is_ascii_digit())
                        .next()?
                        .parse::<u32>()
                        .ok()
                })
            };
            if l.contains("its swap chain presents") {
                active = number("multiplier=");
                failure = false
            }
            if l.contains("multiplier changed") {
                active = number("to=");
                failure = false
            }
            if l.contains("not loaded") || l.contains("not supported") {
                active = None
            }
        }
        if l.contains("dxgi_error_device_hung")
            || l.contains("0x887a0006")
            || (fg
                && ["failed", "failure", "could not be tagged"]
                    .iter()
                    .any(|s| l.contains(s)))
        {
            failure = true
        }
    }
    failure && matches!((active, old), (Some(3), "3x") | (Some(4), "4x"))
}

fn rule(
    bytes: &[u8],
    visual: bool,
    log: &str,
) -> Option<(&'static str, String, String, &'static str)> {
    let unlock = "unlock_broken_settings";
    if visual
        && let Ok(v) = value(bytes, unlock)
        && schema::validate_setting_value(unlock, v).as_deref() == Ok("true")
    {
        return Some((
            "unlock-broken-settings",
            unlock.into(),
            "false".into(),
            "Visual problem with broken settings explicitly unlocked.",
        ));
    }
    if let Ok(v) = value(bytes, "frame_generation")
        && confirmed_fg(log, v)
    {
        return Some((
            "xefg-high-multiplier",
            "frame_generation".into(),
            "2x".into(),
            "The XeFG log confirms this multiplier and a hang or frame generation failure.",
        ));
    }
    for l in ini(bytes).ok()?.lines() {
        let Some((k, _)) = l.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        if matches!(key.as_str(), "stream_budget" | "unlock_broken_settings")
            || schema::find_setting(&key).is_none()
        {
            continue;
        }
        if let Ok(v) = value(bytes, &key)
            && schema::validate_setting_value(&key, v).is_err()
            && schema::validate_setting_value(&key, "default").is_ok()
        {
            return Some((
                "invalid-schema-value",
                key,
                "default".into(),
                "The current value is outside the launcher's settings schema.",
            ));
        }
    }
    None
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Fingerprint {
    build: String,
    gpu: String,
    driver: String,
    failure_signature: String,
    rule_id: String,
    key_value: String,
}
impl Fingerprint {
    fn from(m: &Value, rule: &str, key: &str, new: &str) -> Self {
        let d = &m["diagnosis"];
        let signature = if d.is_null() {
            "unknown".into()
        } else {
            format!("{}:{}:{}", d["kind"], d["title"], d["exitCode"])
        };
        Self {
            build: format!("{}:{}", m["runtime_build"], m["runtime_commit"]),
            gpu: m["gpu"].to_string(),
            driver: m["driver"].to_string(),
            failure_signature: signature,
            rule_id: rule.into(),
            key_value: format!("{key}={new}"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    id: String,
    incident_id: String,
    target_hash: String,
    at: u64,
    fingerprint: Fingerprint,
    key: String,
    new: String,
    expected_file_sha256: String,
    applied_sha256: Option<String>,
    retry_id: Option<String>,
    states: Vec<String>,
    undone: bool,
}
impl Record {
    fn status(&self) -> &str {
        self.states.last().map(String::as_str).unwrap_or("")
    }
    fn backup(&self, data: &Path) -> PathBuf {
        data.join("repair-backups")
            .join(format!("{}.ini", sha(self.id.as_bytes())))
    }
    fn suppressed(&self, f: &Fingerprint) -> bool {
        self.status() == "repeated" && &self.fingerprint == f
    }
}
fn history(data: &Path) -> Reply<Vec<Record>> {
    let p = data.join("repair-history.json");
    if !p.exists() {
        return Ok(vec![]);
    }
    serde_json::from_slice(&read(&p)?).map_err(|e| e.to_string())
}
fn persist(data: &Path, records: &[Record]) -> Reply<()> {
    atomic_write(
        &data.join("repair-history.json"),
        &serde_json::to_vec_pretty(records).map_err(|e| e.to_string())?,
    )
}
pub fn prune(data: &Path) -> Reply<()> {
    let mut records = history(data)?;
    let mut count = 0;
    let mut keep = Vec::new();
    for rec in records.drain(..).rev() {
        if rec.applied_sha256.is_some() {
            count += 1
        }
        if now().saturating_sub(rec.at) > 30 * 86400
            || count > 5
            || (rec.status() == "proposed" && keep.len() > 5)
        {
            let path = rec.backup(data);
            if path.exists() {
                fs::remove_file(path).map_err(|e| e.to_string())?
            }
        } else {
            keep.push(rec)
        }
    }
    keep.reverse();
    if data.join("repair-history.json").exists() {
        persist(data, &keep)?
    }
    Ok(())
}

pub fn retry(
    data: &Path,
    active: &Path,
    m: &mut Value,
    starting: bool,
    r: &ResolvedPaths,
) -> Reply<()> {
    let mut records = history(data)?;
    let id = m["incident_id"].as_str().unwrap_or_default().to_owned();
    let mut changed = false;
    for rec in &mut records {
        if starting
            && r.settings_ini
                .as_ref()
                .is_none_or(|p| sha(p.as_bytes()) != rec.target_hash)
        {
            continue;
        }
        if starting && rec.status() == "applied" && !rec.undone {
            let bytes = read(&active.join("settings.ini"))?;
            if value(&bytes, &rec.key).ok() != Some(rec.new.as_str()) {
                rec.states.push("unknown".into());
                changed = true;
                continue;
            }
            rec.retry_id = Some(id.clone());
            rec.states.push("retry_started".into());
        } else if !starting
            && rec.status() == "retry_started"
            && rec.retry_id.as_deref() == Some(&id)
        {
            let f = Fingerprint::from(m, &rec.fingerprint.rule_id, &rec.key, &rec.new);
            let result = if !m["diagnosis"].is_null() && f == rec.fingerprint {
                "repeated"
            } else if m["exit_code"] == 0
                && m["diagnosis"].is_null()
                && rec.fingerprint.failure_signature != "unknown"
            {
                "resolved"
            } else {
                "unknown"
            };
            rec.states.push(result.into());
        } else {
            continue;
        }
        m["repair_attempted"] = json!(true);
        changed = true;
    }
    if changed {
        persist(data, &records)?
    }
    Ok(())
}

#[derive(Clone, Serialize)]
pub struct RepairProposal {
    proposal_id: String,
    rule_id: String,
    incident_id: String,
    target: String,
    expected_file_sha256: String,
    key: String,
    old: String,
    new: String,
    evidence: String,
    undo: bool,
    #[serde(skip)]
    record: Record,
}
static PENDING: Mutex<Vec<RepairProposal>> = Mutex::new(Vec::new());
fn proposal_id() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}
fn undo(rec: &Record, data: &Path, p: &Path, bytes: &[u8]) -> Reply<RepairProposal> {
    if rec.key == "stream_budget" || schema::find_setting(&rec.key).is_none() {
        return Err("Unsupported backup key".into());
    }
    let original = read(&rec.backup(data))?;
    if sha(&original) != rec.expected_file_sha256 || value(bytes, &rec.key)? != rec.new {
        return Err("The repaired key changed. Review settings again.".into());
    }
    let hash = sha(bytes);
    let exact = Some(&hash) == rec.applied_sha256.as_ref();
    Ok(RepairProposal {
        proposal_id: proposal_id(),
        rule_id: rec.fingerprint.rule_id.clone(),
        incident_id: rec.incident_id.clone(),
        target: p.display().to_string(),
        expected_file_sha256: hash,
        key: rec.key.clone(),
        old: rec.new.clone(),
        new: value(&original, &rec.key)?.into(),
        evidence: if exact {
            "Restore the verified pre-repair backup."
        } else {
            "Other settings changed. Reverse only this key and keep your later edits."
        }
        .into(),
        undo: true,
        record: rec.clone(),
    })
}

pub fn proposals(
    data: &Path,
    r: &ResolvedPaths,
    dir: &Path,
    visual: bool,
) -> Reply<Vec<RepairProposal>> {
    let mut pending = PENDING.lock().unwrap();
    pending.clear();
    prune(data)?;
    let p = trusted(r)?;
    let bytes = read(&p)?;
    ini(&bytes)?;
    let hash = sha(&bytes);
    let target = p.display().to_string();
    let target_hash = sha(target.as_bytes());
    let mut records = history(data)?;
    let meta: Value = read(&dir.join("incident.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    let incident_id = meta["incident_id"].as_str().unwrap_or("manual").to_owned();
    let log = if meta.is_null() {
        String::new()
    } else {
        crate::incidents::play(dir)
            .map(|b| crate::doctor::decode_log_bytes(&b))
            .unwrap_or_default()
    };
    if let Some((rule_id, key, new, evidence)) = rule(&bytes, visual, &log) {
        let fingerprint = Fingerprint::from(&meta, rule_id, &key, &new);
        if !records.iter().any(|rec| rec.suppressed(&fingerprint)) {
            let old = value(&bytes, &key)?.to_string();
            let id = proposal_id();
            let rec = Record {
                id: id.clone(),
                incident_id: incident_id.clone(),
                target_hash: target_hash.clone(),
                at: now(),
                fingerprint,
                key: key.clone(),
                new: new.clone(),
                expected_file_sha256: hash.clone(),
                applied_sha256: None,
                retry_id: None,
                states: vec!["proposed".into()],
                undone: false,
            };
            records.retain(|v| v.status() != "proposed");
            records.push(rec.clone());
            persist(data, &records)?;
            pending.push(RepairProposal {
                proposal_id: id,
                rule_id: rule_id.into(),
                incident_id,
                target: target.clone(),
                expected_file_sha256: hash,
                key,
                old,
                new,
                evidence: evidence.into(),
                undo: false,
                record: rec,
            });
        }
    }
    if let Some(rec) = records
        .iter()
        .rev()
        .find(|v| v.target_hash == target_hash && v.applied_sha256.is_some() && !v.undone)
    {
        let mut reverse = undo(rec, data, &p, &bytes)?;
        if rec.status() == "repeated" {
            reverse.evidence = format!(
                "The same failure returned after this fix. {} You can also save a report.",
                reverse.evidence
            );
        }
        pending.push(reverse);
    }
    Ok(pending.clone())
}

fn apply(data: &Path, p: &Path, q: &RepairProposal) -> Reply<()> {
    let mut records = history(data)?;
    let rec = records
        .iter_mut()
        .find(|v| v.id == q.record.id && !v.undone)
        .ok_or("Expired proposal")?;
    let original = read(p)?;
    let edited = patch(&original, &q.expected_file_sha256, &q.key, &q.old, &q.new)?;
    let backup = rec.backup(data);
    if rec.target_hash != sha(p.display().to_string().as_bytes())
        || now().saturating_sub(rec.at) > 30 * 86400
    {
        return Err("Expired or mismatched repair".into());
    }
    if q.undo {
        let saved = read(&backup)?;
        if sha(&saved) != rec.expected_file_sha256 || value(&saved, &q.key)? != q.new {
            return Err("Backup verification failed".into());
        }
        if Some(&q.expected_file_sha256) == rec.applied_sha256.as_ref() && saved != edited {
            return Err("Restore would affect other keys".into());
        }
    } else {
        atomic_write(&backup, &original)?;
        if read(&backup)? != original {
            return Err("Backup verification failed".into());
        }
    }
    if read(p)? != original {
        return Err("Settings changed during repair".into());
    }
    atomic_write(p, &edited)?;
    let actual = read(p)?;
    if actual != edited {
        return Err("Post-write verification failed".into());
    }
    if q.undo {
        rec.undone = true
    } else {
        rec.applied_sha256 = Some(sha(&actual));
        rec.states.push("applied".into());
        rec.at = now()
    }
    if let Err(e) = persist(data, &records) {
        if read(p)? == edited {
            atomic_write(p, &original)?;
        }
        return Err(e);
    }
    prune(data)
}

#[tauri::command]
pub async fn apply_repair(app: State<'_, AppState>, proposal_id: String) -> Reply<()> {
    let st = app.inner().clone();
    blocking(move || {
        let _guard = st.settings_io.lock().unwrap();
        let p = trusted(&st.resolved_paths())?;
        crate::settings_io::ensure_write_unlocked(st.runner.is_busy())?;
        let mut pending = PENDING.lock().unwrap();
        let q = pending
            .iter()
            .find(|q| q.proposal_id == proposal_id && Path::new(&q.target) == p)
            .ok_or("Please preview again")?;
        apply(&st.data_dir, &p, q)?;
        pending.clear();
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_bom_quotes_comments_mixed_endings_and_missing_final_newline() {
        let input = "\u{feff}; copyright\r\n[graphics]\nframe_generation \t= \"4x\"  ; comment\r\nlegacy = あ\n# frame_generation=2x\nother=4x";
        let b = input.as_bytes();
        let out = patch(b, &sha(b), "frame_generation", "4x", "2x").unwrap();
        assert_eq!(out, input.replacen("4x", "2x", 1).as_bytes());
        for bad in [
            b"frame_generation=4x\nFRAME_GENERATION=4x".as_slice(),
            b"\xff\xfeframe_generation=4x",
            b"frame_generation=\"4x",
            b"frame_generation=4x\0",
        ] {
            assert!(patch(bad, &sha(bad), "frame_generation", "4x", "2x").is_err());
        }
    }
    #[test]
    fn evidence_gates() {
        let unlock = b"unlock_broken_settings = true";
        assert!(rule(unlock, false, "").is_none());
        assert_eq!(rule(unlock, true, "").unwrap().2, "false");
        assert!(rule(b"stream_budget=0\nother=unknown", true, "").is_none());
        assert_eq!(
            rule(b"frame_generation=invalid", false, "").unwrap().2,
            "default"
        );
        let fg = b"frame_generation=4x";
        let log = "XeSS frame generation: its swap chain presents multiplier=4";
        assert!(rule(fg, false, "0x887A0006").is_none());
        assert!(rule(fg, false, log).is_none());
        assert!(
            rule(
                fg,
                false,
                "XeSS frame generation: initial multiplier refused multiplier=4\n0x887A0006"
            )
            .is_none()
        );
        assert_eq!(
            rule(fg, false, &format!("{log}\n0x887A0006")).unwrap().2,
            "2x"
        );
        assert!(
            rule(
                fg,
                false,
                &format!("{log}\nXeSS frame generation: multiplier changed to=2\n0x887A0006")
            )
            .is_none()
        );
    }
    #[test]
    fn guarded_apply_retry_suppression_and_undo() {
        let data = std::env::temp_dir().join(proposal_id());
        fs::create_dir_all(&data).unwrap();
        let p = data.join("settings.ini");
        let r = ResolvedPaths {
            title_data_dir: Some(data.display().to_string()),
            settings_ini: Some(p.display().to_string()),
            ..Default::default()
        };
        let mut m = json!({"incident_id":"first","runtime_commit":"abc","gpu":"Arc","driver":"1","diagnosis":{"kind":"hang","exitCode":1}});
        fs::write(data.join("incident.json"), m.to_string()).unwrap();
        let before = "frame_generation = broken\r\nother=1";
        fs::write(&p, before).unwrap();
        let q = proposals(&data, &r, &data, false).unwrap().remove(0);
        fs::write(&p, "custom=1").unwrap();
        assert!(apply(&data, &p, &q).is_err());
        assert_eq!(read(&p).unwrap(), b"custom=1");
        fs::write(&p, before).unwrap();
        apply(&data, &p, &q).unwrap();
        let applied = read(&p).unwrap();
        assert_eq!(applied, b"frame_generation = default\r\nother=1");
        m["incident_id"] = json!("second");
        retry(&data, &data, &mut m, true, &r).unwrap();
        retry(&data, &data, &mut m, false, &r).unwrap();
        let rec = history(&data).unwrap().remove(0);
        assert_eq!(
            rec.states,
            ["proposed", "applied", "retry_started", "repeated"]
        );
        assert_eq!(rec.retry_id.as_deref(), Some("second"));
        let exact = undo(&rec, &data, &p, &applied).unwrap();
        assert!(undo(&rec, &data, &p, b"frame_generation=3x").is_err());
        let custom = b"frame_generation = default\r\nother=2";
        fs::write(&p, custom).unwrap();
        assert!(apply(&data, &p, &exact).is_err());
        let reverse = undo(&rec, &data, &p, custom).unwrap();
        apply(&data, &p, &reverse).unwrap();
        assert_eq!(read(&p).unwrap(), b"frame_generation = broken\r\nother=2");
        assert!(proposals(&data, &r, &data, false).unwrap().is_empty());
        m["driver"] = json!("2");
        fs::write(data.join("incident.json"), m.to_string()).unwrap();
        let next = proposals(&data, &r, &data, false).unwrap().remove(0);
        apply(&data, &p, &next).unwrap();
        let restore = proposals(&data, &r, &data, false).unwrap().remove(0);
        apply(&data, &p, &restore).unwrap();
        assert_eq!(read(&p).unwrap(), b"frame_generation = broken\r\nother=2");
        let mut records = Vec::new();
        for i in 0..7 {
            let mut entry = rec.clone();
            entry.id = format!("backup-{i}");
            if i == 0 {
                entry.at = now() - 31 * 86400;
            }
            fs::write(entry.backup(&data), before).unwrap();
            records.push(entry);
        }
        persist(&data, &records).unwrap();
        prune(&data).unwrap();
        assert_eq!(history(&data).unwrap().len(), 5);
        for (i, record) in records.iter().enumerate() {
            assert_eq!(record.backup(&data).exists(), i >= 2);
        }
        fs::remove_dir_all(data).unwrap();
    }
}
