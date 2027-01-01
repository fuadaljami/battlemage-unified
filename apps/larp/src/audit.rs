//! Offline read-only shader risk scanner (`larp audit`) and Changed-Hash Manifest Gate.
//!
//! Reads `created-shaders.bin` (`VICPSHD1`) and optional `LARP_CARD_TIMES=1` `play.log`
//! files without ever touching shader/pipeline cache directories or `blobs.rs`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use larp_shader::gfx10::{self, Dpp, Encoding, Fields, Instruction, Operand};
use larp_shader::{Container, FourCC, HwStage, NativeProgram, native_programs};

/// Magic 8-byte header of `created-shaders.bin` (see `larp-gpu::pipeline::created`).
const SHADERS_TAG: &[u8; 8] = b"VICPSHD1";

/// Target host profile used to configure `larp_shader::emit::set_host_*` before translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    Xe2,
    Alchemist,
    Nv,
    Amd,
    Wine,
}

/// Matches `larp_gpu::descriptor::host` portable view heap sizing (`PORTABLE_VIEWS = 1_000_000`,
/// `SINGLES = 1 << 17`, `STAGED = 1 << 18`) so offline shader audits exercise the same
/// descriptor-heap clamping and S1.7 optimizer paths as live runs.
const AUDIT_PORTABLE_VIEWS: u32 = 1_000_000;
const AUDIT_VIEW_SINGLES: u32 = 1 << 17;
const AUDIT_VIEW_STAGED: u32 = 1 << 18;
const AUDIT_VIEW_HEAP_LIMIT: u32 = AUDIT_PORTABLE_VIEWS - 1;
const AUDIT_VIEW_TITLE_LIMIT: u32 =
    AUDIT_PORTABLE_VIEWS - (2 + AUDIT_VIEW_SINGLES + AUDIT_VIEW_STAGED);

impl Profile {
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Xe2 => "xe2",
            Profile::Alchemist => "alchemist",
            Profile::Nv => "nv",
            Profile::Amd => "amd",
            Profile::Wine => "wine",
        }
    }

    /// Configures `larp_shader::emit::set_host_*` globals and host view heap limits for this profile.
    pub fn apply(self) {
        use larp_shader::emit::{
            set_host_amd, set_host_barycentrics, set_host_doubles, set_host_intel,
            set_host_intel_xe_hpg, set_host_max_wave, set_host_min_wave, set_host_native_f16,
            set_host_nvidia, set_view_heap_limit, set_view_title_limit,
        };
        match self {
            Profile::Xe2 => {
                set_host_intel(true);
                set_host_intel_xe_hpg(false);
                set_host_nvidia(false);
                set_host_amd(false);
                set_host_min_wave(16);
                set_host_max_wave(32);
                set_host_native_f16(true);
                set_host_doubles(true);
                set_host_barycentrics(true);
            }
            Profile::Alchemist => {
                set_host_intel(true);
                set_host_intel_xe_hpg(true);
                set_host_nvidia(false);
                set_host_amd(false);
                set_host_min_wave(8);
                set_host_max_wave(32);
                set_host_native_f16(true);
                set_host_doubles(false);
                set_host_barycentrics(false);
            }
            Profile::Nv => {
                set_host_intel(false);
                set_host_intel_xe_hpg(false);
                set_host_nvidia(true);
                set_host_amd(false);
                set_host_min_wave(32);
                set_host_max_wave(32);
                set_host_native_f16(true);
                set_host_doubles(true);
                set_host_barycentrics(true);
            }
            Profile::Amd => {
                set_host_intel(false);
                set_host_intel_xe_hpg(false);
                set_host_nvidia(false);
                set_host_amd(true);
                set_host_min_wave(32);
                set_host_max_wave(64);
                set_host_native_f16(true);
                set_host_doubles(true);
                set_host_barycentrics(true);
            }
            Profile::Wine => {
                set_host_intel(false);
                set_host_intel_xe_hpg(false);
                set_host_nvidia(false);
                set_host_amd(false);
                set_host_min_wave(32);
                set_host_max_wave(32);
                set_host_native_f16(false);
                set_host_doubles(true);
                set_host_barycentrics(true);
            }
        }
        set_view_heap_limit(AUDIT_VIEW_HEAP_LIMIT);
        set_view_title_limit(AUDIT_VIEW_TITLE_LIMIT);
    }
}

/// CLI options for `larp audit`.
pub struct AuditArgs {
    pub shaders_bin: Option<PathBuf>,
    pub profile: Profile,
    pub jobs: usize,
    pub top: usize,
    pub only: Vec<String>,
    pub card_times: Vec<PathBuf>,
    pub report: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub diff_manifest: Option<(PathBuf, PathBuf)>,
    pub expect_zero_diff: bool,
    pub repo: Option<PathBuf>,
}

/// Entry point for `larp audit`.
pub fn run(args: AuditArgs) -> Result<()> {
    if let Some((before, after)) = &args.diff_manifest {
        return run_diff_manifest(
            before,
            after,
            args.top,
            args.report.as_deref(),
            args.expect_zero_diff,
        );
    }

    let shaders_bin = args
        .shaders_bin
        .as_deref()
        .context("<shaders_bin> path is required unless --diff-manifest is used")?;

    let raw = fs::read(shaders_bin)
        .with_context(|| format!("reading shaders catalog {}", shaders_bin.display()))?;
    let parsed = parse_created_shaders(&raw)
        .with_context(|| format!("parsing VICPSHD1 catalog {}", shaders_bin.display()))?;

    let filters = normalize_prefixes(&args.only);
    let coverage = load_coverage_ledgers(&args.card_times)?;
    let by_hash = load_by_hash_reference(args.repo.as_deref());

    // Configure translator target once before spawning worker threads.
    args.profile.apply();

    let started = Instant::now();
    let total_records = parsed.total_records;
    let truncated_bytes = parsed.truncated_bytes;
    let unique_containers = parsed.records;
    let unique_count = unique_containers.len();

    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<ShaderAudit>> = Mutex::new(Vec::with_capacity(unique_count));
    let worker_count = args.jobs.max(1).min(unique_count.max(1));

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let mut local = Vec::new();
                while let Some(rec) = unique_containers.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Some(item) = audit_container(rec, &filters, &coverage, &by_hash) {
                        local.push(item);
                    }
                }
                let mut guard = results.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend(local);
            });
        }
    });

    let mut audits = results.into_inner().unwrap_or_else(|e| e.into_inner());
    audits.sort_by(|a, b| a.container_hash.cmp(&b.container_hash));
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;

    if let Some(manifest_path) = &args.manifest {
        write_manifest(manifest_path, &audits)?;
    }
    if let Some(report_path) = &args.report {
        write_audit_report(report_path, args.profile, &audits)?;
    }

    print_audit_summary(
        shaders_bin,
        args.profile,
        total_records,
        unique_count,
        truncated_bytes,
        elapsed_ms,
        args.top,
        &args.card_times,
        coverage.len(),
        &by_hash,
        &audits,
    );

    Ok(())
}

/// One complete record parsed from `created-shaders.bin`.
#[derive(Debug, Clone)]
pub(crate) struct ShaderRecord<'a> {
    pub container_hash: String,
    pub bytes: &'a [u8],
}

/// Output of parsing a `VICPSHD1` `created-shaders.bin` buffer.
#[derive(Debug)]
pub(crate) struct ParsedShaders<'a> {
    pub records: Vec<ShaderRecord<'a>>,
    pub total_records: usize,
    pub truncated_bytes: usize,
}

/// Parses `VICPSHD1` length-prefixed DXBC container records, recovering gracefully from a
/// truncated trailing record and deduplicating by 16-hex BLAKE3 container hash.
pub(crate) fn parse_created_shaders(bytes: &[u8]) -> Result<ParsedShaders<'_>> {
    if bytes.len() < SHADERS_TAG.len() || &bytes[..SHADERS_TAG.len()] != SHADERS_TAG {
        bail!(
            "invalid header: expected 8-byte VICPSHD1 tag (file len {} bytes)",
            bytes.len()
        );
    }
    let mut offset = SHADERS_TAG.len();
    let mut total_records = 0usize;
    let mut truncated_bytes = 0usize;
    let mut seen = HashSet::new();
    let mut records = Vec::new();

    while offset < bytes.len() {
        let Some(len_bytes) = bytes.get(offset..offset + 4) else {
            truncated_bytes = bytes.len() - offset;
            break;
        };
        let len = u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
            as usize;
        let payload_start = offset + 4;
        let Some(payload_end) = payload_start.checked_add(len) else {
            truncated_bytes = bytes.len() - offset;
            break;
        };
        let Some(payload) = bytes.get(payload_start..payload_end) else {
            truncated_bytes = bytes.len() - offset;
            break;
        };
        offset = payload_end;
        total_records += 1;
        let hash = blake3::hash(payload).to_hex()[..16].to_owned();
        if seen.insert(hash.clone()) {
            records.push(ShaderRecord {
                container_hash: hash,
                bytes: payload,
            });
        }
    }

    Ok(ParsedShaders {
        records,
        total_records,
        truncated_bytes,
    })
}

/// Read-only snapshot of `by_hash/whole.rs` and `by_hash/stripped_gone.rs` entries.
#[derive(Debug, Default)]
struct ByHashRef {
    whole: HashMap<String, String>,
    stripped_gone: HashSet<String>,
    loaded: bool,
}

fn load_by_hash_reference(repo: Option<&Path>) -> ByHashRef {
    let base = match repo {
        Some(dir) => dir.join("crates/larp-shader/src/emit/by_hash"),
        None => PathBuf::from("crates/larp-shader/src/emit/by_hash"),
    };
    let mut out = ByHashRef::default();
    if let Ok(text) = fs::read_to_string(base.join("whole.rs")) {
        out.loaded = true;
        parse_whole_rs(&text, &mut out.whole);
    }
    if let Ok(text) = fs::read_to_string(base.join("stripped_gone.rs")) {
        out.loaded = true;
        parse_stripped_gone_rs(&text, &mut out.stripped_gone);
    }
    out
}

fn parse_whole_rs(text: &str, out: &mut HashMap<String, String>) {
    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        let Some(pos) = line.find("0x") else {
            continue;
        };
        let rest = &line[pos + 2..];
        let hex: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '_')
            .filter(|c| *c != '_')
            .collect();
        if hex.len() != 16 {
            continue;
        }
        let rule = line
            .find("Rule::")
            .map(|rpos| {
                line[rpos + 6..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Whole".to_owned());
        out.insert(hex.to_ascii_lowercase(), rule);
    }
}

fn parse_stripped_gone_rs(text: &str, out: &mut HashSet<String>) {
    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        let Some(pos) = line.find("0x") else {
            continue;
        };
        let rest = &line[pos + 2..];
        let hex: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '_')
            .filter(|c| *c != '_')
            .collect();
        if hex.len() == 16 {
            out.insert(hex.to_ascii_lowercase());
        }
    }
}

/// Max observed GPU time and zone name for a shader hash from `LARP_CARD_TIMES=1` logs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CoverageEntry {
    pub max_ms: f64,
    pub zone: String,
    pub shader_name: Option<String>,
}

/// Coverage ledger mapping lowercase shader hash (16-hex or prefix) -> [`CoverageEntry`].
#[derive(Debug, Default)]
pub(crate) struct CoverageLedger {
    entries: HashMap<String, CoverageEntry>,
}

impl CoverageLedger {
    pub(crate) fn record(&mut self, hash: &str, ms: f64, zone: &str, shader_name: Option<&str>) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        let key = hash.to_ascii_lowercase();
        let is_specific_zone = !matches!(zone, "heaviest" | "draws" | "heaviest (compute queue)");
        match self.entries.get_mut(&key) {
            Some(entry) => {
                let current_generic = matches!(
                    entry.zone.as_str(),
                    "heaviest" | "draws" | "heaviest (compute queue)"
                );
                if ms > entry.max_ms {
                    entry.max_ms = ms;
                    if is_specific_zone || current_generic {
                        entry.zone = zone.to_owned();
                    }
                } else if is_specific_zone && current_generic {
                    entry.zone = zone.to_owned();
                }
                if entry.shader_name.is_none() {
                    entry.shader_name = shader_name.map(str::to_owned);
                }
            }
            None => {
                self.entries.insert(
                    key,
                    CoverageEntry {
                        max_ms: ms,
                        zone: zone.to_owned(),
                        shader_name: shader_name.map(str::to_owned),
                    },
                );
            }
        }
    }

    pub(crate) fn lookup(&self, container_hash: &str) -> Option<&CoverageEntry> {
        let lower = container_hash.to_ascii_lowercase();
        if let Some(exact) = self.entries.get(&lower) {
            return Some(exact);
        }
        // Fallback prefix match (e.g. if a log only contained an 8-hex hash prefix).
        self.entries
            .iter()
            .filter(|(k, _)| lower.starts_with(k.as_str()) || k.starts_with(lower.as_str()))
            .max_by(|a, b| a.1.max_ms.total_cmp(&b.1.max_ms))
            .map(|(_, v)| v)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Decodes raw file bytes as UTF-16 LE BOM, UTF-16 BE BOM, UTF-8 BOM, or plain UTF-8.
pub(crate) fn decode_log_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&bytes[3..]).into_owned()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn load_coverage_ledgers(paths: &[PathBuf]) -> Result<CoverageLedger> {
    let mut ledger = CoverageLedger::default();
    for path in paths {
        let bytes = fs::read(path)
            .with_context(|| format!("reading card-times log {}", path.display()))?;
        let text = decode_log_bytes(&bytes);
        parse_card_times_text(&text, &mut ledger);
    }
    Ok(ledger)
}

/// Parses `LARP_CARD_TIMES=1` lines from decoded log text into `ledger`.
pub(crate) fn parse_card_times_text(text: &str, ledger: &mut CoverageLedger) {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if !line.contains("LARP_CARD_TIMES") {
            continue;
        }
        // 1. Per-phase top work lines:
        // "... the card's top work inside each render phase (LARP_CARD_TIMES), ... as ms a frame: <phase> [<item>, ...]"
        if let Some(pos) = line.find("top work inside each render phase (LARP_CARD_TIMES)") {
            let tail = &line[pos..];
            if let Some(after_colon) = tail.find("as ms a frame: ") {
                let body = tail[after_colon + "as ms a frame: ".len()..].trim();
                if let Some(open) = body.find(" [")
                    && body.ends_with(']')
                {
                    let zone = body[..open].trim();
                    let inner = &body[open + 2..body.len() - 1];
                    for item in inner.split(", ") {
                        parse_simple_timed_item(item, zone, ledger);
                    }
                }
            }
            continue;
        }

        // 2. Main "time by what ran (LARP_CARD_TIMES)" line:
        if let Some(pos) = line.find("time by what ran (LARP_CARD_TIMES)") {
            let tail = &line[pos..];
            if let Some(hpos) = tail.find("the longest stretch in ms): ") {
                let after_heaviest = &tail[hpos + "the longest stretch in ms): ".len()..];
                let (heaviest_part, draws_tail) =
                    match after_heaviest.find("; the draws of all pipelines") {
                        Some(dpos) => (&after_heaviest[..dpos], Some(&after_heaviest[dpos..])),
                        None => (after_heaviest, None),
                    };
                for item in heaviest_part.split("; ") {
                    parse_heaviest_item(item, ledger);
                }
                if let Some(draws_tail) = draws_tail
                    && let Some(dstart) = draws_tail.find("as ms a frame: ")
                {
                    let draws_part = &draws_tail[dstart + "as ms a frame: ".len()..];
                    for item in draws_part.split("; ") {
                        parse_simple_timed_item(item, "draws", ledger);
                    }
                }
            }
        }
    }
}

/// Parses `<label> <ms> (<stretches>, <longest>)` from the heaviest list.
fn parse_heaviest_item(item: &str, ledger: &mut CoverageLedger) {
    let trimmed = item.trim();
    // Strip trailing ` (<stretches>, <longest>)` tuple.
    let Some(paren) = trimmed.rfind(" (") else {
        return;
    };
    if !trimmed.ends_with(')') {
        return;
    }
    let before_paren = trimmed[..paren].trim();
    let Some((label, ms_str)) = before_paren.rsplit_once(' ') else {
        return;
    };
    let Ok(ms) = ms_str.parse::<f64>() else {
        return;
    };
    let zone = if label.ends_with("(compute queue)") {
        "heaviest (compute queue)"
    } else {
        "heaviest"
    };
    for (hash, name) in extract_shader_hashes(label) {
        ledger.record(&hash, ms, zone, name.as_deref());
    }
}

/// Parses `<label> <ms>` from per-phase top work or the last-stage draws list.
fn parse_simple_timed_item(item: &str, zone: &str, ledger: &mut CoverageLedger) {
    let trimmed = item.trim();
    let Some((label, ms_str)) = trimmed.rsplit_once(' ') else {
        return;
    };
    let Ok(ms) = ms_str.parse::<f64>() else {
        return;
    };
    for (hash, name) in extract_shader_hashes(label) {
        ledger.record(&hash, ms, zone, name.as_deref());
    }
}

/// Extracts `(hash, optional_shader_name)` pairs from a `cardzones` mark label.
///
/// Recognizes formats emitted by `cardzones::pipeline` / `cardzones::program`:
/// - `compute 512416d9aabbccdd`
/// - `CS_Foo [compute 512416d9aabbccdd]`
/// - `draws: vertex 1111222233334444 + pixel 5555666677778888`
/// - `draws: MS_Bar [mesh 1111222233334444] + PS_Baz [pixel 5555666677778888]`
fn extract_shader_hashes(label: &str) -> Vec<(String, Option<String>)> {
    const STAGES: [&str; 8] = [
        "compute",
        "pixel",
        "vertex",
        "mesh",
        "amplification",
        "geometry",
        "domain",
        "hull",
    ];
    let body = label.strip_prefix("draws: ").unwrap_or(label);
    let body = body.strip_suffix(" (compute queue)").unwrap_or(body);
    let mut out = Vec::new();
    for segment in body.split(" + ") {
        let seg = segment.trim();
        // Named format: `NAME [stage hash]`
        if let Some(open) = seg.find('[')
            && let Some(close) = seg[open + 1..].find(']')
        {
            let name = seg[..open].trim();
            let inside = seg[open + 1..open + 1 + close].trim();
            let mut parts = inside.split_whitespace();
            if let (Some(stage), Some(hash)) = (parts.next(), parts.next())
                && STAGES.contains(&stage)
                && is_hex_hash(hash)
            {
                let shader_name = (!name.is_empty()).then(|| name.to_owned());
                out.push((hash.to_ascii_lowercase(), shader_name));
                continue;
            }
        }
        // Unnamed format: `stage hash`
        let mut parts = seg.split_whitespace();
        if let (Some(stage), Some(hash)) = (parts.next(), parts.next())
            && STAGES.contains(&stage)
            && is_hex_hash(hash)
        {
            out.push((hash.to_ascii_lowercase(), None));
        }
    }
    out
}

fn is_hex_hash(s: &str) -> bool {
    (8..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn normalize_prefixes(raw: &[String]) -> Vec<String> {
    raw.iter()
        .map(|s| {
            let trimmed = s.trim();
            let stripped = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .or_else(|| trimmed.strip_prefix('#'))
                .unwrap_or(trimmed);
            stripped.to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn matches_any_prefix(filters: &[String], candidate: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    let lower = candidate.to_ascii_lowercase();
    filters.iter().any(|p| lower.starts_with(p))
}

/// Bucket 1 Wave32 correctness risk severity tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WaveRiskTier {
    None,
    Probable,
    Definite,
}

impl WaveRiskTier {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WaveRiskTier::None => "NONE",
            WaveRiskTier::Probable => "PROBABLE",
            WaveRiskTier::Definite => "DEFINITE",
        }
    }
}

/// Static GFX10 ISA metrics extracted from a decoded instruction stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IsaMetrics {
    pub inst_count: u32,
    pub max_vgpr_seen: u16,
    // Bucket 1 — Wave32 correctness signals
    pub w1_readlane_hi: u32,
    pub readlane_any: u32,
    pub mask64_ops: u32,
    pub w1b_readlane_mask: bool,
    pub mbcnt_lo: u32,
    pub mbcnt_hi: u32,
    pub bcnt64: u32,
    pub w2_bcnt64_mbcnt: bool,
    pub w3_cross_half_ds_dpp: u32,
    pub ds_write_count: u32,
    pub ds_read_count: u32,
    pub s_barrier_count: u32,
    pub w4_wave_sync_lds: bool,
    // Bucket 2 — Xe2 perf cliff signals
    pub mul_legacy_total: u32,
    pub mul_legacy_const: u32,
    pub buf_global_scalar_loads: u32,
    pub buf_global_loads: u32,
    pub smem_loads: u32,
    pub s_getpc_count: u32,
    pub ds_count: u32,
    pub backward_branches: u32,
    pub cvt_f16_f32_count: u32,
}

impl IsaMetrics {
    pub(crate) fn wave_risk_tier(&self) -> WaveRiskTier {
        if self.w1_readlane_hi > 0 {
            WaveRiskTier::Definite
        } else if self.w1b_readlane_mask
            || self.w2_bcnt64_mbcnt
            || self.w3_cross_half_ds_dpp > 0
            || self.w4_wave_sync_lds
        {
            WaveRiskTier::Probable
        } else {
            WaveRiskTier::None
        }
    }

    pub(crate) fn bucket1_flags(&self) -> String {
        let mut flags = Vec::new();
        if self.w1_readlane_hi > 0 {
            flags.push(format!("W1_readlane_hi({})", self.w1_readlane_hi));
        }
        if self.w1b_readlane_mask {
            flags.push(format!(
                "W1b_readlane_mask(rl={},m64={})",
                self.readlane_any, self.mask64_ops
            ));
        }
        if self.w2_bcnt64_mbcnt {
            flags.push(format!(
                "W2_bcnt64_mbcnt(lo={},hi={},b64={})",
                self.mbcnt_lo, self.mbcnt_hi, self.bcnt64
            ));
        }
        if self.w3_cross_half_ds_dpp > 0 {
            flags.push(format!("W3_cross_half({})", self.w3_cross_half_ds_dpp));
        }
        if self.w4_wave_sync_lds {
            flags.push(format!(
                "W4_wave_sync_lds(r={},w={})",
                self.ds_read_count, self.ds_write_count
            ));
        }
        if flags.is_empty() {
            "-".to_owned()
        } else {
            flags.join(",")
        }
    }

    pub(crate) fn bucket1_score(&self) -> u64 {
        let mut s = 0u64;
        if self.w1_readlane_hi > 0 {
            s += 1000 + u64::from(self.w1_readlane_hi.min(50)) * 10;
        }
        if self.w4_wave_sync_lds {
            s += 400;
        }
        if self.w1b_readlane_mask {
            s += 250;
        }
        if self.w3_cross_half_ds_dpp > 0 {
            s += 200 + u64::from(self.w3_cross_half_ds_dpp.min(50)) * 5;
        }
        if self.w2_bcnt64_mbcnt {
            s += 100 + u64::from(self.bcnt64.min(50)) * 4;
        }
        s
    }

    pub(crate) fn has_wave32_forcing_ops(&self) -> bool {
        self.w1_readlane_hi > 0
            || self.w1b_readlane_mask
            || self.w2_bcnt64_mbcnt
            || self.w3_cross_half_ds_dpp > 0
            || self.w4_wave_sync_lds
    }
}

/// Analyzes a decoded GFX10 instruction slice for Buckets 1, 2, and 3 metrics.
pub(crate) fn analyze_instructions(
    stage: HwStage,
    wave64: bool,
    total_threads: u32,
    insts: &[Instruction],
) -> IsaMetrics {
    let mut m = IsaMetrics {
        inst_count: insts.len() as u32,
        ..IsaMetrics::default()
    };

    for inst in insts {
        let name = inst.name().unwrap_or("");
        let fields = inst.fields(wave64);

        // Track maximum VGPR index referenced in any operand.
        update_max_vgpr(&fields, &mut m.max_vgpr_seen);

        // Bucket 1: W1 / W1b / W2 / W3 / W4
        match name {
            "v_readlane_b32" | "v_writelane_b32" => {
                m.readlane_any += 1;
                if let Fields::Valu(v) = &fields
                    && let Some(lane_op) = v.src.get(1)
                    && operand_literal_u32(*lane_op).is_some_and(|lane| lane >= 32)
                {
                    m.w1_readlane_hi += 1;
                }
            }
            "s_bcnt1_i32_b64" => {
                m.bcnt64 += 1;
                m.mask64_ops += 1;
            }
            n if (n.starts_with("s_ff1_") || n.starts_with("s_flbit_"))
                && (n.ends_with("_b64") || n.ends_with("_i64")) =>
            {
                m.mask64_ops += 1;
            }
            "v_mbcnt_lo_u32_b32" => m.mbcnt_lo += 1,
            "v_mbcnt_hi_u32_b32" => m.mbcnt_hi += 1,
            "ds_bpermute_b32" | "ds_permute_b32" => {
                m.w3_cross_half_ds_dpp += 1;
            }
            "ds_swizzle_b32" => {
                if let Fields::Ds {
                    offset0, offset1, ..
                } = &fields
                {
                    let offset = u16::from(*offset0) | (u16::from(*offset1) << 8);
                    if is_cross_half_or_broadcast_swizzle(offset) {
                        m.w3_cross_half_ds_dpp += 1;
                    }
                }
            }
            "s_barrier" => m.s_barrier_count += 1,
            "s_getpc_b64" => m.s_getpc_count += 1,
            "v_mul_legacy_f32" => {
                m.mul_legacy_total += 1;
                if let Fields::Valu(v) = &fields
                    && v.src
                        .iter()
                        .any(|op| matches!(op, Operand::Const(_) | Operand::Literal(_)))
                {
                    m.mul_legacy_const += 1;
                }
            }
            _ => {}
        }

        // DPP wave_* / row_bcast cross-half / cross-row checks
        if let Fields::Valu(v) = &fields
            && let Some(Dpp::Row { ctrl, .. }) = v.dpp
            && is_cross_half_dpp_ctrl(ctrl)
        {
            m.w3_cross_half_ds_dpp += 1;
        }

        // DS read/write & total DS instruction counts
        if inst.encoding == Encoding::Ds {
            m.ds_count += 1;
            if name.starts_with("ds_write") {
                m.ds_write_count += 1;
            } else if name.starts_with("ds_read") {
                m.ds_read_count += 1;
            }
        }

        // Buffer / Global / SMEM loads
        if inst.encoding == Encoding::Smem
            && (name.starts_with("s_load_") || name.starts_with("s_buffer_load_"))
        {
            m.smem_loads += 1;
        } else if name.starts_with("buffer_load_")
            || name.starts_with("global_load_")
            || name.starts_with("tbuffer_load_")
        {
            m.buf_global_loads += 1;
            if is_scalar_width_load(name) {
                m.buf_global_scalar_loads += 1;
            }
        }

        // Backward branch (loop indicator)
        if inst.encoding == Encoding::Sopp
            && (name == "s_branch" || name.starts_with("s_cbranch_"))
            && let Some(&w0) = inst.words.first()
        {
            let next = inst.offset + 4 * inst.words.len();
            let delta = 4 * i64::from(w0 as u16 as i16);
            if next as i64 + delta <= inst.offset as i64 {
                m.backward_branches += 1;
            }
        }

        // F16/F32 conversion ops
        if (name.starts_with("v_cvt_") && (name.contains("f16") || name.contains("f32")))
            || name == "v_pack_b32_f16"
        {
            m.cvt_f16_f32_count += 1;
        }
    }

    m.w1b_readlane_mask = m.readlane_any > 0 && m.mask64_ops > 0;
    m.w2_bcnt64_mbcnt = (m.mbcnt_lo > 0 && m.mbcnt_hi > 0) || m.bcnt64 > 0;
    m.w4_wave_sync_lds = stage == HwStage::Cs
        && total_threads > 32
        && m.ds_write_count > 0
        && m.ds_read_count > 0
        && m.s_barrier_count == 0;

    m
}

/// Extracts an integer literal value from a GFX10 inline constant (`128..=192` -> `0..=64`)
/// or 32-bit literal operand.
fn operand_literal_u32(op: Operand) -> Option<u32> {
    match op {
        Operand::Const(code) if (128..=192).contains(&code) => Some(u32::from(code - 128)),
        Operand::Literal(val) => Some(val),
        _ => None,
    }
}

/// Returns true if a `ds_swizzle_b32` 16-bit offset encodes a non-quad broadcast or wide
/// cross-row/cross-half XOR (`and_mask == 0` broadcast or `xor_mask >= 0x10` 16-lane swap).
fn is_cross_half_or_broadcast_swizzle(offset: u16) -> bool {
    // Bit 15 = 1 is quad permute mode (strictly intra-quad, 4 lanes).
    if offset & 0x8000 != 0 {
        return false;
    }
    let and_mask = offset & 0x1F;
    let or_mask = (offset >> 5) & 0x1F;
    let xor_mask = (offset >> 10) & 0x1F;
    // `and_mask == 0`: broadcasts a single lane across the wave (wave64 vs wave32 diverges).
    // `xor_mask >= 0x10`: crosses 16-lane row halves; `(or_mask & 0x10) != 0 && (and_mask & 0x10) == 0`: high-half select.
    and_mask == 0 || xor_mask >= 0x10 || ((or_mask & 0x10) != 0 && (and_mask & 0x10) == 0)
}

/// Returns true for DPP16 controls that cross wave halves or rows (`wave_shl/rol/shr/ror`,
/// `row_bcast:15`, `row_bcast:31`).
fn is_cross_half_dpp_ctrl(ctrl: u16) -> bool {
    matches!(ctrl, 0x130 | 0x134 | 0x138 | 0x13C | 0x142 | 0x143)
}

/// Returns true for single-dword / single-component buffer/global loads (potential scalar load
/// coalescing targets on Xe2).
fn is_scalar_width_load(name: &str) -> bool {
    !(name.ends_with("x2")
        || name.ends_with("x3")
        || name.ends_with("x4")
        || name.ends_with("_xy")
        || name.ends_with("_xyz")
        || name.ends_with("_xyzw"))
}

fn update_max_vgpr(fields: &Fields, max_vgpr: &mut u16) {
    let mut visit = |op: Operand| {
        if let Operand::Vector { reg, dwords } = op {
            let end = u16::from(reg) + u16::from(dwords.max(1));
            if end > *max_vgpr {
                *max_vgpr = end;
            }
        }
    };
    match fields {
        Fields::Sop { .. } | Fields::Sopp { .. } | Fields::Smem { .. } => {}
        Fields::Valu(v) => {
            if let Some(d) = v.dst {
                visit(d);
            }
            if let Some(c) = v.carry {
                visit(c);
            }
            for &s in &v.src {
                visit(s);
            }
        }
        Fields::Vintrp { dst, src, .. } => {
            visit(*dst);
            visit(*src);
        }
        Fields::Ds {
            dst, addr, data, ..
        } => {
            if let Some(d) = dst {
                visit(*d);
            }
            if let Some(a) = addr {
                visit(*a);
            }
            for &d in data {
                visit(d);
            }
        }
        Fields::Buffer { data, addr, .. } => {
            if let Some(d) = data {
                visit(*d);
            }
            visit(*addr);
        }
        Fields::Image { data, addr, .. } => {
            visit(*data);
            for &a in addr {
                visit(a);
            }
        }
        Fields::Flat {
            dst, addr, data, ..
        } => {
            if let Some(d) = dst {
                visit(*d);
            }
            if let Some(a) = addr {
                visit(*a);
            }
            if let Some(d) = data {
                visit(*d);
            }
        }
        Fields::Exp { src, .. } => {
            for s in src.iter().flatten() {
                visit(*s);
            }
        }
    }
}

/// Complete audit result for one shader container.
#[derive(Debug, Clone)]
pub(crate) struct ShaderAudit {
    pub container_hash: String,
    pub code_key: String,
    pub stage: String,
    pub hw_stage: Option<HwStage>,
    pub wave64: bool,
    pub threads: [u32; 3],
    pub total_threads: u32,
    pub declared_vgprs: u16,
    pub eff_vgprs: u16,
    pub isa: IsaMetrics,
    pub whole_rule: Option<String>,
    pub in_stripped_gone: bool,
    pub translate_ok: bool,
    pub translate_status: String,
    pub dxil_bytes: usize,
    pub dxil_hash: String,
    pub translate_us: u64,
    pub lds_meetings: [u32; 2],
    pub bucket1_tier: WaveRiskTier,
    pub bucket1_score: u64,
    pub bucket2_score: u64,
    pub bucket3_score: u64,
    pub seen_ms: Option<f64>,
    pub seen_zone: Option<String>,
    pub seen_name: Option<String>,
}

fn stage_label(stage: HwStage) -> &'static str {
    match stage {
        HwStage::Ls => "ls",
        HwStage::Hs => "hs",
        HwStage::Es => "es",
        HwStage::Gs => "gs",
        HwStage::Vs => "vs",
        HwStage::Ps => "ps",
        HwStage::Ms => "ms",
        HwStage::Cs => "cs",
    }
}

fn primary_native_program(container: &Container) -> Result<NativeProgram, String> {
    let dxil = container
        .part(FourCC::DXIL)
        .ok_or_else(|| "no DXIL part".to_owned())?;
    let programs = native_programs(dxil.data).map_err(|e| e.to_string())?;
    programs
        .iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms))
        .or_else(|| programs.first())
        .cloned()
        .ok_or_else(|| "no native program".to_owned())
}

fn program_threads(native: &NativeProgram) -> ([u32; 3], u32) {
    match &native.io {
        larp_shader::native::StageIo::Cs(cs) => {
            let t = cs.threads;
            let total = t[0].saturating_mul(t[1]).saturating_mul(t[2]);
            (t, total)
        }
        larp_shader::native::StageIo::Ms(ms) => ([ms.threads, 1, 1], ms.threads),
        _ => ([0, 0, 0], 0),
    }
}

fn compute_bucket2_score(isa: &IsaMetrics, dxil_bytes: usize, lds_meetings_made: u32) -> u64 {
    let dxil_kb = (dxil_bytes as u64) / 1024;
    dxil_kb * 4
        + u64::from(isa.inst_count) / 10
        + u64::from(isa.backward_branches) * 35
        + u64::from(isa.mul_legacy_total) * 6
        + u64::from(isa.mul_legacy_const) * 4
        + u64::from(isa.buf_global_scalar_loads) * 5
        + u64::from(isa.s_getpc_count) * 60
        + u64::from(isa.ds_count) * 3
        + u64::from(isa.s_barrier_count) * 40
        + u64::from(lds_meetings_made) * 25
        + u64::from(isa.cvt_f16_f32_count) * 2
}

fn compute_bucket3_score(
    stage: Option<HwStage>,
    eff_vgprs: u16,
    wave64: bool,
    isa: &IsaMetrics,
    dxil_bytes: usize,
    lds_meetings_made: u32,
) -> u64 {
    if stage != Some(HwStage::Cs) || eff_vgprs < 48 {
        return 0;
    }
    let mut score = u64::from(eff_vgprs - 47) * 12;
    if eff_vgprs >= 64 {
        score += 200;
    }
    if eff_vgprs >= 96 {
        score += 300;
    }
    if eff_vgprs >= 128 {
        score += 400;
    }
    let wave32_forcing = isa.has_wave32_forcing_ops() || lds_meetings_made > 0 || !wave64;
    if wave32_forcing {
        score += 250;
    }
    score += u64::from(isa.backward_branches) * 40;
    score += u64::from(isa.inst_count) / 10;
    score += (dxil_bytes as u64) / 2048;
    score
}

fn sanitize_tsv(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            other => other,
        })
        .collect()
}

fn audit_container(
    rec: &ShaderRecord<'_>,
    filters: &[String],
    coverage: &CoverageLedger,
    by_hash: &ByHashRef,
) -> Option<ShaderAudit> {
    let hash_matched = matches_any_prefix(filters, &rec.container_hash);

    // Parse container and primary native program.
    let container = Container::parse(rec.bytes);
    let native = container.as_ref().ok().and_then(|c| primary_native_program(c).ok());

    let code_key = native
        .as_ref()
        .map(|n| format!("{:016x}", larp_shader::emit::code_key(&n.code)))
        .unwrap_or_else(|| "-".to_owned());

    if !hash_matched && !matches_any_prefix(filters, &code_key) {
        return None;
    }

    let (hw_stage, stage, wave64, threads, total_threads, declared_vgprs, isa) = match &native {
        Some(n) => {
            let (threads, total_threads) = program_threads(n);
            let isa = match gfx10::decode(&n.code) {
                Ok(insts) => analyze_instructions(n.stage, n.wave64, total_threads, &insts),
                Err(_) => IsaMetrics::default(),
            };
            (
                Some(n.stage),
                stage_label(n.stage).to_owned(),
                n.wave64,
                threads,
                total_threads,
                n.vgprs,
                isa,
            )
        }
        None => (
            None,
            "unknown".to_owned(),
            false,
            [0, 0, 0],
            0,
            0,
            IsaMetrics::default(),
        ),
    };

    let eff_vgprs = declared_vgprs.max(isa.max_vgpr_seen);

    let t0 = Instant::now();
    let translated = larp_shader::emit::translate(rec.bytes);
    let translate_us = t0.elapsed().as_micros() as u64;

    let (translate_ok, translate_status, dxil_bytes, dxil_hash, lds_meetings) = match translated {
        Ok(shader) => {
            let digest = blake3::hash(&shader.dxil).to_hex().to_string();
            (true, "ok".to_owned(), shader.dxil.len(), digest, shader.lds_meetings)
        }
        Err(err) => (
            false,
            format!("err:{}", sanitize_tsv(&err.to_string())),
            0,
            "-".to_owned(),
            [0, 0],
        ),
    };

    let whole_rule = by_hash.whole.get(&rec.container_hash).cloned();
    let in_stripped_gone = by_hash.stripped_gone.contains(&rec.container_hash);

    let bucket1_tier = isa.wave_risk_tier();
    let bucket1_score = isa.bucket1_score();
    let bucket2_score = compute_bucket2_score(&isa, dxil_bytes, lds_meetings[0]);
    let bucket3_score = compute_bucket3_score(
        hw_stage,
        eff_vgprs,
        wave64,
        &isa,
        dxil_bytes,
        lds_meetings[0],
    );

    let cov = coverage.lookup(&rec.container_hash);
    let seen_ms = cov.map(|c| c.max_ms);
    let seen_zone = cov.map(|c| c.zone.clone());
    let seen_name = cov.and_then(|c| c.shader_name.clone());

    Some(ShaderAudit {
        container_hash: rec.container_hash.clone(),
        code_key,
        stage,
        hw_stage,
        wave64,
        threads,
        total_threads,
        declared_vgprs,
        eff_vgprs,
        isa,
        whole_rule,
        in_stripped_gone,
        translate_ok,
        translate_status,
        dxil_bytes,
        dxil_hash,
        translate_us,
        lds_meetings,
        bucket1_tier,
        bucket1_score,
        bucket2_score,
        bucket3_score,
        seen_ms,
        seen_zone,
        seen_name,
    })
}

fn format_rule_tag(a: &ShaderAudit) -> String {
    match (&a.whole_rule, a.in_stripped_gone) {
        (Some(rule), true) => format!("whole:{rule}+sg"),
        (Some(rule), false) => format!("whole:{rule}"),
        (None, true) => "stripped_gone".to_owned(),
        (None, false) => "-".to_owned(),
    }
}

fn format_seen_tag(a: &ShaderAudit) -> String {
    match (a.seen_ms, a.seen_zone.as_deref(), a.seen_name.as_deref()) {
        (Some(ms), Some(zone), Some(name)) => format!("{ms:.3}ms [{zone}] {name}"),
        (Some(ms), Some(zone), None) => format!("{ms:.3}ms [{zone}]"),
        (Some(ms), None, Some(name)) => format!("{ms:.3}ms {name}"),
        (Some(ms), None, None) => format!("{ms:.3}ms"),
        (None, _, _) => "UNSEEN".to_owned(),
    }
}

fn format_threads(a: &ShaderAudit) -> String {
    if a.total_threads == 0 {
        "-".to_owned()
    } else if a.hw_stage == Some(HwStage::Cs) {
        format!("{}x{}x{}({})", a.threads[0], a.threads[1], a.threads[2], a.total_threads)
    } else {
        a.total_threads.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn print_audit_summary(
    shaders_bin: &Path,
    profile: Profile,
    total_records: usize,
    unique_count: usize,
    truncated_bytes: usize,
    elapsed_ms: f64,
    top: usize,
    card_times: &[PathBuf],
    coverage_entries: usize,
    by_hash: &ByHashRef,
    audits: &[ShaderAudit],
) {
    let ok_count = audits.iter().filter(|a| a.translate_ok).count();
    let fail_count = audits.len() - ok_count;
    let b1_def = audits
        .iter()
        .filter(|a| a.bucket1_tier == WaveRiskTier::Definite)
        .count();
    let b1_prob = audits
        .iter()
        .filter(|a| a.bucket1_tier == WaveRiskTier::Probable)
        .count();
    let b1_uncovered = audits
        .iter()
        .filter(|a| a.bucket1_tier != WaveRiskTier::None && a.whole_rule.is_none())
        .count();
    let b3_flagged = audits.iter().filter(|a| a.bucket3_score > 0).count();
    let seen_count = audits.iter().filter(|a| a.seen_ms.is_some()).count();

    larp_core::out::println!("=== larp audit ({}) ===", profile.as_str());
    larp_core::out::println!("catalog       : {}", shaders_bin.display());
    larp_core::out::println!(
        "records       : {total_records} total, {unique_count} unique, {} audited ({truncated_bytes} trailing truncated bytes skipped)",
        audits.len()
    );
    larp_core::out::println!(
        "translation   : {ok_count} ok, {fail_count} failed ({elapsed_ms:.1} ms wall)"
    );
    larp_core::out::println!(
        "coverage      : {seen_count} seen in {} card-times log(s) ({} ledger entries), {} UNSEEN",
        card_times.len(),
        coverage_entries,
        audits.len().saturating_sub(seen_count)
    );
    larp_core::out::println!(
        "by_hash ref   : {} ({} whole, {} stripped_gone)",
        if by_hash.loaded { "loaded" } else { "not found (pass --repo DIR)" },
        by_hash.whole.len(),
        by_hash.stripped_gone.len()
    );
    larp_core::out::println!(
        "risk counts   : Bucket1 {b1_def} DEFINITE / {b1_prob} PROBABLE ({b1_uncovered} without whole.rs rule); Bucket3 {b3_flagged} CS spill candidates"
    );

    // Bucket 1: Wave32 Correctness Risk
    let mut b1: Vec<&ShaderAudit> = audits
        .iter()
        .filter(|a| a.bucket1_tier != WaveRiskTier::None)
        .collect();
    b1.sort_by(|a, b| {
        b.bucket1_tier
            .cmp(&a.bucket1_tier)
            .then_with(|| b.bucket1_score.cmp(&a.bucket1_score))
            .then_with(|| a.container_hash.cmp(&b.container_hash))
    });
    larp_core::out::println!("\n--- Bucket 1: Wave32 Correctness Risk (top {} of {}) ---", top.min(b1.len()), b1.len());
    larp_core::out::println!(
        "{:<16} {:<16} {:<4} {:<8} {:>5} {:<13} {:<18} {:<7} {:<8} {:<24} {}",
        "container", "code_key", "stg", "tier", "score", "threads", "rule", "lds_m", "xlat", "seen", "signals"
    );
    for a in b1.iter().take(top) {
        let lds_m = if a.lds_meetings[0] > 0 || a.lds_meetings[1] > 0 {
            format!("{}/{}", a.lds_meetings[0], a.lds_meetings[1])
        } else {
            "-".to_owned()
        };
        let xlat = if a.translate_ok { "ok" } else { "ERR" };
        larp_core::out::println!(
            "{:<16} {:<16} {:<4} {:<8} {:>5} {:<13} {:<18} {:<7} {:<8} {:<24} {}",
            a.container_hash,
            a.code_key,
            a.stage,
            a.bucket1_tier.as_str(),
            a.bucket1_score,
            format_threads(a),
            format_rule_tag(a),
            lds_m,
            xlat,
            format_seen_tag(a),
            a.isa.bucket1_flags()
        );
    }

    // Bucket 2: Xe2 Perf Cliff Score
    let mut b2: Vec<&ShaderAudit> = audits.iter().collect();
    b2.sort_by(|a, b| {
        b.bucket2_score
            .cmp(&a.bucket2_score)
            .then_with(|| b.dxil_bytes.cmp(&a.dxil_bytes))
            .then_with(|| a.container_hash.cmp(&b.container_hash))
    });
    larp_core::out::println!("\n--- Bucket 2: Xe2 Perf Cliff Score (top {} of {}) ---", top.min(b2.len()), b2.len());
    larp_core::out::println!(
        "{:<16} {:<16} {:<4} {:>7} {:>8} {:>6} {:>4} {:>5} {:>5} {:>4} {:>4} {:>4} {:>5} {:<24}",
        "container", "code_key", "stg", "score", "dxil_B", "inst", "loop", "mleg", "sload", "pc", "ds", "bar", "cvt", "seen"
    );
    for a in b2.iter().take(top) {
        larp_core::out::println!(
            "{:<16} {:<16} {:<4} {:>7} {:>8} {:>6} {:>4} {:>5} {:>5} {:>4} {:>4} {:>4} {:>5} {:<24}",
            a.container_hash,
            a.code_key,
            a.stage,
            a.bucket2_score,
            a.dxil_bytes,
            a.isa.inst_count,
            a.isa.backward_branches,
            format!("{}/{}", a.isa.mul_legacy_total, a.isa.mul_legacy_const),
            a.isa.buf_global_scalar_loads,
            a.isa.s_getpc_count,
            a.isa.ds_count,
            a.isa.s_barrier_count,
            a.isa.cvt_f16_f32_count,
            format_seen_tag(a)
        );
    }

    // Bucket 3: Alchemist SIMD32 Register-Spill Risk
    let mut b3: Vec<&ShaderAudit> = audits.iter().filter(|a| a.bucket3_score > 0).collect();
    b3.sort_by(|a, b| {
        b.bucket3_score
            .cmp(&a.bucket3_score)
            .then_with(|| b.eff_vgprs.cmp(&a.eff_vgprs))
            .then_with(|| a.container_hash.cmp(&b.container_hash))
    });
    larp_core::out::println!(
        "\n--- Bucket 3: Alchemist SIMD32 Register-Spill Risk (top {} of {}) ---",
        top.min(b3.len()),
        b3.len()
    );
    larp_core::out::println!(
        "{:<16} {:<16} {:>6} {:>9} {:>5} {:>6} {:>4} {:>8} {:<13} {:<24}",
        "container", "code_key", "score", "vgpr(d/s)", "w32f", "inst", "loop", "dxil_B", "threads", "seen"
    );
    for a in b3.iter().take(top) {
        let w32f = a.isa.has_wave32_forcing_ops() || a.lds_meetings[0] > 0 || !a.wave64;
        larp_core::out::println!(
            "{:<16} {:<16} {:>6} {:>9} {:>5} {:>6} {:>4} {:>8} {:<13} {:<24}",
            a.container_hash,
            a.code_key,
            a.bucket3_score,
            format!("{}/{}", a.declared_vgprs, a.isa.max_vgpr_seen),
            if w32f { "yes" } else { "no" },
            a.isa.inst_count,
            a.isa.backward_branches,
            a.dxil_bytes,
            format_threads(a),
            format_seen_tag(a)
        );
    }
}

/// Writes deterministic sorted manifest TSV:
/// `<container_hash>\t<code_key>\t<stage>\t<status>\t<dxil_bytes>\t<dxil_hash>`
pub(crate) fn write_manifest(path: &Path, audits: &[ShaderAudit]) -> Result<()> {
    let file = fs::File::create(path)
        .with_context(|| format!("creating manifest {}", path.display()))?;
    let mut w = BufWriter::new(file);
    writeln!(
        w,
        "container_hash\tcode_key\tstage\tstatus\tdxil_bytes\tdxil_hash"
    )?;
    for a in audits {
        writeln!(
            w,
            "{}\t{}\t{}\t{}\t{}\t{}",
            a.container_hash,
            a.code_key,
            a.stage,
            sanitize_tsv(&a.translate_status),
            a.dxil_bytes,
            a.dxil_hash
        )?;
    }
    w.flush()?;
    Ok(())
}

/// Writes full audit report as JSON (if `.json`) or TSV (otherwise).
fn write_audit_report(path: &Path, profile: Profile, audits: &[ShaderAudit]) -> Result<()> {
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let file = fs::File::create(path)
        .with_context(|| format!("creating audit report {}", path.display()))?;
    let mut w = BufWriter::new(file);
    if is_json {
        writeln!(w, "{{")?;
        writeln!(w, "  \"profile\": \"{}\",", json_escape(profile.as_str()))?;
        writeln!(w, "  \"total\": {},", audits.len())?;
        writeln!(w, "  \"shaders\": [")?;
        for (idx, a) in audits.iter().enumerate() {
            let comma = if idx + 1 < audits.len() { "," } else { "" };
            let seen_ms = match a.seen_ms {
                Some(ms) => format!("{ms:.4}"),
                None => "null".to_owned(),
            };
            let seen_zone = match &a.seen_zone {
                Some(z) => format!("\"{}\"", json_escape(z)),
                None => "null".to_owned(),
            };
            let whole_rule = match &a.whole_rule {
                Some(r) => format!("\"{}\"", json_escape(r)),
                None => "null".to_owned(),
            };
            writeln!(
                w,
                "    {{\"container_hash\":\"{}\",\"code_key\":\"{}\",\"stage\":\"{}\",\"wave64\":{},\"threads\":[{},{},{}],\"total_threads\":{},\"declared_vgprs\":{},\"max_vgpr_seen\":{},\"eff_vgprs\":{},\"inst_count\":{},\"mul_legacy_total\":{},\"mul_legacy_const\":{},\"buf_global_scalar_loads\":{},\"buf_global_loads\":{},\"smem_loads\":{},\"s_getpc_count\":{},\"ds_count\":{},\"ds_read_count\":{},\"ds_write_count\":{},\"s_barrier_count\":{},\"backward_branches\":{},\"cvt_f16_f32_count\":{},\"w1_readlane_hi\":{},\"w1b_readlane_mask\":{},\"w2_bcnt64_mbcnt\":{},\"w3_cross_half_ds_dpp\":{},\"w4_wave_sync_lds\":{},\"bucket1_tier\":\"{}\",\"bucket1_score\":{},\"bucket2_score\":{},\"bucket3_score\":{},\"whole_rule\":{},\"in_stripped_gone\":{},\"translate_ok\":{},\"status\":\"{}\",\"dxil_bytes\":{},\"dxil_hash\":\"{}\",\"translate_us\":{},\"lds_meetings\":[{},{}],\"seen_ms\":{},\"seen_zone\":{}}}{comma}",
                json_escape(&a.container_hash),
                json_escape(&a.code_key),
                json_escape(&a.stage),
                a.wave64,
                a.threads[0],
                a.threads[1],
                a.threads[2],
                a.total_threads,
                a.declared_vgprs,
                a.isa.max_vgpr_seen,
                a.eff_vgprs,
                a.isa.inst_count,
                a.isa.mul_legacy_total,
                a.isa.mul_legacy_const,
                a.isa.buf_global_scalar_loads,
                a.isa.buf_global_loads,
                a.isa.smem_loads,
                a.isa.s_getpc_count,
                a.isa.ds_count,
                a.isa.ds_read_count,
                a.isa.ds_write_count,
                a.isa.s_barrier_count,
                a.isa.backward_branches,
                a.isa.cvt_f16_f32_count,
                a.isa.w1_readlane_hi,
                a.isa.w1b_readlane_mask,
                a.isa.w2_bcnt64_mbcnt,
                a.isa.w3_cross_half_ds_dpp,
                a.isa.w4_wave_sync_lds,
                a.bucket1_tier.as_str(),
                a.bucket1_score,
                a.bucket2_score,
                a.bucket3_score,
                whole_rule,
                a.in_stripped_gone,
                a.translate_ok,
                json_escape(&a.translate_status),
                a.dxil_bytes,
                json_escape(&a.dxil_hash),
                a.translate_us,
                a.lds_meetings[0],
                a.lds_meetings[1],
                seen_ms,
                seen_zone
            )?;
        }
        writeln!(w, "  ]")?;
        writeln!(w, "}}")?;
    } else {
        writeln!(
            w,
            "container_hash\tcode_key\tstage\twave64\tthreads\tdeclared_vgprs\tmax_vgpr_seen\teff_vgprs\tinst_count\tmul_legacy_total\tmul_legacy_const\tbuf_global_scalar_loads\tsmem_loads\ts_getpc\tds_count\ts_barrier\tbackward_branches\tcvt_f16_f32\tbucket1_tier\tbucket1_score\tbucket1_signals\tbucket2_score\tbucket3_score\tby_hash_rule\tlds_meetings\tstatus\tdxil_bytes\tdxil_hash\ttranslate_us\tseen_ms\tseen_zone"
        )?;
        for a in audits {
            let seen_ms = a
                .seen_ms
                .map_or_else(|| "UNSEEN".to_owned(), |v| format!("{v:.3}"));
            let seen_zone = a.seen_zone.as_deref().unwrap_or("-");
            writeln!(
                w,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}/{}\t{}\t{}\t{}\t{}\t{}\t{}",
                a.container_hash,
                a.code_key,
                a.stage,
                a.wave64,
                format_threads(a),
                a.declared_vgprs,
                a.isa.max_vgpr_seen,
                a.eff_vgprs,
                a.isa.inst_count,
                a.isa.mul_legacy_total,
                a.isa.mul_legacy_const,
                a.isa.buf_global_scalar_loads,
                a.isa.smem_loads,
                a.isa.s_getpc_count,
                a.isa.ds_count,
                a.isa.s_barrier_count,
                a.isa.backward_branches,
                a.isa.cvt_f16_f32_count,
                a.bucket1_tier.as_str(),
                a.bucket1_score,
                a.isa.bucket1_flags(),
                a.bucket2_score,
                a.bucket3_score,
                format_rule_tag(a),
                a.lds_meetings[0],
                a.lds_meetings[1],
                sanitize_tsv(&a.translate_status),
                a.dxil_bytes,
                a.dxil_hash,
                a.translate_us,
                seen_ms,
                sanitize_tsv(seen_zone)
            )?;
        }
    }
    w.flush()?;
    Ok(())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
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
    out
}

/// One row of a Changed-Hash Manifest TSV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestRow {
    pub container_hash: String,
    pub code_key: String,
    pub stage: String,
    pub status: String,
    pub dxil_bytes: usize,
    pub dxil_hash: String,
}

impl ManifestRow {
    pub(crate) fn is_ok(&self) -> bool {
        self.status == "ok"
    }
}

/// Parses a manifest TSV file into a deterministic `BTreeMap` keyed by `container_hash`.
pub(crate) fn parse_manifest_tsv(text: &str) -> Result<BTreeMap<String, ManifestRow>> {
    let mut rows = BTreeMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() || line.starts_with('#') || line.starts_with("container_hash\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 6 {
            bail!(
                "manifest line {}: expected 6 tab-separated columns, got {}",
                idx + 1,
                cols.len()
            );
        }
        let dxil_bytes = cols[4].parse::<usize>().with_context(|| {
            format!("manifest line {}: invalid dxil_bytes '{}'", idx + 1, cols[4])
        })?;
        let row = ManifestRow {
            container_hash: cols[0].to_owned(),
            code_key: cols[1].to_owned(),
            stage: cols[2].to_owned(),
            status: cols[3].to_owned(),
            dxil_bytes,
            dxil_hash: cols[5].to_owned(),
        };
        rows.insert(row.container_hash.clone(), row);
    }
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiffKind {
    Changed,
    NewlyFailed,
    NewlyFixed,
    Added,
    Removed,
}

impl DiffKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            DiffKind::Changed => "changed",
            DiffKind::NewlyFailed => "newly_failed",
            DiffKind::NewlyFixed => "newly_fixed",
            DiffKind::Added => "added",
            DiffKind::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestDiffEntry {
    pub container_hash: String,
    pub kind: DiffKind,
    pub stage: String,
    pub before_bytes: Option<usize>,
    pub after_bytes: Option<usize>,
    pub before_status: Option<String>,
    pub after_status: Option<String>,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ManifestDiffSummary {
    pub total: usize,
    pub unchanged: usize,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub newly_failed: usize,
    pub newly_fixed: usize,
    pub diffs: Vec<ManifestDiffEntry>,
}

impl ManifestDiffSummary {
    pub(crate) fn has_any_diff(&self) -> bool {
        self.changed + self.added + self.removed > 0
    }
}

/// Computes the exact diff between two parsed manifests.
pub(crate) fn diff_manifests(
    before: &BTreeMap<String, ManifestRow>,
    after: &BTreeMap<String, ManifestRow>,
) -> ManifestDiffSummary {
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for k in before.keys() {
        keys.insert(k.as_str());
    }
    for k in after.keys() {
        keys.insert(k.as_str());
    }

    let mut summary = ManifestDiffSummary {
        total: keys.len(),
        ..ManifestDiffSummary::default()
    };

    for key in keys {
        match (before.get(key), after.get(key)) {
            (Some(b), Some(a)) => {
                if b == a {
                    summary.unchanged += 1;
                } else {
                    summary.changed += 1;
                    let kind = match (b.is_ok(), a.is_ok()) {
                        (true, false) => {
                            summary.newly_failed += 1;
                            DiffKind::NewlyFailed
                        }
                        (false, true) => {
                            summary.newly_fixed += 1;
                            DiffKind::NewlyFixed
                        }
                        _ => DiffKind::Changed,
                    };
                    summary.diffs.push(ManifestDiffEntry {
                        container_hash: key.to_owned(),
                        kind,
                        stage: a.stage.clone(),
                        before_bytes: Some(b.dxil_bytes),
                        after_bytes: Some(a.dxil_bytes),
                        before_status: Some(b.status.clone()),
                        after_status: Some(a.status.clone()),
                        before_hash: Some(b.dxil_hash.clone()),
                        after_hash: Some(a.dxil_hash.clone()),
                    });
                }
            }
            (None, Some(a)) => {
                summary.added += 1;
                summary.diffs.push(ManifestDiffEntry {
                    container_hash: key.to_owned(),
                    kind: DiffKind::Added,
                    stage: a.stage.clone(),
                    before_bytes: None,
                    after_bytes: Some(a.dxil_bytes),
                    before_status: None,
                    after_status: Some(a.status.clone()),
                    before_hash: None,
                    after_hash: Some(a.dxil_hash.clone()),
                });
            }
            (Some(b), None) => {
                summary.removed += 1;
                summary.diffs.push(ManifestDiffEntry {
                    container_hash: key.to_owned(),
                    kind: DiffKind::Removed,
                    stage: b.stage.clone(),
                    before_bytes: Some(b.dxil_bytes),
                    after_bytes: None,
                    before_status: Some(b.status.clone()),
                    after_status: None,
                    before_hash: Some(b.dxil_hash.clone()),
                    after_hash: None,
                });
            }
            (None, None) => {}
        }
    }

    summary
}

fn run_diff_manifest(
    before_path: &Path,
    after_path: &Path,
    top: usize,
    report_path: Option<&Path>,
    expect_zero_diff: bool,
) -> Result<()> {
    let before_text = fs::read_to_string(before_path)
        .with_context(|| format!("reading before manifest {}", before_path.display()))?;
    let after_text = fs::read_to_string(after_path)
        .with_context(|| format!("reading after manifest {}", after_path.display()))?;
    let before = parse_manifest_tsv(&before_text)?;
    let after = parse_manifest_tsv(&after_text)?;
    let diff = diff_manifests(&before, &after);

    larp_core::out::println!("=== larp audit --diff-manifest ===");
    larp_core::out::println!("before       : {}", before_path.display());
    larp_core::out::println!("after        : {}", after_path.display());
    larp_core::out::println!(
        "total={} unchanged={} changed={} added={} removed={} newly_failed={} newly_fixed={}",
        diff.total,
        diff.unchanged,
        diff.changed,
        diff.added,
        diff.removed,
        diff.newly_failed,
        diff.newly_fixed
    );

    if !diff.diffs.is_empty() {
        larp_core::out::println!(
            "\n--- Differences (showing {} of {}) ---",
            top.min(diff.diffs.len()),
            diff.diffs.len()
        );
        larp_core::out::println!(
            "{:<16} {:<12} {:<4} {:>9} -> {:<9} {}",
            "container", "kind", "stg", "before_B", "after_B", "status/hash"
        );
        for d in diff.diffs.iter().take(top) {
            let bb = d.before_bytes.map_or_else(|| "-".to_owned(), |v| v.to_string());
            let ab = d.after_bytes.map_or_else(|| "-".to_owned(), |v| v.to_string());
            let detail = match d.kind {
                DiffKind::Added => format!("+ {}", d.after_status.as_deref().unwrap_or("-")),
                DiffKind::Removed => format!("- {}", d.before_status.as_deref().unwrap_or("-")),
                DiffKind::NewlyFailed | DiffKind::NewlyFixed => format!(
                    "{} -> {}",
                    d.before_status.as_deref().unwrap_or("-"),
                    d.after_status.as_deref().unwrap_or("-")
                ),
                DiffKind::Changed => {
                    let bh = d
                        .before_hash
                        .as_deref()
                        .map(|h| &h[..h.len().min(12)])
                        .unwrap_or("-");
                    let ah = d
                        .after_hash
                        .as_deref()
                        .map(|h| &h[..h.len().min(12)])
                        .unwrap_or("-");
                    format!("{bh} -> {ah}")
                }
            };
            larp_core::out::println!(
                "{:<16} {:<12} {:<4} {:>9} -> {:<9} {}",
                d.container_hash,
                d.kind.as_str(),
                d.stage,
                bb,
                ab,
                detail
            );
        }
    }

    if let Some(report) = report_path {
        write_diff_report(report, &diff)?;
    }

    if expect_zero_diff && diff.has_any_diff() {
        bail!(
            "manifest diff gate failed (--expect-zero-diff): changed={} added={} removed={}",
            diff.changed,
            diff.added,
            diff.removed
        );
    }

    Ok(())
}

fn write_diff_report(path: &Path, diff: &ManifestDiffSummary) -> Result<()> {
    let is_json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let file = fs::File::create(path)
        .with_context(|| format!("creating diff report {}", path.display()))?;
    let mut w = BufWriter::new(file);
    if is_json {
        writeln!(w, "{{")?;
        writeln!(
            w,
            "  \"total\": {}, \"unchanged\": {}, \"changed\": {}, \"added\": {}, \"removed\": {}, \"newly_failed\": {}, \"newly_fixed\": {},",
            diff.total,
            diff.unchanged,
            diff.changed,
            diff.added,
            diff.removed,
            diff.newly_failed,
            diff.newly_fixed
        )?;
        writeln!(w, "  \"diffs\": [")?;
        for (i, d) in diff.diffs.iter().enumerate() {
            let comma = if i + 1 < diff.diffs.len() { "," } else { "" };
            let opt_usize = |v: Option<usize>| v.map_or_else(|| "null".to_owned(), |n| n.to_string());
            let opt_str = |v: &Option<String>| {
                v.as_ref()
                    .map_or_else(|| "null".to_owned(), |s| format!("\"{}\"", json_escape(s)))
            };
            writeln!(
                w,
                "    {{\"container_hash\":\"{}\",\"kind\":\"{}\",\"stage\":\"{}\",\"before_bytes\":{},\"after_bytes\":{},\"before_status\":{},\"after_status\":{},\"before_hash\":{},\"after_hash\":{}}}{comma}",
                json_escape(&d.container_hash),
                d.kind.as_str(),
                json_escape(&d.stage),
                opt_usize(d.before_bytes),
                opt_usize(d.after_bytes),
                opt_str(&d.before_status),
                opt_str(&d.after_status),
                opt_str(&d.before_hash),
                opt_str(&d.after_hash)
            )?;
        }
        writeln!(w, "  ]")?;
        writeln!(w, "}}")?;
    } else {
        writeln!(
            w,
            "container_hash\tkind\tstage\tbefore_bytes\tafter_bytes\tbefore_status\tafter_status\tbefore_hash\tafter_hash"
        )?;
        for d in &diff.diffs {
            writeln!(
                w,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                d.container_hash,
                d.kind.as_str(),
                d.stage,
                d.before_bytes.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                d.after_bytes.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                d.before_status.as_deref().unwrap_or("-"),
                d.after_status.as_deref().unwrap_or("-"),
                d.before_hash.as_deref().unwrap_or("-"),
                d.after_hash.as_deref().unwrap_or("-")
            )?;
        }
    }
    w.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "larp_audit_test_{}_{}_{}",
            std::process::id(),
            nanos,
            name
        ))
    }

    fn build_shaders_bin(payloads: &[&[u8]], trailing: &[u8]) -> Vec<u8> {
        let mut out = SHADERS_TAG.to_vec();
        for p in payloads {
            out.extend_from_slice(&(p.len() as u32).to_le_bytes());
            out.extend_from_slice(p);
        }
        out.extend_from_slice(trailing);
        out
    }

    #[test]
    fn created_shaders_parser_reads_valid_records_and_recovers_truncated_tail() {
        let c1 = b"DXBC_container_one";
        let c2 = b"DXBC_container_two_longer";
        // Truncated trailing record: claims 100 bytes, only 3 bytes follow.
        let mut tail = 100u32.to_le_bytes().to_vec();
        tail.extend_from_slice(&[0xAA, 0xBB, 0xCC]);

        let raw = build_shaders_bin(&[c1, c2, c1], &tail);
        let parsed = parse_created_shaders(&raw).expect("valid VICPSHD1 with truncated tail");

        assert_eq!(parsed.total_records, 3);
        assert_eq!(parsed.records.len(), 2, "duplicate container should be deduplicated");
        assert_eq!(parsed.truncated_bytes, 7);
        assert_eq!(parsed.records[0].bytes, c1);
        assert_eq!(
            parsed.records[0].container_hash,
            blake3::hash(c1).to_hex()[..16]
        );
        assert_eq!(parsed.records[1].bytes, c2);

        // Bad magic tag must error cleanly.
        assert!(parse_created_shaders(b"BADTAG01\x01\x00\x00\x00\xFF").is_err());
    }

    #[test]
    fn card_times_parser_handles_utf16_le_bom_and_utf8() {
        let log = concat!(
            "2026-01-01 INFO the card's time by what ran (LARP_CARD_TIMES), per frame over 120 frames: ",
            "graphics queue 14.00 ms in 12 kinds, compute queue 2.10 ms in 4 kinds, 0.0 marks not taken (list full); ",
            "the heaviest as ms a frame (stretches a frame, the longest stretch in ms): ",
            "CS_Sky [compute 512416d911223344] 2.345 (1.0, 2.345); ",
            "draws: vertex 1111222233334444 + pixel 5555666677778888 1.200 (2.0, 0.700); ",
            "the draws of all pipelines by their last stage's program (the pixel program where there is one), ",
            "the heaviest thirty of 2 as ms a frame: pixel 5555666677778888 1.500; pixel 9999aaaabbbbcccc 0.420\n",
            "2026-01-01 INFO the card's top work inside each render phase (LARP_CARD_TIMES), per frame over 120 frames as ms a frame: ",
            "Phase 3 Shadows [CS_Sky [compute 512416d911223344] 2.500, compute 888af37a00001111 0.875]\n"
        );

        // UTF-8 path
        let mut utf8_ledger = CoverageLedger::default();
        parse_card_times_text(&decode_log_bytes(log.as_bytes()), &mut utf8_ledger);
        assert_eq!(utf8_ledger.len(), 5);
        let sky = utf8_ledger.lookup("512416d911223344").expect("sky seen");
        assert!((sky.max_ms - 2.500).abs() < 1e-6);
        assert_eq!(sky.zone, "Phase 3 Shadows");
        assert_eq!(sky.shader_name.as_deref(), Some("CS_Sky"));
        let px = utf8_ledger.lookup("5555666677778888").expect("pixel seen");
        assert!((px.max_ms - 1.500).abs() < 1e-6);
        assert_eq!(px.zone, "draws");
        assert!(utf8_ledger.lookup("deadbeefcafebabe").is_none());

        // UTF-16 LE BOM path
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for unit in log.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let mut utf16_ledger = CoverageLedger::default();
        parse_card_times_text(&decode_log_bytes(&utf16_bytes), &mut utf16_ledger);
        assert_eq!(utf16_ledger.len(), 5);
        let comp = utf16_ledger.lookup("888af37a00001111").expect("compute seen");
        assert!((comp.max_ms - 0.875).abs() < 1e-6);
        assert_eq!(comp.zone, "Phase 3 Shadows");
    }

    fn make_vop3(offset: usize, opcode: u16, vdst: u32, src0: u32, src1: u32) -> Instruction {
        let w0 = (0x35u32 << 26) | (u32::from(opcode) << 16) | (vdst & 0xFF);
        let w1 = (src0 & 0x1FF) | ((src1 & 0x1FF) << 9);
        Instruction {
            offset,
            encoding: Encoding::Vop3,
            opcode,
            words: vec![w0, w1],
        }
    }

    fn make_ds(offset: usize, opcode: u16, offset0: u8, offset1: u8) -> Instruction {
        let w0 = (0x36u32 << 26)
            | (u32::from(opcode) << 18)
            | (u32::from(offset1) << 8)
            | u32::from(offset0);
        Instruction {
            offset,
            encoding: Encoding::Ds,
            opcode,
            words: vec![w0, 0x0102_0304],
        }
    }

    fn make_sop1(offset: usize, opcode: u16) -> Instruction {
        let w0 = (0xBEu32 << 24) | (u32::from(opcode) << 8);
        Instruction {
            offset,
            encoding: Encoding::Sop1,
            opcode,
            words: vec![w0],
        }
    }

    fn make_sopp(offset: usize, opcode: u16, imm: u16) -> Instruction {
        let w0 = (0xBFu32 << 24) | (u32::from(opcode) << 16) | u32::from(imm);
        Instruction {
            offset,
            encoding: Encoding::Sopp,
            opcode,
            words: vec![w0],
        }
    }

    #[test]
    fn bucket1_detectors_flag_w1_through_w4_on_synthetic_gfx10_streams() {
        // W1_readlane_hi: v_readlane_b32 s4, v0, 32 (inline const 32 = 128 + 32 = 160)
        let w1_inst = make_vop3(0, 0x360, 4, 256, 160);
        assert_eq!(w1_inst.name(), Some("v_readlane_b32"));
        let m1 = analyze_instructions(HwStage::Cs, true, 64, &[w1_inst]);
        assert_eq!(m1.w1_readlane_hi, 1);
        assert_eq!(m1.wave_risk_tier(), WaveRiskTier::Definite);

        // W1b_readlane_mask: v_readlane_b32 with dynamic SGPR lane + s_ff1_i32_b64
        let rl_dyn = make_vop3(0, 0x360, 4, 256, 5); // lane in s5
        let ff1_64 = make_sop1(8, 0x014); // s_ff1_i32_b64
        assert_eq!(ff1_64.name(), Some("s_ff1_i32_b64"));
        let m1b = analyze_instructions(HwStage::Cs, true, 64, &[rl_dyn, ff1_64]);
        assert_eq!(m1b.w1_readlane_hi, 0);
        assert!(m1b.w1b_readlane_mask);
        assert_eq!(m1b.wave_risk_tier(), WaveRiskTier::Probable);

        // W2_bcnt64_mbcnt: v_mbcnt_lo_u32_b32 + v_mbcnt_hi_u32_b32
        let mb_lo = make_vop3(0, 0x365, 1, 128, 128);
        let mb_hi = make_vop3(8, 0x366, 1, 128, 257);
        assert_eq!(mb_lo.name(), Some("v_mbcnt_lo_u32_b32"));
        assert_eq!(mb_hi.name(), Some("v_mbcnt_hi_u32_b32"));
        let m2 = analyze_instructions(HwStage::Cs, true, 64, &[mb_lo, mb_hi]);
        assert!(m2.w2_bcnt64_mbcnt);
        assert_eq!(m2.wave_risk_tier(), WaveRiskTier::Probable);

        // W3_cross_half_ds_dpp: ds_bpermute_b32 (opcode 0xb5? check ds_swizzle broadcast & quad)
        // ds_swizzle_b32 (opcode 0x35) with offset=0x0000 (and_mask=0 -> broadcast) vs 0x801B (quad perm)
        let swiz_bcast = make_ds(0, 0x035, 0x00, 0x00);
        assert_eq!(swiz_bcast.name(), Some("ds_swizzle_b32"));
        let m3_bcast = analyze_instructions(HwStage::Cs, true, 64, &[swiz_bcast]);
        assert_eq!(m3_bcast.w3_cross_half_ds_dpp, 1);
        assert_eq!(m3_bcast.wave_risk_tier(), WaveRiskTier::Probable);

        let swiz_quad = make_ds(0, 0x035, 0x1B, 0x80);
        let m3_quad = analyze_instructions(HwStage::Ps, true, 0, &[swiz_quad]);
        assert_eq!(m3_quad.w3_cross_half_ds_dpp, 0);
        assert_eq!(m3_quad.wave_risk_tier(), WaveRiskTier::None);

        // W4_wave_sync_lds: CS with 64 threads, ds_write_b32 + ds_read_b32, 0 s_barrier
        let ds_wr = make_ds(0, 0x00d, 0, 0);
        let ds_rd = make_ds(8, 0x036, 0, 0);
        let bar = make_sopp(16, 0x00a, 0);
        assert_eq!(ds_wr.name(), Some("ds_write_b32"));
        assert_eq!(ds_rd.name(), Some("ds_read_b32"));
        assert_eq!(bar.name(), Some("s_barrier"));

        let m4_nobar = analyze_instructions(HwStage::Cs, true, 64, &[ds_wr.clone(), ds_rd.clone()]);
        assert!(m4_nobar.w4_wave_sync_lds);
        assert_eq!(m4_nobar.wave_risk_tier(), WaveRiskTier::Probable);

        let m4_with_bar = analyze_instructions(HwStage::Cs, true, 64, &[ds_wr.clone(), bar, ds_rd.clone()]);
        assert!(!m4_with_bar.w4_wave_sync_lds);

        let m4_small_tg = analyze_instructions(HwStage::Cs, true, 32, &[ds_wr, ds_rd]);
        assert!(!m4_small_tg.w4_wave_sync_lds);
    }

    #[test]
    fn bucket2_and_bucket3_metrics_score_dpp_legacy_mul_loops_and_high_vgprs() {
        // v_mul_legacy_f32 v50, 1.0, v1 (VOP2 opcode 0x07, src0=242 (1.0), vsrc1=1, vdst=50)
        let mul_const = Instruction {
            offset: 0,
            encoding: Encoding::Vop2,
            opcode: 0x07,
            words: vec![(0x07u32 << 25) | (50u32 << 17) | (1u32 << 9) | 242u32],
        };
        assert_eq!(mul_const.name(), Some("v_mul_legacy_f32"));

        // v_add_f32 with DPP16 row_bcast:31 (ctrl = 0x143)
        // VOP2 opcode 0x03, src0 = 0xFA (DPP16), vsrc1 = 2, vdst = 65; w1: vsrc0=1, ctrl=0x143
        let dpp_bcast = Instruction {
            offset: 4,
            encoding: Encoding::Vop2,
            opcode: 0x03,
            words: vec![
                (0x03u32 << 25) | (65u32 << 17) | (2u32 << 9) | 0xFAu32,
                1u32 | (0x143u32 << 8) | (0xFu32 << 28) | (0xFu32 << 24),
            ],
        };
        assert_eq!(dpp_bcast.name(), Some("v_add_f32"));

        // s_getpc_b64 (SOP1 opcode 0x1f)
        let getpc = make_sop1(12, 0x1f);
        assert_eq!(getpc.name(), Some("s_getpc_b64"));

        // Backward branch: s_branch (SOPP opcode 0x02) jumping -4 dwords back to offset 0
        let back_br = make_sopp(16, 0x02, (-5i16) as u16);
        assert_eq!(back_br.name(), Some("s_branch"));

        let isa = analyze_instructions(
            HwStage::Cs,
            true,
            64,
            &[mul_const, dpp_bcast, getpc, back_br],
        );
        assert_eq!(isa.mul_legacy_total, 1);
        assert_eq!(isa.mul_legacy_const, 1);
        assert_eq!(isa.w3_cross_half_ds_dpp, 1);
        assert_eq!(isa.s_getpc_count, 1);
        assert_eq!(isa.backward_branches, 1);
        assert_eq!(isa.max_vgpr_seen, 66);

        let b2 = compute_bucket2_score(&isa, 64 * 1024, 0);
        assert!(b2 >= 256 + 35 + 10 + 60);

        let b3 = compute_bucket3_score(Some(HwStage::Cs), 66, true, &isa, 64 * 1024, 0);
        assert!(b3 > 500, "high-VGPR CS with Wave32-forcing DPP and loop should score high");
        // Non-CS stages must not be flagged in Bucket 3.
        assert_eq!(
            compute_bucket3_score(Some(HwStage::Ps), 80, true, &isa, 64 * 1024, 0),
            0
        );
    }

    #[test]
    fn manifest_write_and_diff_detects_zero_diff_and_changes_and_enforces_gate() {
        let make_audit = |hash: &str, ok: bool, bytes: usize, dxil_hash: &str| ShaderAudit {
            container_hash: hash.to_owned(),
            code_key: "1111222233334444".to_owned(),
            stage: "cs".to_owned(),
            hw_stage: Some(HwStage::Cs),
            wave64: true,
            threads: [8, 8, 1],
            total_threads: 64,
            declared_vgprs: 32,
            eff_vgprs: 32,
            isa: IsaMetrics::default(),
            whole_rule: None,
            in_stripped_gone: false,
            translate_ok: ok,
            translate_status: if ok {
                "ok".to_owned()
            } else {
                "err:unsupported".to_owned()
            },
            dxil_bytes: bytes,
            dxil_hash: dxil_hash.to_owned(),
            translate_us: 100,
            lds_meetings: [0, 0],
            bucket1_tier: WaveRiskTier::None,
            bucket1_score: 0,
            bucket2_score: 0,
            bucket3_score: 0,
            seen_ms: None,
            seen_zone: None,
            seen_name: None,
        };

        let before_path = temp_path("before.tsv");
        let same_path = temp_path("same.tsv");
        let after_path = temp_path("after.tsv");

        let before_audits = vec![
            make_audit("0000000000000001", true, 1024, "aaaa1111"),
            make_audit("0000000000000002", true, 2048, "bbbb2222"),
            make_audit("0000000000000003", false, 0, "-"),
            make_audit("0000000000000004", true, 512, "dddd4444"),
        ];
        let after_audits = vec![
            make_audit("0000000000000001", true, 1024, "aaaa1111"), // unchanged
            make_audit("0000000000000002", false, 0, "-"),          // newly_failed
            make_audit("0000000000000003", true, 768, "cccc3333"),  // newly_fixed
            make_audit("0000000000000005", true, 256, "eeee5555"),  // added (0004 removed)
        ];

        write_manifest(&before_path, &before_audits).unwrap();
        write_manifest(&same_path, &before_audits).unwrap();
        write_manifest(&after_path, &after_audits).unwrap();

        // Zero-diff gate passes on identical manifests.
        run_diff_manifest(&before_path, &same_path, 40, None, true)
            .expect("identical manifests should pass --expect-zero-diff");

        // Diff counts exact changes.
        let b_map = parse_manifest_tsv(&fs::read_to_string(&before_path).unwrap()).unwrap();
        let a_map = parse_manifest_tsv(&fs::read_to_string(&after_path).unwrap()).unwrap();
        let diff = diff_manifests(&b_map, &a_map);
        assert_eq!(diff.total, 5);
        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.changed, 2);
        assert_eq!(diff.newly_failed, 1);
        assert_eq!(diff.newly_fixed, 1);
        assert_eq!(diff.added, 1);
        assert_eq!(diff.removed, 1);
        assert!(diff.has_any_diff());

        // Zero-diff gate fails non-zero (Err) on differing manifests.
        let err = run_diff_manifest(&before_path, &after_path, 40, None, true).unwrap_err();
        assert!(err.to_string().contains("--expect-zero-diff"));

        let _ = fs::remove_file(&before_path);
        let _ = fs::remove_file(&same_path);
        let _ = fs::remove_file(&after_path);
    }

    #[test]
    fn profile_apply_sets_xe2_alchemist_caps_and_host_view_heap_limits() {
        use larp_shader::emit::{
            host_barycentrics, host_doubles, host_intel_xe_hpg, host_min_wave, view_heap_limit,
            view_title_limit,
        };

        Profile::Xe2.apply();
        assert!(!host_intel_xe_hpg());
        assert_eq!(host_min_wave(), 16);
        assert!(host_doubles());
        assert!(host_barycentrics());
        assert_eq!(view_heap_limit(), 999_999);
        assert_eq!(view_title_limit(), 606_782);

        Profile::Alchemist.apply();
        assert!(host_intel_xe_hpg());
        assert_eq!(host_min_wave(), 8);
        assert!(!host_doubles());
        assert!(!host_barycentrics());
        assert_eq!(view_heap_limit(), 999_999);
        assert_eq!(view_title_limit(), 606_782);

        Profile::Nv.apply();
        assert!(!host_intel_xe_hpg());
        assert_eq!(host_min_wave(), 32);
        assert!(host_doubles());
        assert!(host_barycentrics());
        assert_eq!(view_heap_limit(), 999_999);
        assert_eq!(view_title_limit(), 606_782);
    }

    #[test]
    fn card_times_parser_extracts_uncapped_phase_shaders_with_comma_start() {
        let mut items = vec!["list start, before a draw or dispatch 0.120".to_owned()];
        for i in 1..=26u64 {
            let hash = format!("{i:016x}");
            let ms = 0.05 * (30 - i) as f64;
            items.push(format!("CS_Light_{i:02} [compute {hash}] {ms:.3}"));
        }
        let line = format!(
            "2026-12-29 INFO the card's top work inside each render phase (LARP_CARD_TIMES), \
             per frame over 120 frames as ms a frame: phase 1: lighting [{}]\n",
            items.join(", ")
        );
        let mut ledger = CoverageLedger::default();
        parse_card_times_text(&line, &mut ledger);
        assert_eq!(ledger.len(), 26);
        let last = ledger
            .entries
            .get(&format!("{:016x}", 26))
            .expect("26th shader extracted");
        assert_eq!(last.zone, "phase 1: lighting");
        assert_eq!(last.shader_name.as_deref(), Some("CS_Light_26"));
    }
}
