//! Single-module VIrage v1.1.2 (`sdk/virage.h`, GPL-3.0-or-later) benchmark bridge.
//!
//! Strictly NOT a general mod/ASI loader: inert unless `LARP_BENCH_MODULE` is set
//! to a non-empty absolute local disk path, and fails closed unless paired with a
//! valid 64-hex `LARP_BENCH_SHA256` without `LARP_BENCH_ROUTE`.

use std::ffi::{OsStr, c_void};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use larp_hle::settings::EffectiveSettings;

const VIRAGE_API_VERSION: u32 = 1;
const PORT_NAME: &str = "battlemage-unified";
const MANIFEST_INTERVAL: Duration = Duration::from_secs(1);
const UNVERIFIED_MANIFEST_FIELDS: &[&str] = &[
    "live_render_resolution",
    "live_fg_multiplier",
    "live_fps_1s",
    "live_vram_bytes",
];

static PRE_EXIT_ONCE: AtomicBool = AtomicBool::new(false);
static MANIFEST_STARTED: AtomicBool = AtomicBool::new(false);

/// C ABI title descriptor (`sdk/virage.h` v1, GPL-3.0-or-later).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct VirageTitleInfo {
    struct_size: u32,
    version: u32,
    image_base: usize,
    image_size: u64,
    exe_path: *const u16,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<VirageTitleInfo>() == 32);
    assert!(std::mem::align_of::<VirageTitleInfo>() == 8);
    assert!(std::mem::offset_of!(VirageTitleInfo, struct_size) == 0);
    assert!(std::mem::offset_of!(VirageTitleInfo, version) == 4);
    assert!(std::mem::offset_of!(VirageTitleInfo, image_base) == 8);
    assert!(std::mem::offset_of!(VirageTitleInfo, image_size) == 16);
    assert!(std::mem::offset_of!(VirageTitleInfo, exe_path) == 24);
};

// Pure-Rust RFC 6234 SHA-256 (zero unsafe, zero extra crates).
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
    0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
];
const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
    0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
    0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
    0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
    0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
    0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
    0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
    0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, chunk) in w[..16].iter_mut().zip(block.chunks_exact(4)) {
            *slot = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(big_s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bits = self.total_bits.to_be_bytes();
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf = [0u8; 64];
            self.buf_len = 0;
        } else {
            for b in &mut self.buf[self.buf_len..56] {
                *b = 0;
            }
        }
        self.buf[56..64].copy_from_slice(&bits);
        let block = self.buf;
        Self::compress(&mut self.state, &block);
        let mut out = [0u8; 32];
        for (dst, word) in out.chunks_exact_mut(4).zip(self.state) {
            dst.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

fn parse_asked(value: Option<&OsStr>) -> Option<PathBuf> {
    let raw = value?;
    if let Some(s) = raw.to_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    } else {
        (!raw.is_empty()).then(|| PathBuf::from(raw))
    }
}

/// Returns the requested benchmark module path if `LARP_BENCH_MODULE` is set and non-empty.
pub(crate) fn asked() -> Option<PathBuf> {
    parse_asked(std::env::var_os("LARP_BENCH_MODULE").as_deref())
}

fn validate_sha256(raw: Option<&OsStr>) -> Result<String, &'static str> {
    let s = raw
        .and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("no_sha256")?;
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("bad_sha256");
    }
    Ok(s.to_ascii_lowercase())
}

fn validate_module_path_str(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("bad_path");
    }
    // Reject UNC paths (`\\server\share`, `//server/share`) and Win32 device namespaces (`\\?\`, `\\.\`).
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err("bad_path");
    }
    // Require an absolute local drive-letter path (`C:\...` or `C:/...`).
    let bytes = raw.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return Err("bad_path");
    }
    Ok(())
}

fn validate_request(
    module_path: &Path,
    sha256_env: Option<&OsStr>,
    route_env: Option<&OsStr>,
) -> Result<String, &'static str> {
    if route_env
        .and_then(OsStr::to_str)
        .is_some_and(|s| !s.trim().is_empty())
        || route_env.is_some_and(|r| r.to_str().is_none() && !r.is_empty())
    {
        return Err("conflict_route");
    }
    let path_str = module_path.to_str().ok_or("bad_path")?;
    validate_module_path_str(path_str)?;
    validate_sha256(sha256_env)
}

fn constant_time_eq_hex(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_win_path(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\\.\"))
        .unwrap_or(raw);
    trimmed.replace('/', "\\").to_ascii_lowercase()
}

fn is_under_dir(norm_path: &str, norm_dir: &str) -> bool {
    let dir = norm_dir.trim_end_matches('\\');
    if dir.is_empty() {
        return false;
    }
    norm_path
        .strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('\\'))
}

/// Returns `Err("virage:other_module")` when a loaded process module matches any
/// foreign mod/proxy/injector pattern. Explicit denylist checks run before the
/// `System32` / upscaler / Streamline allowlist; non-`.dll`/`.asi` entries (such
/// as `larp.exe`) and benign OS/runtime DLLs (e.g. `WinSxS`, `libxell.dll`) pass.
fn classify_loaded_module(module_path: &str, system_dir: &str) -> Result<(), &'static str> {
    let norm = normalize_win_path(module_path);
    let (parent, file_name) = match norm.rsplit_once('\\') {
        Some((p, f)) => (p, f),
        None => ("", norm.as_str()),
    };
    if file_name.is_empty() {
        return Ok(());
    }
    // Always reject `.asi` modules and known foreign hook/unlocker DLLs.
    if file_name.ends_with(".asi")
        || file_name == "vicehook.dll"
        || file_name.starts_with("dlssunlocked")
        || file_name.starts_with("mfgunlocker")
    {
        return Err("virage:other_module");
    }
    if !file_name.ends_with(".dll") {
        return Ok(());
    }
    // Reject any DLL loaded from `mods`, `plugins`, `mfg`, or `mfg-unlocker`.
    if parent
        .split('\\')
        .any(|seg| matches!(seg, "mods" | "plugins" | "mfg" | "mfg-unlocker"))
    {
        return Err("virage:other_module");
    }
    let norm_sys = normalize_win_path(system_dir);
    let in_system32 = is_under_dir(&norm, &norm_sys);
    if file_name == "winmm.dll" {
        return if in_system32 {
            Ok(())
        } else {
            Err("virage:other_module")
        };
    }
    if in_system32
        || file_name == "d3d12core.dll"
        || file_name.starts_with("libxess")
        || file_name.starts_with("amd_fidelityfx")
        || file_name.starts_with("nvngx_")
        || file_name.starts_with("sl.")
    {
        return Ok(());
    }
    Ok(())
}

fn sanitize_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains(['\\', '/'])
        || trimmed.as_bytes().get(1) == Some(&b':')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return "unknown".to_owned();
    }
    trimmed.to_owned()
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
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_bench_state_json(
    version: &str,
    module_sha256: &str,
    loaded: bool,
    error: Option<&str>,
) -> String {
    let mut out = String::with_capacity(192);
    out.push_str("{\"schema\":1,\"engine\":\"classic\",\"version\":");
    push_json_str(&mut out, &sanitize_token(version));
    out.push_str(",\"module_sha256\":");
    let clean_sha = if module_sha256.len() == 64
        && module_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        module_sha256.to_ascii_lowercase()
    } else {
        String::new()
    };
    push_json_str(&mut out, &clean_sha);
    let _ = write!(out, ",\"loaded\":{loaded},\"error\":");
    match error {
        Some(err) => push_json_str(&mut out, &sanitize_token(err)),
        None => out.push_str("null"),
    }
    out.push_str("}\n");
    out
}

struct PortManifestInfo<'a> {
    version: &'a str,
    commit: &'a str,
    build_id: &'a str,
    console: &'static str,
    settings: &'a EffectiveSettings,
    adapter_name: Option<&'a str>,
    driver_version: Option<&'a str>,
    xess_ready: bool,
    xess_version: Option<&'a str>,
    upscaler_live: bool,
}

fn format_port_manifest_json(info: &PortManifestInfo<'_>) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("{\"schema_version\":1,\"port\":");
    push_json_str(&mut out, PORT_NAME);
    out.push_str(",\"version\":");
    push_json_str(&mut out, &sanitize_token(info.version));
    out.push_str(",\"commit\":");
    push_json_str(&mut out, &sanitize_token(info.commit));

    out.push_str(",\"settings\":{\"console\":");
    push_json_str(&mut out, info.console);
    out.push_str(",\"upscaler\":");
    push_json_str(&mut out, &sanitize_token(&info.settings.upscaler));
    if let Some(mode) = info.settings.upscaler_mode.as_deref() {
        out.push_str(",\"upscaler_mode\":");
        push_json_str(&mut out, &sanitize_token(mode));
    }
    let _ = write!(out, ",\"frame_generation\":{}", info.settings.frame_generation);
    if let Some(mode) = info.settings.frame_generation_mode.as_deref() {
        out.push_str(",\"frame_generation_mode\":");
        push_json_str(&mut out, &sanitize_token(mode));
    }
    if let Some(gen_name) = info.settings.frame_generator.as_deref() {
        out.push_str(",\"frame_generator\":");
        push_json_str(&mut out, &sanitize_token(gen_name));
    }
    if let Some(fps) = info.settings.frame_rate {
        let _ = write!(out, ",\"frame_rate\":{fps}");
    }
    if let Some(res) = info.settings.resolution.as_deref() {
        out.push_str(",\"resolution\":");
        push_json_str(&mut out, &sanitize_token(res));
    }
    out.push_str(",\"display_mode\":");
    push_json_str(&mut out, &sanitize_token(&info.settings.display_mode));
    if let Some(hdr) = info.settings.hdr {
        let _ = write!(out, ",\"hdr\":{hdr}");
    }
    if let Some(sync) = info.settings.sync_interval {
        let _ = write!(out, ",\"sync_interval\":{sync}");
    }
    out.push('}');

    out.push_str(",\"info\":{\"build_id\":");
    push_json_str(&mut out, &sanitize_token(info.build_id));
    if let Some(name) = info.adapter_name {
        out.push_str(",\"adapter_name\":");
        push_json_str(&mut out, &sanitize_token(name));
    }
    if let Some(driver) = info.driver_version {
        out.push_str(",\"driver_version\":");
        push_json_str(&mut out, &sanitize_token(driver));
    }
    let _ = write!(out, ",\"xess_ready\":{}", info.xess_ready);
    if let Some(ver) = info.xess_version {
        out.push_str(",\"xess_version\":");
        push_json_str(&mut out, &sanitize_token(ver));
    }
    let _ = write!(out, ",\"upscaler_live\":{}", info.upscaler_live);
    out.push('}');

    out.push_str(",\"unverified_fields\":[");
    for (i, field) in UNVERIFIED_MANIFEST_FIELDS.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_str(&mut out, field);
    }
    out.push_str("]}\n");
    out
}

fn write_file_atomic(target: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_name = target
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target file name"))?;
    tmp_name.push(".tmp");
    let tmp = target.with_file_name(tmp_name);
    std::fs::write(&tmp, content.as_bytes())?;
    std::fs::rename(&tmp, target)
}

fn write_bench_state(module_sha256: &str, loaded: bool, error: Option<&str>) {
    let Some(run_dir) = std::env::var_os("BENCHMARK_RUN_DIR").filter(|s| !s.is_empty()) else {
        return;
    };
    let target = PathBuf::from(run_dir).join("bench-state.json");
    let json = format_bench_state_json(crate::port_cli::port_version(), module_sha256, loaded, error);
    if let Err(err) = write_file_atomic(&target, &json) {
        tracing::warn!(error = %err, "bench_module: failed to write bench-state.json");
    }
}

fn build_live_port_manifest(settings_path: Option<&Path>) -> String {
    let version = crate::port_cli::port_version();
    let commit = crate::header::commit();
    let build_id = crate::port_cli::port_build_id(crate::header::build_name(), commit);
    let console = match larp_gpu::console::current() {
        larp_gpu::console::Console::SeriesS => "series-s",
        larp_gpu::console::Console::SeriesX => "series-x",
    };
    let settings = larp_hle::settings::effective_snapshot(settings_path);
    // Use strictly lock-free, init-free `OnceLock` / atomic getters so the 1 Hz
    // updater never initializes D3D12 or contends on `host.presenter`.
    let (adapter_name, driver_version) = larp_gpu::adapter_info();
    let xess_ready = larp_gpu::xess::ready();
    let xess_version = larp_gpu::xess::version();
    let upscaler_live = larp_gpu::dlss::live();
    format_port_manifest_json(&PortManifestInfo {
        version,
        commit,
        build_id: &build_id,
        console,
        settings: &settings,
        adapter_name: adapter_name.as_deref(),
        driver_version: driver_version.as_deref(),
        xess_ready,
        xess_version: xess_version.as_deref(),
        upscaler_live,
    })
}

fn start_port_manifest_updater() {
    let Some(target) = std::env::var_os("BENCHMARK_PORT_MANIFEST")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    if MANIFEST_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let settings_file = larp_hle::runtime::title().settings_file();
    let settings_path = (!settings_file.as_os_str().is_empty()).then_some(settings_file);
    let initial = build_live_port_manifest(settings_path.as_deref());
    if let Err(err) = write_file_atomic(&target, &initial) {
        tracing::warn!(error = %err, "bench_module: failed to write initial port.json");
    }
    let _ = std::thread::Builder::new()
        .name("larp-port-manifest".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(MANIFEST_INTERVAL);
                if PRE_EXIT_ONCE.load(Ordering::Acquire) {
                    break;
                }
                let json = build_live_port_manifest(settings_path.as_deref());
                if let Err(err) = write_file_atomic(&target, &json) {
                    tracing::debug!(error = %err, "bench_module: failed to update port.json");
                }
            }
        });
}

/// Executes the pre-exit flush at most once without panicking across FFI or
/// acquiring `host.presenter` (avoiding self-deadlock inside `Present` hooks).
fn run_pre_exit_once(
    flag: &AtomicBool,
    reason: u32,
    save_cache: impl FnOnce(),
    flush_logs: impl FnOnce(),
) -> bool {
    if flag.swap(true, Ordering::AcqRel) {
        return false;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tracing::info!(reason, "bench_module: pre-exit flush requested");
        save_cache();
    }));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(flush_logs));
    true
}

#[cfg_attr(not(windows), allow(dead_code))]
extern "C" fn pre_exit_callback(reason: u32, _ctx: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        // Lock-safety audit: `larp_gpu::shutdown()` acquires `host.presenter`
        // (self-deadlocks for 500 ms and latches `SHUTDOWN_DONE=TimedOut` if
        // invoked from a Present hook). `save_pipeline_cache()` only waits on
        // the disk writer queue and flushes `created`/`manifest` leaf locks
        // without touching D3D12 or `host.presenter`; `logging::flush()` uses
        // only its internal `sink -> queue` locks.
        run_pre_exit_once(
            &PRE_EXIT_ONCE,
            reason,
            larp_gpu::pipeline::save_pipeline_cache,
            larp_core::logging::flush,
        );
    });
}

#[cfg(windows)]
fn system_directory() -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut sys = vec![0u16; 260];
    // SAFETY: valid writable buffer with length `sys.len()`.
    let n = unsafe { GetSystemDirectoryW(sys.as_mut_ptr(), sys.len() as u32) } as usize;
    if n == 0 {
        return None;
    }
    if n >= sys.len() {
        sys.resize(n + 1, 0);
        // SAFETY: resized buffer holds the reported directory length plus NUL.
        let n2 = unsafe { GetSystemDirectoryW(sys.as_mut_ptr(), sys.len() as u32) } as usize;
        if n2 == 0 || n2 >= sys.len() {
            return None;
        }
        return Some(OsString::from_wide(&sys[..n2]).to_string_lossy().into_owned());
    }
    Some(OsString::from_wide(&sys[..n]).to_string_lossy().into_owned())
}

/// Pre-loads `%SystemRoot%\System32\winmm.dll` before `nvprofile::startup_heap`
/// so `nvapi64.dll` cannot implicitly load a side-by-side `winmm.dll` proxy.
#[cfg(windows)]
pub(crate) fn preload_system_winmm() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let Some(sys_dir) = system_directory() else {
        tracing::warn!("bench_module: GetSystemDirectoryW failed; cannot preload System32\\winmm.dll");
        return;
    };
    let path = PathBuf::from(sys_dir).join("winmm.dll");
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL-terminated full path to `%SystemRoot%\System32\winmm.dll`.
    if unsafe { LoadLibraryW(wide.as_ptr()) }.is_null() {
        tracing::warn!("bench_module: failed to preload System32\\winmm.dll");
    }
}

#[cfg(windows)]
fn open_locked_disk_file(path: &Path) -> Result<std::fs::File, &'static str> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_TYPE_DISK, GetFileType,
        OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL-terminated absolute local path; share only reads so no writer
    // or deleter can swap the verified module before `LoadLibraryW` completes.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err("open_failed");
    }
    // SAFETY: `handle` is a newly acquired valid OS file handle owned exclusively by `file`.
    let file = unsafe { std::fs::File::from_raw_handle(handle.cast()) };
    // SAFETY: `handle` remains open and valid while owned by `file`.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err("not_disk_file");
    }
    Ok(file)
}

#[cfg(windows)]
fn hash_file(file: &mut std::fs::File) -> Result<String, &'static str> {
    use std::io::Read;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|_| "read_failed")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

#[cfg(windows)]
fn module_path_string(module: windows_sys::Win32::Foundation::HMODULE) -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;

    const MAX_UNITS: usize = 32_768;
    let mut cap = 520usize;
    while cap <= MAX_UNITS {
        let mut buf = vec![0u16; cap];
        // SAFETY: writable buffer of `buf.len()` UTF-16 code units.
        let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            return None;
        }
        if n < cap {
            return Some(String::from_utf16_lossy(&buf[..n]));
        }
        if cap == MAX_UNITS {
            return None;
        }
        cap = cap.saturating_mul(2).min(MAX_UNITS);
    }
    None
}

#[cfg(windows)]
fn check_no_foreign_modules() -> Result<(), &'static str> {
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let sys_dir = system_directory().ok_or("enum_modules_failed")?;
    // SAFETY: pseudo-handle for current process requires no close.
    let process = unsafe { GetCurrentProcess() };
    let mut modules: Vec<HMODULE> = vec![std::ptr::null_mut(); 128];
    let elem_size = std::mem::size_of::<HMODULE>();
    loop {
        let cb = (modules.len() * elem_size) as u32;
        let mut cb_needed: u32 = 0;
        // SAFETY: `modules` provides `cb` writable bytes for module handles.
        let ok = unsafe { K32EnumProcessModules(process, modules.as_mut_ptr(), cb, &mut cb_needed) };
        if ok == 0 {
            return Err("enum_modules_failed");
        }
        let needed = cb_needed as usize;
        if needed <= cb as usize {
            modules.truncate(needed / elem_size);
            break;
        }
        let next_len = needed.div_ceil(elem_size).max(modules.len().saturating_mul(2));
        if next_len > 65_536 {
            return Err("enum_modules_failed");
        }
        modules.resize(next_len, std::ptr::null_mut());
    }
    for module in modules {
        if let Some(path) = module_path_string(module) {
            classify_loaded_module(&path, &sys_dir)?;
        }
    }
    Ok(())
}

/// Validates, hashes (TOCTOU-free), verifies no foreign modules are loaded,
/// loads the single VIrage benchmark module, completes the `sdk/virage.h` v1
/// handshake, and writes `bench-state.json` (plus optional 1 Hz `port.json`).
pub(crate) fn load(module_path: &Path, image_base: usize, image_size: usize) -> Result<()> {
    let expected = match validate_request(
        module_path,
        std::env::var_os("LARP_BENCH_SHA256").as_deref(),
        std::env::var_os("LARP_BENCH_ROUTE").as_deref(),
    ) {
        Ok(sha) => sha,
        Err(code) => {
            write_bench_state("", false, Some(code));
            anyhow::bail!("bench_module: rejected ({code})");
        }
    };

    #[cfg(windows)]
    {
        match load_windows(module_path, &expected, image_base, image_size) {
            Ok(()) => {
                write_bench_state(&expected, true, None);
                start_port_manifest_updater();
                Ok(())
            }
            Err((sha, code)) => {
                write_bench_state(&sha, false, Some(&code));
                anyhow::bail!("bench_module: failed ({code})");
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (image_base, image_size);
        write_bench_state(&expected, false, Some("unsupported_platform"));
        anyhow::bail!("bench_module: unsupported platform");
    }
}

#[cfg(windows)]
fn load_windows(
    module_path: &Path,
    expected_sha256: &str,
    image_base: usize,
    image_size: usize,
) -> Result<(), (String, String)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type OnTitleMappedFn = unsafe extern "C" fn(*const VirageTitleInfo) -> i32;
    type PreExitCb = extern "C" fn(u32, *mut c_void);
    type SetPreExitCbFn = unsafe extern "C" fn(PreExitCb, *mut c_void) -> i32;

    // Step (a): open with FILE_SHARE_READ only, verify disk file, hash directly from handle.
    let mut locked_file = open_locked_disk_file(module_path)
        .map_err(|code| (String::new(), code.to_owned()))?;
    let actual_sha256 = hash_file(&mut locked_file)
        .map_err(|code| (String::new(), code.to_owned()))?;
    if !constant_time_eq_hex(&actual_sha256, expected_sha256) {
        return Err((actual_sha256, "sha256_mismatch".to_owned()));
    }

    // Step (b): enumerate loaded modules and fail closed if any foreign module is present.
    check_no_foreign_modules()
        .map_err(|code| (actual_sha256.clone(), code.to_owned()))?;

    // Step (c): keep `locked_file` (`FILE_SHARE_READ`) open across `LoadLibraryW`
    // so the verified file cannot be overwritten or deleted before mapping.
    let wide: Vec<u16> = module_path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL-terminated verified local disk path pinned by `locked_file`.
    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    drop(locked_file);
    if module.is_null() {
        return Err((actual_sha256, "load_failed".to_owned()));
    }

    // Do not call `FreeLibrary` on handshake failure: if `DllMain` initialized
    // threads or hooks, unloading before process exit is unsafe.
    // SAFETY: `module` is a live loaded module handle and symbol name is NUL-terminated.
    let Some(mapped_sym) = (unsafe { GetProcAddress(module, c"virage_on_title_mapped".as_ptr().cast()) })
    else {
        return Err((actual_sha256, "no_interface".to_owned()));
    };
    // SAFETY: symbol matches the required `sdk/virage.h` v1 signature.
    let on_title_mapped: OnTitleMappedFn = unsafe { std::mem::transmute(mapped_sym) };

    // SAFETY: `module` is a live loaded module handle and symbol name is NUL-terminated.
    if let Some(pre_exit_sym) =
        unsafe { GetProcAddress(module, c"virage_set_pre_exit_callback".as_ptr().cast()) }
    {
        // SAFETY: symbol matches the optional `sdk/virage.h` v1 signature.
        let set_pre_exit: SetPreExitCbFn = unsafe { std::mem::transmute(pre_exit_sym) };
        // SAFETY: `pre_exit_callback` is panic-safe and one-shot idempotent.
        let rc = unsafe { set_pre_exit(pre_exit_callback, std::ptr::null_mut()) };
        if rc != 0 {
            tracing::warn!(rc, "bench_module: virage_set_pre_exit_callback returned non-zero");
        }
    }

    let info = VirageTitleInfo {
        struct_size: std::mem::size_of::<VirageTitleInfo>() as u32,
        version: VIRAGE_API_VERSION,
        image_base,
        image_size: image_size as u64,
        exe_path: std::ptr::null(),
    };
    // SAFETY: `info` is valid for the duration of the synchronous handshake call.
    let code = unsafe { on_title_mapped(&info) };
    if code != 0 {
        return Err((actual_sha256, format!("title:{code}")));
    }
    tracing::info!(sha256 = %actual_sha256, "bench_module: VIrage benchmark module loaded");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_empty_module_env_is_inert() {
        assert_eq!(parse_asked(None), None);
        assert_eq!(parse_asked(Some(OsStr::new(""))), None);
        assert_eq!(parse_asked(Some(OsStr::new("   \t"))), None);
        assert_eq!(
            parse_asked(Some(OsStr::new(r"C:\bench\VIrage.asi"))),
            Some(PathBuf::from(r"C:\bench\VIrage.asi"))
        );
    }

    #[test]
    fn validation_fails_closed_on_sha_path_and_route_conflict() {
        let ok_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let ok_path = Path::new(r"C:\bench\VIrage.asi");

        assert_eq!(
            validate_request(ok_path, Some(OsStr::new(&ok_sha.to_ascii_uppercase())), None),
            Ok(ok_sha.to_owned())
        );
        assert_eq!(validate_request(ok_path, None, None), Err("no_sha256"));
        assert_eq!(
            validate_request(ok_path, Some(OsStr::new("   ")), None),
            Err("no_sha256")
        );
        assert_eq!(
            validate_request(ok_path, Some(OsStr::new("deadbeef")), None),
            Err("bad_sha256")
        );
        assert_eq!(
            validate_request(
                ok_path,
                Some(OsStr::new(
                    "zzzz456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                )),
                None
            ),
            Err("bad_sha256")
        );
        assert_eq!(
            validate_request(
                ok_path,
                Some(OsStr::new(ok_sha)),
                Some(OsStr::new(r"D:\routes\virage-reference.json"))
            ),
            Err("conflict_route")
        );
        assert_eq!(
            validate_request(ok_path, Some(OsStr::new(ok_sha)), Some(OsStr::new("  "))),
            Ok(ok_sha.to_owned())
        );

        for bad in [
            "",
            "VIrage.asi",
            r".\VIrage.asi",
            r"..\VIrage.asi",
            r"C:VIrage.asi",
            r"\bench\VIrage.asi",
            r"\\server\share\VIrage.asi",
            "//server/share/VIrage.asi",
            r"\\?\UNC\server\share\VIrage.asi",
            r"\\?\C:\bench\VIrage.asi",
            "C:\\bench\\bad\0.asi",
        ] {
            assert_eq!(validate_module_path_str(bad), Err("bad_path"), "path={bad:?}");
        }
        assert_eq!(validate_module_path_str(r"D:/bench/VIrage.asi"), Ok(()));
        assert!(!constant_time_eq_hex(ok_sha, &"0".repeat(64)));
        assert!(constant_time_eq_hex(ok_sha, ok_sha));
    }

    #[test]
    fn rfc6234_sha256_vectors_match() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 55/56/63/64-byte padding boundary check.
        let mut h = Sha256::new();
        h.update(&[b'a'; 55]);
        assert_eq!(
            hex_encode(&h.finalize()),
            "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[cfg(windows)]
    #[test]
    fn locked_disk_file_blocks_concurrent_write_open() {
        let dir = std::env::temp_dir().join(format!("larp_bench_mod_lock_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file_path = dir.join("probe.bin");
        std::fs::write(&file_path, b"abc").expect("write probe file");

        let mut locked = open_locked_disk_file(&file_path).expect("open locked disk file");
        let digest = hash_file(&mut locked).expect("hash locked file");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let write_attempt = std::fs::OpenOptions::new().write(true).open(&file_path);
        assert!(write_attempt.is_err(), "concurrent write open must fail while handle is held");

        // Concurrent read open remains permitted (matches `FILE_SHARE_READ`).
        let read_attempt = std::fs::OpenOptions::new().read(true).open(&file_path);
        assert!(read_attempt.is_ok(), "concurrent read open must remain allowed");
        drop(read_attempt);
        drop(locked);

        let write_after = std::fs::OpenOptions::new().write(true).open(&file_path);
        assert!(write_after.is_ok(), "write open must succeed after handle drops");
        drop(write_after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_module_classifier_matrix() {
        let sys = r"C:\Windows\System32";
        let rejects = [
            r"D:\bench\VIrage.asi",
            r"C:\Windows\System32\unexpected.asi",
            r"D:\Runners\bin\mods\helper.dll",
            r"C:\Users\alice\AppData\Local\larp\mods\foo.dll",
            r"D:\Runners\bin\plugins\bar.dll",
            r"D:\Runners\bin\mfg\baz.dll",
            r"D:\Runners\bin\mfg-unlocker\qux.dll",
            r"D:\Runners\bin\winmm.dll",
            r"C:\Windows\System32Fake\winmm.dll",
            r"D:\Runners\bin\ViceHook.dll",
            r"D:\Runners\bin\DLSSUnlocked_v2.dll",
            r"D:\Runners\bin\MFGUnlocker64.dll",
            r"D:\Runners\bin\mods\libxess.dll",
        ];
        for path in rejects {
            assert_eq!(
                classify_loaded_module(path, sys),
                Err("virage:other_module"),
                "should reject {path}"
            );
        }

        let allows = [
            r"D:\Runners\bin\larp.exe",
            r"C:\Windows\System32\winmm.dll",
            r"C:\Windows\System32\kernel32.dll",
            r"C:\Windows\System32\DriverStore\FileRepository\iigd\igc64.dll",
            r"D:\Runners\bin\D3D12\D3D12Core.dll",
            r"D:\Runners\bin\libxess.dll",
            r"D:\Runners\bin\libxess_fg.dll",
            r"D:\Runners\bin\amd_fidelityfx_dx12.dll",
            r"D:\Runners\bin\nvngx_dlss.dll",
            r"D:\Runners\bin\sl.interposer.dll",
            r"D:\Runners\bin\libxell.dll",
            r"C:\Windows\WinSxS\amd64_comctl32\comctl32.dll",
        ];
        for path in allows {
            assert_eq!(classify_loaded_module(path, sys), Ok(()), "should allow {path}");
        }
    }

    #[test]
    fn abi_layout_and_json_redaction_and_pre_exit_once() {
        assert_eq!(std::mem::size_of::<VirageTitleInfo>(), 32);
        assert_eq!(std::mem::align_of::<VirageTitleInfo>(), 8);

        let sha = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let state = format_bench_state_json(r"C:\Users\alice\build", sha, false, Some(r"C:\secret\err"));
        assert!(state.ends_with('\n'));
        assert!(state.contains("\"schema\":1"));
        assert!(state.contains("\"engine\":\"classic\""));
        assert!(state.contains("\"loaded\":false"));
        assert!(state.contains(&format!("\"module_sha256\":\"{sha}\"")));
        assert!(!state.contains("alice"));
        assert!(!state.contains("secret"));
        assert!(!state.contains("C:\\"));

        let ok_state = format_bench_state_json("0.9.0", sha, true, None);
        assert!(ok_state.contains("\"loaded\":true,\"error\":null"));

        let settings = EffectiveSettings {
            upscaler: "xess".to_owned(),
            upscaler_mode: Some("quality".to_owned()),
            frame_generation: false,
            frame_generation_mode: None,
            frame_generator: None,
            frame_rate: Some(120),
            resolution: Some("2560x1440".to_owned()),
            display_mode: "borderless".to_owned(),
            hdr: Some(false),
            sync_interval: Some(1),
        };
        let manifest = format_port_manifest_json(&PortManifestInfo {
            version: "0.9.0",
            commit: "c4230da",
            build_id: "0.9.0@c4230da",
            console: "series-x",
            settings: &settings,
            adapter_name: Some("Intel(R) Arc(TM) B580 Graphics"),
            driver_version: Some("32.0.101.9261"),
            xess_ready: true,
            xess_version: Some("2.0.2"),
            upscaler_live: false,
        });
        assert!(manifest.ends_with('\n'));
        assert!(manifest.contains("\"schema_version\":1"));
        assert!(manifest.contains("\"port\":\"battlemage-unified\""));
        assert!(manifest.contains("\"commit\":\"c4230da\""));
        assert!(manifest.contains("\"unverified_fields\":["));
        assert!(!manifest.contains("C:\\"));
        assert!(!manifest.contains("Users"));

        let flag = AtomicBool::new(false);
        let mut cache_calls = 0u32;
        let mut log_calls = 0u32;
        assert!(run_pre_exit_once(
            &flag,
            7,
            || {
                cache_calls += 1;
                panic!("simulated cache panic");
            },
            || {
                log_calls += 1;
            }
        ));
        assert!(!run_pre_exit_once(
            &flag,
            7,
            || cache_calls += 1,
            || log_calls += 1
        ));
        assert_eq!(cache_calls, 1);
        assert_eq!(log_calls, 1);
    }
}
