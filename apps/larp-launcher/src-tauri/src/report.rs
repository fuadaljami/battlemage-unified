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
    io::{BufRead, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{Duration, UNIX_EPOCH},
};
use tauri::State;

const MAX_RUNNER_DIAGNOSTIC_BYTES: u64 = 512 * 1024;
const MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES: usize = 1024 * 1024;

/// Strict 7-file flat allowlist directly under the resolved runner directory.
/// Never uses wildcards, directory discovery, or nested paths.
const RUNNER_DIAGNOSTIC_ALLOWLIST: &[(&str, &str)] = &[
    ("optiscaler.log", "logs/runner/optiscaler.log"),
    ("optiscaler.ini", "logs/runner/optiscaler.ini"),
    ("dlssg_to_xefg.log", "logs/runner/dlssg_to_xefg.log"),
    ("dlssg_to_fsr3.log", "logs/runner/dlssg_to_fsr3.log"),
    ("nvngx.log", "logs/runner/nvngx.log"),
    ("sl.log", "logs/runner/sl.log"),
    ("streamline.log", "logs/runner/streamline.log"),
];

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

fn is_sensitive_ini_key(raw_key: &str) -> bool {
    let norm: String = raw_key
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if norm.is_empty() {
        return false;
    }
    const EXACT_OR_SUFFIX: &[&str] = &[
        "token",
        "password",
        "passwd",
        "secret",
        "apikey",
        "accesskey",
        "privatekey",
        "licensekey",
        "productkey",
        "authkey",
        "secretkey",
        "signingkey",
        "encryptionkey",
        "credential",
        "webhook",
        "webhookurl",
        "cookie",
        "bearer",
        "sessionid",
        "authorization",
        "username",
        "userprofile",
        "homepath",
        "appdata",
        "localappdata",
        "computername",
        "userdomain",
        "onedrive",
    ];
    EXACT_OR_SUFFIX
        .iter()
        .any(|pat| norm == *pat || norm.ends_with(pat))
}

fn replace_ascii_ci(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let h_low = haystack.to_ascii_lowercase();
    let n_low = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(rel) = h_low[cursor..].find(&n_low) {
        let start = cursor + rel;
        out.push_str(&haystack[cursor..start]);
        out.push_str(replacement);
        cursor = start + n_low.len();
    }
    out.push_str(&haystack[cursor..]);
    out
}

fn replace_ascii_ci_bounded(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.len() < 3 {
        return haystack.to_owned();
    }
    let h_low = haystack.to_ascii_lowercase();
    let n_low = needle.to_ascii_lowercase();
    let bytes = haystack.as_bytes();
    let mut out = String::with_capacity(haystack.len());
    let mut emitted = 0usize;
    let mut search = 0usize;
    while let Some(rel) = h_low[search..].find(&n_low) {
        let start = search + rel;
        let end = start + n_low.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        let inside_tag =
            start > 0 && bytes[start - 1] == b'<' && end < bytes.len() && bytes[end] == b'>';
        if left_ok && right_ok && !inside_tag {
            out.push_str(&haystack[emitted..start]);
            out.push_str(replacement);
            emitted = end;
            search = end;
        } else {
            let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
            search = start + step;
        }
    }
    out.push_str(&haystack[emitted..]);
    out
}

fn redact_home_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let prefix_len = if lbytes[i..].starts_with(b"/home/") {
            Some(6usize)
        } else if lbytes[i..].starts_with(b"/users/") {
            Some(7usize)
        } else if lbytes[i..].starts_with(b"\\\\users\\\\") {
            Some(9usize)
        } else if lbytes[i..].starts_with(b"\\users\\") {
            Some(7usize)
        } else {
            None
        };
        if let Some(plen) = prefix_len {
            let user_start = i + plen;
            let mut end = user_start;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'\\' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'`' | b')' | b']' | b',' | b';'
                )
            {
                end += 1;
            }
            if end > user_start {
                out.push_str(&input[i..user_start]);
                out.push_str("<REDACTED>");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_report_text_with_env(
    input: &str,
    extra_usernames: &[&str],
    extra_homes: &[&str],
) -> String {
    let mut out = input.to_owned();
    let mut homes: Vec<&str> = extra_homes
        .iter()
        .filter_map(|h| {
            let mut s = *h;
            while s.len() > 3 && s.ends_with(['/', '\\']) {
                s = &s[..s.len() - 1];
            }
            (!s.is_empty()).then_some(s)
        })
        .collect();
    homes.sort_by(|a, b| b.len().cmp(&a.len()));
    for home in homes {
        out = replace_ascii_ci(&out, home, "<REDACTED>");
        let forward = home.replace('\\', "/");
        if forward != home {
            out = replace_ascii_ci(&out, &forward, "<REDACTED>");
        }
        let escaped = home.replace('\\', "\\\\");
        if escaped != home {
            out = replace_ascii_ci(&out, &escaped, "<REDACTED>");
        }
    }
    out = redact_home_paths(&sanitize_privacy(&out));
    let mut users: Vec<&str> = extra_usernames
        .iter()
        .copied()
        .filter(|u| u.len() >= 3)
        .collect();
    users.sort_by(|a, b| b.len().cmp(&a.len()));
    for user in users {
        out = replace_ascii_ci_bounded(&out, user, "<REDACTED>");
    }
    out.split_inclusive('\n')
        .map(|line| {
            let nl = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let body = &line[..line.len() - nl.len()];
            let mut best_cut: Option<(usize, &'static str)> = None;
            let consider = |best: &mut Option<(usize, &'static str)>, cut: usize, repl: &'static str| {
                if best.is_none_or(|(prev, _)| cut < prev) {
                    *best = Some((cut, repl));
                }
            };
            for (eq, _) in body.match_indices('=') {
                let key_token = body[..eq]
                    .trim_end()
                    .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                    .next()
                    .unwrap_or("");
                if is_sensitive_ini_key(key_token) {
                    consider(&mut best_cut, eq + 1, "<REDACTED>");
                }
            }
            let body_low = body.to_ascii_lowercase();
            if let Some(pos) = body_low.find("authorization:") {
                consider(&mut best_cut, pos + "authorization:".len(), " <REDACTED>");
            }
            if let Some(pos) = body_low.find("bearer ") {
                consider(&mut best_cut, pos + "bearer ".len(), "<REDACTED>");
            }
            if let Some((cut, repl)) = best_cut {
                return format!("{}{repl}{nl}", &body[..cut]);
            }
            line.to_owned()
        })
        .collect()
}

fn redact_report_text(input: &str) -> String {
    let env_user = std::env::var("USER").ok();
    let env_logname = std::env::var("LOGNAME").ok();
    let env_userprofile = std::env::var("USERPROFILE").ok();
    let env_home = std::env::var("HOME").ok();
    let env_homepath = match (std::env::var("HOMEDRIVE").ok(), std::env::var("HOMEPATH").ok()) {
        (Some(d), Some(p)) if !d.is_empty() && !p.is_empty() => Some(format!("{d}{p}")),
        _ => None,
    };
    let mut users = Vec::new();
    if let Some(u) = env_user.as_deref() {
        users.push(u);
    }
    if let Some(u) = env_logname.as_deref() {
        users.push(u);
    }
    let mut homes = Vec::new();
    if let Some(h) = env_userprofile.as_deref() {
        homes.push(h);
    }
    if let Some(h) = env_home.as_deref() {
        homes.push(h);
    }
    if let Some(h) = env_homepath.as_deref() {
        homes.push(h);
    }
    redact_report_text_with_env(input, &users, &homes)
}

fn scrub(v: &mut Value) {
    match v {
        Value::String(s) => *s = redact_report_text(s),
        Value::Object(o) => o.values_mut().for_each(scrub),
        Value::Array(a) => a.iter_mut().for_each(scrub),
        _ => {}
    }
}
fn text(bytes: &[u8]) -> Vec<u8> {
    redact_report_text(&doctor::decode_log_bytes(bytes)).into_bytes()
}

fn validate_runner_diagnostic_name(candidate: &str) -> Option<(&'static str, &'static str)> {
    if candidate.is_empty()
        || candidate.contains('/')
        || candidate.contains('\\')
        || candidate.contains(':')
        || candidate.contains('\0')
        || candidate.contains("..")
    {
        return None;
    }
    let mut comps = Path::new(candidate).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return None,
    }
    RUNNER_DIAGNOSTIC_ALLOWLIST
        .iter()
        .copied()
        .find(|(name, _)| name.eq_ignore_ascii_case(candidate))
}

fn trim_utf8_cut_boundaries(bytes: &mut Vec<u8>, cut_start: bool) {
    if cut_start {
        let mut skip = 0usize;
        while skip < bytes.len() && skip < 3 && (bytes[skip] & 0xC0) == 0x80 {
            skip += 1;
        }
        if skip > 0 {
            bytes.drain(..skip);
        }
    }
    if bytes.is_empty() {
        return;
    }
    let check_from = bytes.len().saturating_sub(3);
    for idx in (check_from..bytes.len()).rev() {
        let b = bytes[idx];
        if b < 0x80 {
            break;
        }
        if (b & 0xC0) == 0x80 {
            continue;
        }
        let expected = if (b & 0xE0) == 0xC0 {
            2
        } else if (b & 0xF0) == 0xE0 {
            3
        } else if (b & 0xF8) == 0xF0 {
            4
        } else {
            // Invalid lead byte at end
            bytes.truncate(idx);
            break;
        };
        let avail = bytes.len() - idx;
        if avail < expected {
            bytes.truncate(idx);
        }
        break;
    }
}

fn truncate_utf8_tail_to_cap(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_owned()
}

fn read_bounded_tail_from_file(file: &mut fs::File, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    let len = file.metadata()?.len();
    if len <= max_bytes {
        let mut buf = Vec::with_capacity((len.min(max_bytes)) as usize);
        file.take(max_bytes).read_to_end(&mut buf)?;
        let is_utf16 = buf.starts_with(&[0xFF, 0xFE]) || buf.starts_with(&[0xFE, 0xFF]);
        if is_utf16 {
            if buf.len() % 2 == 1 {
                buf.pop();
            }
        } else if buf.len() as u64 == max_bytes {
            // File may have grown past max_bytes while reading.
            trim_utf8_cut_boundaries(&mut buf, false);
        }
        return Ok(buf);
    }

    let mut bom = [0u8; 2];
    let has_bom = file.read_exact(&mut bom).is_ok() && (bom == [0xFF, 0xFE] || bom == [0xFE, 0xFF]);
    if has_bom {
        let payload_cap = max_bytes.saturating_sub(2) & !1;
        let mut offset = len.saturating_sub(payload_cap);
        if offset % 2 != 0 {
            offset = offset.saturating_add(1).min(len);
        }
        let mut out = Vec::with_capacity(max_bytes as usize);
        out.extend_from_slice(&bom);
        file.seek(SeekFrom::Start(offset.max(2)))?;
        file.take(payload_cap).read_to_end(&mut out)?;
        if out.len() % 2 == 1 {
            out.pop();
        }
        return Ok(out);
    }

    let offset = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(max_bytes as usize);
    file.take(max_bytes).read_to_end(&mut buf)?;
    trim_utf8_cut_boundaries(&mut buf, offset > 0);
    Ok(buf)
}

fn verify_runner_dir_clean(runner_dir: &Path) -> Option<PathBuf> {
    if runner_dir.as_os_str().is_empty() {
        return None;
    }
    let mut acc = PathBuf::new();
    for comp in runner_dir.components() {
        match comp {
            Component::ParentDir => return None,
            Component::Prefix(p) => acc.push(p.as_os_str()),
            Component::RootDir | Component::CurDir => acc.push(comp.as_os_str()),
            Component::Normal(seg) => {
                acc.push(seg);
                let m = fs::symlink_metadata(&acc).ok()?;
                if !m.is_dir() || is_reparse_point(&m) || m.file_type().is_symlink() {
                    return None;
                }
            }
        }
    }
    let dir_meta = fs::symlink_metadata(runner_dir).ok()?;
    if !dir_meta.is_dir() || is_reparse_point(&dir_meta) || dir_meta.file_type().is_symlink() {
        return None;
    }
    fs::canonicalize(runner_dir).ok()
}

#[cfg(windows)]
fn final_path_for_file(file: &fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    // FILE_NAME_NORMALIZED (0x0) | VOLUME_NAME_DOS (0x0)
    const FLAGS: u32 = 0x0;
    let handle = file.as_raw_handle();
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, FLAGS) };
    if needed == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, FLAGS)
    };
    if written == 0 || (written as usize) >= buf.len() {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(written as usize);
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

#[cfg(windows)]
fn open_regular_no_reparse(
    path: &Path,
    canon_runner_dir: &Path,
    expected_canonical: &'static str,
) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_reparse_point(&meta) || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "reparse point or non-regular file rejected",
        ));
    }
    let final_path = final_path_for_file(&file)?;
    let Some(parent) = final_path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened file has no parent directory",
        ));
    };
    if !parent
        .to_string_lossy()
        .eq_ignore_ascii_case(&canon_runner_dir.to_string_lossy())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened file escaped canonical runner directory",
        ));
    }
    let Some(fname) = final_path.file_name().and_then(|n| n.to_str()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened file has non-UTF-8 filename",
        ));
    };
    let Some((actual_canonical, _)) = validate_runner_diagnostic_name(fname) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened file name not in allowlist",
        ));
    };
    if actual_canonical != expected_canonical {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "opened file name does not match expected allowlist entry",
        ));
    }
    Ok(file)
}

#[cfg(not(windows))]
fn open_regular_no_reparse(
    path: &Path,
    _canon_runner_dir: &Path,
    _expected_canonical: &'static str,
) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: i32 = 0x0001_0000;
        #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
        const O_NOFOLLOW: i32 = 0x0002_0000;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        const O_NOFOLLOW: i32 = 0x0100;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        )))]
        const O_NOFOLLOW: i32 = 0;

        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0x0800;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        ))]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
        )))]
        const O_NONBLOCK: i32 = 0;

        fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(path)?
    };
    #[cfg(not(unix))]
    let file = {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_file() || is_reparse_point(&meta) || meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "symlink or non-regular file rejected",
            ));
        }
        fs::File::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symlink or non-regular file rejected",
        ));
    }
    Ok(file)
}

#[cfg(any(not(windows), test))]
fn select_allowlisted_runner_names<I, S>(entries: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut matched: BTreeMap<&'static str, String> = BTreeMap::new();
    for entry in entries {
        let name = entry.as_ref();
        if let Some((canonical, _)) = validate_runner_diagnostic_name(name) {
            match matched.get(canonical) {
                None => {
                    matched.insert(canonical, name.to_owned());
                }
                Some(existing)
                    if existing != canonical
                        && (name == canonical || name < existing.as_str()) =>
                {
                    matched.insert(canonical, name.to_owned());
                }
                Some(_) => {}
            }
        }
    }
    RUNNER_DIAGNOSTIC_ALLOWLIST
        .iter()
        .filter_map(|&(canonical, _)| matched.remove(canonical))
        .collect()
}

#[cfg(any(not(windows), test))]
fn discover_allowlisted_runner_names(runner_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(runner_dir) else {
        return Vec::new();
    };
    let names = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok());
    select_allowlisted_runner_names(names)
}

fn read_allowlisted_runner_file_in_dir(
    runner_dir: &Path,
    canon_runner_dir: &Path,
    candidate: &str,
    max_bytes: u64,
) -> Option<(&'static str, Vec<u8>)> {
    let (canonical, archive_key) = validate_runner_diagnostic_name(candidate)?;
    let path = runner_dir.join(candidate);
    if path.parent() != Some(runner_dir) {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || is_reparse_point(&meta) || meta.file_type().is_symlink() {
        return None;
    }
    let mut file = open_regular_no_reparse(&path, canon_runner_dir, canonical).ok()?;
    let cap = max_bytes.min(MAX_RUNNER_DIAGNOSTIC_BYTES);
    let raw = read_bounded_tail_from_file(&mut file, cap).ok()?;
    let redacted = redact_report_text(&doctor::decode_log_bytes(&raw));
    let bounded = truncate_utf8_tail_to_cap(&redacted, cap as usize);
    Some((archive_key, bounded.into_bytes()))
}

fn read_allowlisted_runner_file(
    runner_dir: &Path,
    candidate: &str,
    max_bytes: u64,
) -> Option<(&'static str, Vec<u8>)> {
    let canon_runner_dir = verify_runner_dir_clean(runner_dir)?;
    read_allowlisted_runner_file_in_dir(runner_dir, &canon_runner_dir, candidate, max_bytes)
}

fn resolved_runner_dir(r: &ResolvedPaths) -> Option<&Path> {
    r.larp_exe
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(Path::new)
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            r.larp_root
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(Path::new)
        })
}

fn collect_runner_diagnostics(runner_dir: &Path, files: &mut Files, max_runner_bytes: usize) {
    let Some(canon_runner_dir) = verify_runner_dir_clean(runner_dir) else {
        return;
    };
    let mut runner_used: usize = 0;

    #[cfg(windows)]
    let candidates: Vec<&str> = RUNNER_DIAGNOSTIC_ALLOWLIST
        .iter()
        .map(|&(name, _)| name)
        .collect();
    #[cfg(not(windows))]
    let candidates: Vec<String> = discover_allowlisted_runner_names(runner_dir);

    for candidate in candidates {
        let remaining = max_runner_bytes.saturating_sub(runner_used);
        if remaining == 0 {
            break;
        }
        let cap = (remaining as u64).min(MAX_RUNNER_DIAGNOSTIC_BYTES);
        #[cfg(windows)]
        let name: &str = candidate;
        #[cfg(not(windows))]
        let name: &str = candidate.as_str();
        if let Some((key, data)) =
            read_allowlisted_runner_file_in_dir(runner_dir, &canon_runner_dir, name, cap)
        {
            runner_used = runner_used.saturating_add(data.len());
            files.insert(key, data);
        }
    }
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
    let raw_id = meta["incident_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .unwrap_or("manual");
    let redacted_id = redact_report_text(raw_id);
    let id = if redacted_id == raw_id {
        raw_id.to_owned()
    } else {
        let cleaned: String = redacted_id
            .replace("<REDACTED>", "redacted")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if cleaned.is_empty() {
            "manual".to_owned()
        } else {
            cleaned
        }
    };
    meta["incident_id"] = json!(id);
    (meta, id)
}

fn diagnosis_has_evidence(d: &Value) -> bool {
    let non_empty = |k: &str| d[k].as_str().is_some_and(|s| !s.trim().is_empty());
    let nonzero_exit = d["exitCode"].as_i64().is_some_and(|c| c != 0);
    non_empty("evidenceLine")
        || non_empty("reasonCode")
        || non_empty("hangingShader")
        || nonzero_exit
}

fn format_summary(id: &str, symptom: &str, meta: &Value) -> String {
    let d = &meta["diagnosis"];
    let confirmed = diagnosis_has_evidence(d);
    let mut facts = Vec::new();
    if confirmed {
        if let Some(code) = d["reasonCode"].as_str().filter(|s| !s.trim().is_empty()) {
            facts.push(format!("Reason {code}"));
        }
        if let Some(vram) = d["vramSummary"].as_str().filter(|s| !s.trim().is_empty()) {
            facts.push(format!("VRAM {vram}"));
        }
        if let Some(inf) = d["inFlightSummary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            facts.push(format!("In-flight {inf}"));
        }
        if let Some(shader) = d["hangingShader"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            facts.push(format!("DRED {shader}"));
        } else if let Some(dred) = d["dredEnabled"].as_bool() {
            facts.push(if dred {
                "DRED on".to_owned()
            } else {
                "DRED off".to_owned()
            });
        }
    }
    let facts_line = if facts.is_empty() {
        String::new()
    } else {
        format!("\n{}", facts.join(" · "))
    };
    let headline = if confirmed {
        d["title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("No confirmed crash diagnosis")
    } else {
        "No confirmed crash diagnosis"
    };
    let cause_line = if confirmed {
        d["cause"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|c| format!("\nCause: {c}"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let evidence_line = if confirmed {
        d["evidenceLine"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect::<String>()
    } else {
        String::new()
    };
    redact_report_text(&format!(
        "Battlemage {} · {} · {}\n{} · {} · {} · {}\n{}{}{}\n{}",
        env!("CARGO_PKG_VERSION"),
        id,
        symptom,
        meta["runtime_commit"].as_str().unwrap_or("Unknown runtime"),
        meta["gpu"].as_str().unwrap_or("Unknown GPU"),
        meta["driver"].as_str().unwrap_or("Unknown driver"),
        meta["profile"].as_str().unwrap_or("Unknown profile"),
        headline,
        cause_line,
        facts_line,
        evidence_line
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
    let eff_env_path = dir.join("effective-env.txt");
    if let Ok(bytes) = fs::read(&eff_env_path)
        && !bytes.is_empty()
    {
        files.insert("effective-env.txt", text(&bytes));
    } else if let Some(custom_obj) = meta.get("custom_env").and_then(|v| v.as_object())
        && !custom_obj.is_empty()
    {
        let mut lines = String::new();
        for (k, v) in custom_obj {
            if let Some(s) = v.as_str() {
                lines.push_str(k);
                lines.push('=');
                lines.push_str(s);
                lines.push('\n');
            }
        }
        if !lines.is_empty() {
            files.insert("effective-env.txt", text(lines.as_bytes()));
        }
    }
    files.insert(
        "diagnostics/system-check.json",
        check.to_string().into_bytes(),
    );
    files.insert(
        "diagnostics/repair-history.json",
        history.to_string().into_bytes(),
    );
    if let Some(runner_dir) = resolved_runner_dir(r) {
        collect_runner_diagnostics(runner_dir, &mut files, MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES);
    }
    let warm_bad_note = if files.contains_key("logs/warm-bad.txt") {
        "\nQuarantined shaders: logs/warm-bad.txt included\n"
    } else {
        ""
    };
    files.insert(
        "REPORT.md",
        redact_report_text(&format!(
            "# Incident report\n\n{summary}\n\nRecent repairs: {history}\n{warm_bad_note}"
        ))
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
            redact_report_text(&note.chars().take(300).collect::<String>()).as_bytes(),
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
        let mut proposals_val = json!(proposals);
        let mut notice_val = json!(notice);
        scrub(&mut proposals_val);
        scrub(&mut notice_val);
        let preview = json!({
            "repairNotice": notice_val, "repairs": proposals_val,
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

#[test]
fn report_bundles_redacted_effective_env_and_custom_env() {
    let base = std::env::temp_dir().join(format!("report-eff-env-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let last = logs.join("incidents/last");
    fs::create_dir_all(&last).unwrap();
    fs::write(
        last.join("incident.json"),
        json!({
            "incident_id": "env-test",
            "custom_env": {
                "LARP_SDL": "0",
                "LARP_TRACE_OUT": r"C:\Users\AlicePrivate\trace.log"
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        last.join("effective-env.txt"),
        "LARP_SDL=0\nLARP_TRACE_OUT=C:\\Users\\AlicePrivate\\trace.log\n",
    )
    .unwrap();

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        ..Default::default()
    };
    let rep = prepare(&r, &base, "Crashed or froze", json!({}));
    assert!(rep.files.contains_key("effective-env.txt"));
    let zip_path = rep.save(String::new(), false, false).unwrap();
    let mut zip = zip::ZipArchive::new(fs::File::open(zip_path).unwrap()).unwrap();
    let mut eff = String::new();
    zip.by_name("effective-env.txt")
        .unwrap()
        .read_to_string(&mut eff)
        .unwrap();
    assert!(eff.contains("LARP_SDL=0"));
    assert!(eff.contains("<REDACTED>"));
    assert!(!eff.contains("AlicePrivate"));

    let mut inc = String::new();
    zip.by_name("incident.json")
        .unwrap()
        .read_to_string(&mut inc)
        .unwrap();
    assert!(inc.contains("LARP_SDL"));
    assert!(!inc.contains("AlicePrivate"));

    drop(zip);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn runner_allowlist_bundles_only_exact_seven_mixed_case_and_excludes_forbidden_logs() {
    let base = std::env::temp_dir().join(format!("report-runner-allow-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let runner = base.join("bin");
    let nested = runner.join("nested");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&nested).unwrap();
    let larp_exe = runner.join("larp.exe");
    fs::write(&larp_exe, b"stub").unwrap();

    // Mixed-case variants of the exact 7 allowlisted files directly under runner dir.
    let mixed_allowed = [
        ("OptiScaler.LOG", "optiscaler-marker\n"),
        ("OptiScaler.INI", "[Upscalers]\nSharpness=0.5\n"),
        ("DLSSG_to_XeFG.log", "xefg-marker\n"),
        ("DLSSG_to_FSR3.LOG", "fsr3-marker\n"),
        ("NVNGX.Log", "nvngx-marker\n"),
        ("SL.log", "sl-marker\n"),
        ("Streamline.LOG", "streamline-marker\n"),
    ];
    for (name, body) in mixed_allowed {
        fs::write(runner.join(name), body).unwrap();
    }

    // Forbidden unlocker/proxy/mod-loader logs and arbitrary extra files must be excluded.
    let forbidden = [
        "mfg-unlocker.log",
        "rtxmfg-universal.log",
        "dlssg_sm86.log",
        "dxgi.log",
        "winmm.log",
        "optiscaler.log.bak",
        "extra.ini",
    ];
    for name in forbidden {
        fs::write(runner.join(name), format!("forbidden-{name}\n")).unwrap();
    }
    // Nested copy must never be discovered.
    fs::write(nested.join("optiscaler.log"), "nested-should-not-appear\n").unwrap();

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        larp_exe: Some(larp_exe.display().to_string()),
        ..Default::default()
    };
    let rep = prepare(&r, &base, "Graphics look wrong", json!({}));

    let expected_keys = [
        "logs/runner/optiscaler.log",
        "logs/runner/optiscaler.ini",
        "logs/runner/dlssg_to_xefg.log",
        "logs/runner/dlssg_to_fsr3.log",
        "logs/runner/nvngx.log",
        "logs/runner/sl.log",
        "logs/runner/streamline.log",
    ];
    for key in expected_keys {
        assert!(rep.files.contains_key(key), "missing expected key {key}");
    }
    let runner_keys: Vec<_> = rep
        .files
        .keys()
        .filter(|k| k.starts_with("logs/runner/"))
        .copied()
        .collect();
    assert_eq!(runner_keys.len(), 7);

    let zip_path = rep.save(String::new(), false, false).unwrap();
    let mut zip = zip::ZipArchive::new(fs::File::open(zip_path).unwrap()).unwrap();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let ename = entry.name().to_ascii_lowercase();
        for bad in forbidden {
            assert!(!ename.contains(bad), "forbidden file leaked into zip: {ename}");
        }
        let mut body = String::new();
        entry.read_to_string(&mut body).unwrap();
        assert!(!body.contains("nested-should-not-appear"));
        assert!(!body.contains("forbidden-"));
    }
    drop(zip);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn runner_allowlist_rejects_escapes_nested_ntfs_streams_and_reparse_points() {
    // Mixed-case allowlisted flat names accepted.
    assert_eq!(
        validate_runner_diagnostic_name("OptiScaler.LOG"),
        Some(("optiscaler.log", "logs/runner/optiscaler.log"))
    );
    assert_eq!(
        validate_runner_diagnostic_name("OptiScaler.INI"),
        Some(("optiscaler.ini", "logs/runner/optiscaler.ini"))
    );

    // Escapes, nested paths, NTFS alternate data streams, and forbidden names rejected.
    for bad in [
        "",
        "..",
        "../optiscaler.log",
        r"..\optiscaler.log",
        "sub/optiscaler.log",
        r"sub\optiscaler.log",
        "./optiscaler.log",
        "optiscaler.log:secret",
        "optiscaler.log:$DATA",
        "C:optiscaler.log",
        "optiscaler.log\0.txt",
        "mfg-unlocker.log",
        "MFG-UNLOCKER.LOG",
        "rtxmfg-universal.log",
        "dlssg_sm86.log",
    ] {
        assert!(
            validate_runner_diagnostic_name(bad).is_none(),
            "expected rejection for {bad:?}"
        );
    }

    #[cfg(windows)]
    {
        let base = std::env::temp_dir().join(format!("report-reparse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real_dir = base.join("real_bin");
        let link_dir = base.join("junction_bin");
        let real_target_dir = base.join("target_dir");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&real_target_dir).unwrap();
        fs::write(real_dir.join("optiscaler.log"), "secret-via-junction\n").unwrap();

        // 1. Runner dir itself is a junction (reparse point) -> must be rejected.
        let st = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_dir.display().to_string(),
                &real_dir.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(st.status.success(), "mklink /J failed: {:?}", st);
        let mut files_j = Files::new();
        collect_runner_diagnostics(&link_dir, &mut files_j, MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES);
        assert!(
            files_j.is_empty(),
            "junction runner_dir must yield zero collected files"
        );

        // 2. File entry inside real runner_dir is a reparse point (junction or symlink) -> rejected.
        let bad_entry = real_dir.join("nvngx.log");
        let st2 = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &bad_entry.display().to_string(),
                &real_target_dir.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(st2.status.success());
        assert!(read_allowlisted_runner_file(&real_dir, "nvngx.log", MAX_RUNNER_DIAGNOSTIC_BYTES).is_none());

        // If symlink privilege is available, also test a real file symlink.
        let real_target_file = base.join("outside.log");
        fs::write(&real_target_file, "outside-secret\n").unwrap();
        let sym_file = real_dir.join("sl.log");
        if std::os::windows::fs::symlink_file(&real_target_file, &sym_file).is_ok() {
            assert!(
                read_allowlisted_runner_file(&real_dir, "sl.log", MAX_RUNNER_DIAGNOSTIC_BYTES)
                    .is_none(),
                "file symlink must be rejected"
            );
        }

        // Cleanup junctions first before remove_dir_all.
        let _ = fs::remove_dir(&bad_entry);
        let _ = fs::remove_dir(&link_dir);
        let _ = fs::remove_dir_all(&base);
    }
}

#[test]
fn runner_allowlist_caps_oversized_growing_utf8_split_and_total_budget() {
    let base = std::env::temp_dir().join(format!("report-budget-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let runner = base.join("bin");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&runner).unwrap();
    let larp_exe = runner.join("larp.exe");
    fs::write(&larp_exe, b"stub").unwrap();

    // 1. Oversized file with multi-byte UTF-8 chars cut at every alignment (+0..+3 bytes).
    for pad in 0..4usize {
        let mut content = String::with_capacity(600 * 1024);
        for _ in 0..pad {
            content.push('A');
        }
        // 4-byte emoji + 3-byte euro so tail seek splits multi-byte codepoints.
        while content.len() < 600 * 1024 {
            content.push_str("🔥€log-line\n");
        }
        content.push_str("TAIL_MARKER_END\n");
        let p = runner.join("optiscaler.log");
        fs::write(&p, content.as_bytes()).unwrap();
        let (key, data) =
            read_allowlisted_runner_file(&runner, "optiscaler.log", MAX_RUNNER_DIAGNOSTIC_BYTES)
                .unwrap();
        assert_eq!(key, "logs/runner/optiscaler.log");
        assert!(data.len() <= MAX_RUNNER_DIAGNOSTIC_BYTES as usize);
        let decoded = std::str::from_utf8(&data).expect("must be valid UTF-8");
        assert!(
            !decoded.contains('\u{FFFD}'),
            "split UTF-8 produced replacement char at pad={pad}"
        );
        assert!(decoded.ends_with("TAIL_MARKER_END\n"));
    }

    // 2. Growing file test: file starts < 512 KiB, then grows past 512 KiB while being read.
    let growing_path = runner.join("nvngx.log");
    fs::write(&growing_path, vec![b'X'; 400 * 1024]).unwrap();
    let mut read_handle = fs::File::open(&growing_path).unwrap();
    // Append another 400 KiB BEFORE reading so total file length (800 KiB) exceeds 512 KiB
    // while read_bounded_tail_from_file still uses `.take(512 KiB)` at the reader.
    {
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .open(&growing_path)
            .unwrap();
        writer.write_all(&vec![b'Y'; 400 * 1024]).unwrap();
        writer.flush().unwrap();
    }
    let bounded = read_bounded_tail_from_file(&mut read_handle, MAX_RUNNER_DIAGNOSTIC_BYTES).unwrap();
    assert!(bounded.len() <= MAX_RUNNER_DIAGNOSTIC_BYTES as usize);

    // Concurrent writer thread appending to a live log while collecting.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_w = stop.clone();
    let grow_live = runner.join("sl.log");
    fs::write(&grow_live, "init\n").unwrap();
    let grow_live_w = grow_live.clone();
    let writer_thread = std::thread::spawn(move || {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&grow_live_w)
            .unwrap();
        let chunk = "live-append-🔥-line\n".repeat(256);
        while !stop_w.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = f.write_all(chunk.as_bytes());
        }
    });
    std::thread::sleep(Duration::from_millis(15));
    let (_, live_data) =
        read_allowlisted_runner_file(&runner, "sl.log", MAX_RUNNER_DIAGNOSTIC_BYTES).unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer_thread.join().unwrap();
    assert!(live_data.len() <= MAX_RUNNER_DIAGNOSTIC_BYTES as usize);
    assert!(std::str::from_utf8(&live_data).is_ok());

    // 3. Total output budget across all 7 oversized runner files.
    let big = "0123456789abcdef\n".repeat(40_000); // ~680 KiB each
    for &(name, _) in RUNNER_DIAGNOSTIC_ALLOWLIST {
        fs::write(runner.join(name), &big).unwrap();
    }
    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        larp_exe: Some(larp_exe.display().to_string()),
        ..Default::default()
    };
    let rep = prepare(&r, &base, "Low FPS / stutter", json!({}));
    let runner_total_bytes: usize = rep
        .files
        .iter()
        .filter(|(k, _)| k.starts_with("logs/runner/"))
        .map(|(_, v)| v.len())
        .sum();
    assert!(
        runner_total_bytes <= MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES,
        "runner diagnostic bytes {runner_total_bytes} exceeded budget {MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES}"
    );
    for (k, v) in &rep.files {
        if k.starts_with("logs/runner/") {
            assert!(
                v.len() <= MAX_RUNNER_DIAGNOSTIC_BYTES as usize,
                "{k} exceeded 512 KiB: {}",
                v.len()
            );
        }
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn redaction_covers_ini_secrets_username_variants_archive_names_preview_and_clipboard() {
    let sample = concat!(
        "[Upscalers]\n",
        "Sharpness = 0.5\n",
        "MenuKey = Insert\n",
        "ApiKey = sk-live-secret-999\n",
        "Auth-Token = tok-abc-123\n",
        "client_secret = cs-xyz-789\n",
        "LicenseKey = LIC-0000-9999\n",
        "DiscordWebhook = https://discord.com/api/webhooks/123/secret\n",
        "Password = hunter2\n",
        "Path1 = C:\\Users\\Alice Smith\\Games\\log.txt\n",
        "Path2 = /home/alice/game/log.txt\n",
        "Path3 = /Users/bob/Library/log.txt\n",
        "UserMix = ALICEX and alicex\n",
        "Header = Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret\n",
    );
    let redacted = redact_report_text_with_env(sample, &["AliceX"], &[r"D:\Homes\AliceHome"]);
    assert!(redacted.contains("Sharpness = 0.5"));
    assert!(redacted.contains("MenuKey = Insert"));
    for leak in [
        "sk-live-secret-999",
        "tok-abc-123",
        "cs-xyz-789",
        "LIC-0000-9999",
        "webhooks/123/secret",
        "hunter2",
        "Alice Smith",
        "/home/alice/",
        "/Users/bob/",
        "ALICEX",
        "alicex",
        "eyJhbGciOiJIUzI1NiJ9",
    ] {
        assert!(!redacted.contains(leak), "secret leaked: {leak}\n{redacted}");
    }

    // End-to-end consistency across archive, archive filename, preview, and clipboard summary.
    let base = std::env::temp_dir().join(format!("report-redact-all-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let last = logs.join("incidents/last");
    let runner = base.join("bin");
    fs::create_dir_all(&last).unwrap();
    fs::create_dir_all(&runner).unwrap();
    let larp_exe = runner.join("larp.exe");
    fs::write(&larp_exe, b"stub").unwrap();
    fs::write(
        runner.join("optiscaler.ini"),
        "[Auth]\nApiKey = super-secret-key\nSharpness = 0.4\nLogDir = /home/secretperson/logs\n",
    )
    .unwrap();
    let env_user = std::env::var("USERNAME").unwrap_or_default();
    let bad_id = if env_user.len() >= 3 && env_user.bytes().all(|b| b.is_ascii_alphanumeric()) {
        format!("inc-{env_user}-1")
    } else {
        "inc-1".to_owned()
    };
    fs::write(
        last.join("incident.json"),
        json!({
            "incident_id": bad_id,
            "gpu": "Arc B580",
            "driver": "32.0.101.9261",
            "diagnosis": {
                "title": "GPU hang",
                "cause": "Device hung while accessing C:\\Users\\SecretPerson\\shader.dxil",
                "evidenceLine": "DXGI_ERROR_DEVICE_HUNG at /home/secretperson/run ApiKey=secret-in-diag"
            }
        })
        .to_string(),
    )
    .unwrap();

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        larp_exe: Some(larp_exe.display().to_string()),
        ..Default::default()
    };
    let clipboard = build_readonly_summary(&r, &base, "Crashed or froze");
    let mut check = json!({"path": "/home/secretperson/x", "token": "ApiKey=check-secret"});
    scrub(&mut check);
    let rep = prepare(&r, &base, "Crashed or froze", check.clone());
    assert_eq!(clipboard, rep.summary);
    assert!(clipboard.contains("/home/<REDACTED>/run"));
    assert!(clipboard.contains("ApiKey=<REDACTED>"));
    assert!(!check.to_string().contains("secretperson"));
    assert!(!check.to_string().contains("check-secret"));
    let mut preview_repairs = json!([{"target": "C:\\Users\\SecretPerson\\settings.ini", "evidence": "AuthToken=repair-secret"}]);
    scrub(&mut preview_repairs);
    assert!(!preview_repairs.to_string().contains("SecretPerson"));
    assert!(!preview_repairs.to_string().contains("repair-secret"));
    for text_val in [&clipboard, &rep.summary] {
        assert!(!text_val.contains("SecretPerson"));
        assert!(!text_val.contains("secretperson"));
        assert!(!text_val.contains("secret-in-diag"));
        if env_user.len() >= 3 {
            assert!(!text_val.to_ascii_lowercase().contains(&env_user.to_ascii_lowercase()));
        }
    }
    let zip_path = rep.save("Note ApiKey=secret-note".to_owned(), false, false).unwrap();
    if env_user.len() >= 3 && env_user.bytes().all(|b| b.is_ascii_alphanumeric()) {
        let fname = Path::new(&zip_path).file_name().unwrap().to_string_lossy();
        assert!(
            !fname.to_ascii_lowercase().contains(&env_user.to_ascii_lowercase()),
            "archive filename leaked username: {fname}"
        );
    }
    let mut zip = zip::ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut s = String::new();
        entry.read_to_string(&mut s).unwrap();
        assert!(!s.contains("super-secret-key"));
        assert!(!s.contains("secretperson"));
        assert!(!s.contains("SecretPerson"));
        assert!(!s.contains("secret-in-diag"));
        assert!(!s.contains("secret-note"));
    }
    drop(zip);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn crash_summary_states_diagnosis_and_cause_only_when_evidence_present() {
    let no_evidence = json!({
        "runtime_commit": "abc1234",
        "gpu": "Arc B580",
        "driver": "32.0.101.9261",
        "profile": "series-x",
        "diagnosis": {
            "title": "Speculative GPU hang",
            "cause": "Unproven speculative cause",
            "evidenceLine": "   ",
            "exitCode": 0
        }
    });
    let s_none = format_summary("inc-1", "Crashed or froze", &no_evidence);
    assert!(s_none.contains("No confirmed crash diagnosis"));
    assert!(!s_none.contains("Speculative GPU hang"));
    assert!(!s_none.contains("Unproven speculative cause"));

    let with_evidence = json!({
        "runtime_commit": "abc1234",
        "gpu": "Arc B580",
        "driver": "32.0.101.9261",
        "profile": "series-x",
        "diagnosis": {
            "title": "DXGI Device Removed",
            "cause": "Driver reset after TDR",
            "reasonCode": "0x887A0006",
            "evidenceLine": "DXGI_ERROR_DEVICE_HUNG at frame 42"
        }
    });
    let s_ev = format_summary("inc-2", "Crashed or froze", &with_evidence);
    assert!(s_ev.contains("DXGI Device Removed"));
    assert!(s_ev.contains("Cause: Driver reset after TDR"));
    assert!(s_ev.contains("Reason 0x887A0006"));
    assert!(s_ev.contains("DXGI_ERROR_DEVICE_HUNG at frame 42"));
}

#[test]
fn redaction_scans_all_assignments_comments_and_multiword_homes() {
    let input = concat!(
        "; ApiKey = secret\n",
        "# webhook_url=https://hooks.example/abc\n",
        "frame=42 ApiKey=super-secret mode=xess\n",
        "url=https://host?license_key=XYZ&v=1\n",
        "Authorization: Bearer secret ApiKey=other\n",
        "RenderScale=0.75 Upscaler=XeSS\n",
        "unix=/home/John Doe/logs/play.log\n",
        "win=C:\\Users\\John Doe\\logs\\play.log\n",
        "win_fwd=C:/Users/John Doe/logs/play.log\n",
        "win_json=C:\\\\Users\\\\John Doe\\\\logs\\\\play.log\n",
    );
    let redacted = redact_report_text_with_env(
        input,
        &[],
        &["/home/John Doe/", r"C:\Users\John Doe\"],
    );
    assert!(redacted.contains("; ApiKey =<REDACTED>\n"), "{redacted}");
    assert!(redacted.contains("# webhook_url=<REDACTED>\n"), "{redacted}");
    assert!(redacted.contains("frame=42 ApiKey=<REDACTED>\n"), "{redacted}");
    assert!(
        redacted.contains("url=https://host?license_key=<REDACTED>\n"),
        "{redacted}"
    );
    assert!(
        redacted.contains("Authorization: <REDACTED>\n"),
        "{redacted}"
    );
    assert!(
        redacted.contains("RenderScale=0.75 Upscaler=XeSS\n"),
        "{redacted}"
    );
    assert!(redacted.contains("unix=<REDACTED>/logs/play.log\n"), "{redacted}");
    assert!(redacted.contains("win=<REDACTED>\\logs\\play.log\n"), "{redacted}");
    assert!(redacted.contains("win_fwd=<REDACTED>/logs/play.log\n"), "{redacted}");
    assert!(
        redacted.contains("win_json=<REDACTED>\\\\logs\\\\play.log\n"),
        "{redacted}"
    );
    for leak in [
        "secret",
        "hooks.example",
        "super-secret",
        "XYZ",
        "other",
        "John",
        "Doe",
    ] {
        assert!(!redacted.contains(leak), "leaked {leak:?} in:\n{redacted}");
    }
}

#[test]
fn runner_diagnostics_reject_ancestor_reparse_and_discover_case_insensitively() {
    let base = std::env::temp_dir().join(format!("report-ancestor-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let real_parent = base.join("real_parent");
    let real_runner = real_parent.join("runner");
    fs::create_dir_all(&real_runner).unwrap();
    fs::write(real_runner.join("OptiScaler.log"), "case-mixed-ok\n").unwrap();

    // ParentDir traversal in runner_dir must be rejected.
    let traversal = real_runner.join("..").join("runner");
    assert!(verify_runner_dir_clean(&traversal).is_none());

    // Non-Windows case-insensitive discovery helper: prefers exact lowercase on collision
    // and yields deterministic RUNNER_DIAGNOSTIC_ALLOWLIST order.
    let selected = select_allowlisted_runner_names([
        "Streamline.LOG",
        "OptiScaler.log",
        "optiscaler.log",
        "NVNGX.Log",
        "forbidden.log",
    ]);
    assert_eq!(
        selected,
        vec![
            "optiscaler.log".to_owned(),
            "NVNGX.Log".to_owned(),
            "Streamline.LOG".to_owned(),
        ]
    );
    let discovered = discover_allowlisted_runner_names(&real_runner);
    assert_eq!(discovered, vec!["OptiScaler.log".to_owned()]);

    #[cfg(windows)]
    {
        let link_dir = base.join("link_dir");
        let st = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_dir.display().to_string(),
                &real_parent.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(st.status.success(), "mklink /J failed: {:?}", st);
        let ancestor_via_link = link_dir.join("runner");
        assert!(
            verify_runner_dir_clean(&ancestor_via_link).is_none(),
            "ancestor junction in runner_dir must be rejected"
        );
        assert!(
            read_allowlisted_runner_file(
                &ancestor_via_link,
                "optiscaler.log",
                MAX_RUNNER_DIAGNOSTIC_BYTES
            )
            .is_none(),
            "file under ancestor junction must be rejected"
        );
        let mut files = Files::new();
        collect_runner_diagnostics(
            &ancestor_via_link,
            &mut files,
            MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES,
        );
        assert!(files.is_empty());
        let _ = fs::remove_dir(&link_dir);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link_dir = base.join("link_dir");
        symlink(&real_parent, &link_dir).unwrap();
        let ancestor_via_link = link_dir.join("runner");
        assert!(verify_runner_dir_clean(&ancestor_via_link).is_none());
        let mut files = Files::new();
        collect_runner_diagnostics(
            &ancestor_via_link,
            &mut files,
            MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES,
        );
        assert!(files.is_empty());

        let outside = base.join("outside.log");
        fs::write(&outside, "secret-outside\n").unwrap();
        let sym_file = real_runner.join("nvngx.log");
        symlink(&outside, &sym_file).unwrap();
        assert!(
            read_allowlisted_runner_file(
                &real_runner,
                "nvngx.log",
                MAX_RUNNER_DIAGNOSTIC_BYTES
            )
            .is_none()
        );
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn large_play_log_does_not_starve_runner_diagnostics_sub_budget() {
    let base = std::env::temp_dir().join(format!("report-subbudget-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let logs = base.join("logs");
    let runner = base.join("bin");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&runner).unwrap();
    let larp_exe = runner.join("larp.exe");
    fs::write(&larp_exe, b"stub").unwrap();

    // > 2.5 MiB play.log must NOT starve runner diagnostics.
    let huge_play = "frame 1234 normal gameplay log line\n".repeat(80_000);
    assert!(huge_play.len() > 2_500_000);
    fs::write(logs.join("play.log"), &huge_play).unwrap();

    fs::write(runner.join("optiscaler.log"), "optiscaler-present\n").unwrap();
    fs::write(
        runner.join("optiscaler.ini"),
        "[Upscalers]\nSharpness=0.5\n",
    )
    .unwrap();
    // Oversized additional runner logs to verify the isolated 1 MiB / 512 KiB caps still hold.
    let big_runner = "0123456789abcdef\n".repeat(40_000); // ~680 KiB each
    for name in [
        "dlssg_to_xefg.log",
        "dlssg_to_fsr3.log",
        "nvngx.log",
        "sl.log",
        "streamline.log",
    ] {
        fs::write(runner.join(name), &big_runner).unwrap();
    }

    let r = ResolvedPaths {
        logs_dir: Some(logs.display().to_string()),
        larp_exe: Some(larp_exe.display().to_string()),
        ..Default::default()
    };
    let rep = prepare(&r, &base, "Low FPS / stutter", json!({}));
    assert!(
        rep.files.contains_key("logs/runner/optiscaler.log"),
        "play.log starved optiscaler.log"
    );
    assert!(
        rep.files.contains_key("logs/runner/optiscaler.ini"),
        "play.log starved optiscaler.ini"
    );
    let runner_total: usize = rep
        .files
        .iter()
        .filter(|(k, _)| k.starts_with("logs/runner/"))
        .map(|(_, v)| v.len())
        .sum();
    assert!(runner_total > 0);
    assert!(
        runner_total <= MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES,
        "runner total {runner_total} exceeded {MAX_RUNNER_DIAGNOSTICS_TOTAL_BYTES}"
    );
    for (k, v) in &rep.files {
        if k.starts_with("logs/runner/") {
            assert!(
                v.len() <= MAX_RUNNER_DIAGNOSTIC_BYTES as usize,
                "{k} exceeded 512 KiB: {}",
                v.len()
            );
        }
    }

    let _ = fs::remove_dir_all(&base);
}
