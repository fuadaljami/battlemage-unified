//! Typed `LARP_*` debug/custom environment variable allowlist, display-only
//! single-quote escaping, and explicit reset scopes (3C-69).
//!
//! Replaces the open `^LARP_[A-Z0-9_]+$` regex with a verified typed allowlist
//! of real user-settable runtime `LARP_*` keys from `crates/` and `apps/larp/`.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cpu_profile;
use crate::doctor::HardwareInfo;

/// Launcher-managed path / file override keys that custom debug vars may never hijack.
pub const MANAGED_PATH_DENYLIST: &[&str] = &[
    "LARP_GAME_DIR",
    "LARP_DATA_DIR",
    "LARP_CACHE_DIR",
    "LARP_PIPELINE_CACHE_DIR",
    "LARP_SHADER_REPLACE",
    "LARP_XESS_PATH",
    "LARP_FSR_PATH",
    "LARP_DLSS_PATH",
    "LARP_STREAMLINE_DIR",
    "LARP_DITTOSR_PATH",
    "LARP_SDL_PATH",
    "LARP_IGDEXT_PATH",
    "LARP_AFTERMATH_PATH",
    "LARP_MFG_UNLOCKER_DLL",
    "LARP_CONTROLS_INI",
    "LARP_LOG_FILE",
    "LARP_DUMP_DIR",
    "LARP_BENCH_OUT",
    "LARP_BENCH_SHOTS_DIR",
    "LARP_BENCH_ROUTE",
    "LARP_CAPTURE",
    "LARP_INPUT_SCRIPT",
    "LARP_INPUT_SCRIPT_2",
    "LARP_LIST_BENCH_DIR",
];

/// Proven-bad Intel Arc / B580 / semantic-corruption trap keys that are unconditionally blocked.
pub const TRAP_DENYLIST: &[&str] = &[
    "LARP_UAV_ORDER",
    "LARP_BARRIER_NARROW",
    "LARP_OPT_BUFFER_BARRIERS",
    "LARP_FAST_LEGACY_MUL",
    "LARP_KEEP_GRAPHICS_PIPELINES",
    "LARP_INTEL_NO_BUF_CLAMP",
    "LARP_WAVE_NO_S32_CS",
    "LARP_HOST_FLOAT",
];

/// All 7 Astra Appendix A `LARP_TICK_*` suffixes (explicitly disallowed alongside any
/// `LARP_TICK_*` prefix).
pub const DENIED_TICK_SUFFIXES: &[&str] = &[
    "2628",
    "96F50",
    "WORLD",
    "63CD0",
    "CSCENE_B",
    "4DA0",
    "4DCD",
];

/// Maximum safe `LARP_LIST_CUT` value (64 KiB Battlemage batch-buffer limit).
pub const MAX_SAFE_LIST_CUT: i64 = 192;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DebugVarKind {
    Bool,
    IntRange { min: i64, max: i64 },
    FloatRange { min: f64, max: f64 },
    Enum(&'static [&'static str]),
    RtMode,
    NoLiveQuads,
    AsyncComputeQueue,
    AsciiToken,
}

#[derive(Debug, Clone, Copy)]
pub struct DebugVarSpec {
    pub key: &'static str,
    pub kind: DebugVarKind,
    /// Optional conflict group so alias keys cannot both be specified in one config.
    pub alias_group: Option<&'static str>,
}

const BOOL_WORDS: &[&str] = &["0", "1", "off", "on", "false", "true", "no", "yes"];

/// Verified user-settable `LARP_*` runtime keys present in `crates/` and `apps/larp/`.
pub const ALLOWED_DEBUG_VARS: &[DebugVarSpec] = &[
    // GPU / Pipeline / Pacing
    DebugVarSpec { key: "LARP_RT", kind: DebugVarKind::RtMode, alias_group: None },
    DebugVarSpec { key: "LARP_LIST_CUT", kind: DebugVarKind::IntRange { min: 1, max: MAX_SAFE_LIST_CUT }, alias_group: None },
    DebugVarSpec { key: "LARP_LIST_CUT_MESH", kind: DebugVarKind::IntRange { min: 1, max: MAX_SAFE_LIST_CUT }, alias_group: None },
    DebugVarSpec { key: "LARP_NO_LIVE_QUADS", kind: DebugVarKind::NoLiveQuads, alias_group: None },
    DebugVarSpec { key: "LARP_ASYNC_COMPUTE_QUEUE", kind: DebugVarKind::AsyncComputeQueue, alias_group: None },
    DebugVarSpec { key: "LARP_DISPATCH_OVERLAP", kind: DebugVarKind::Enum(&["0", "off", "false", "1", "on", "true", "skinning", "all"]), alias_group: None },
    DebugVarSpec { key: "LARP_ONE_QUEUE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_COPY_ENGINE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_ALLOCATOR_PER_LIST", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DEFER_CACHED_COMPUTE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DEFER_DISCARDS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_PIPELINE_BLOBS", kind: DebugVarKind::Enum(&["0", "off", "false", "1", "on", "true", "compute", "all"]), alias_group: None },
    DebugVarSpec { key: "LARP_PIPELINE_WAIT_MS", kind: DebugVarKind::IntRange { min: 0, max: 60_000 }, alias_group: None },
    DebugVarSpec { key: "LARP_PIPELINE_BLOBS_MEMORY_MB", kind: DebugVarKind::IntRange { min: 0, max: 16_384 }, alias_group: None },
    DebugVarSpec { key: "LARP_PIPELINE_TRIM", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_KEEP_DRAWN_PIPELINES", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_QUAD_PREWARM", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DEPTH_PLANE_WARM", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_WARM_MANIFEST", kind: DebugVarKind::Enum(&["0", "off", "false", "no", "1", "on", "true", "yes", "verify"]), alias_group: None },
    DebugVarSpec { key: "LARP_SHADOW_RADIX", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_WAIT_SPIN_US", kind: DebugVarKind::IntRange { min: 0, max: 10_000 }, alias_group: None },
    DebugVarSpec { key: "LARP_EVEN_PACING", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_NO_TEARING", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_CVV", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_WEATHER_FIX", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_MIP_BIAS", kind: DebugVarKind::FloatRange { min: -4.0, max: 4.0 }, alias_group: None },
    DebugVarSpec { key: "LARP_SAMPLER_LOD_BIAS2", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_TEX_BLOCK_MB", kind: DebugVarKind::IntRange { min: 16, max: 4096 }, alias_group: None },
    DebugVarSpec { key: "LARP_GEOMETRY_CHUNK_MB", kind: DebugVarKind::IntRange { min: 16, max: 2048 }, alias_group: None },
    DebugVarSpec { key: "LARP_RT_POSITIONS_MB", kind: DebugVarKind::IntRange { min: 16, max: 2048 }, alias_group: None },
    DebugVarSpec { key: "LARP_KEPT_MIPS_MB", kind: DebugVarKind::IntRange { min: 0, max: 4096 }, alias_group: None },
    DebugVarSpec { key: "LARP_HOST_RAM_FLOOR_MB", kind: DebugVarKind::IntRange { min: 0, max: 65_536 }, alias_group: None },
    DebugVarSpec { key: "LARP_STREAM_RATE", kind: DebugVarKind::IntRange { min: 1, max: 1000 }, alias_group: None },
    DebugVarSpec { key: "LARP_MAX_STEP_MS", kind: DebugVarKind::IntRange { min: 1, max: 5000 }, alias_group: None },
    // CPU / Threading / Storage
    DebugVarSpec { key: "LARP_SUBRENDER_WORKERS", kind: DebugVarKind::IntRange { min: 5, max: 8 }, alias_group: None },
    DebugVarSpec { key: "LARP_DSTORAGE_WORKERS", kind: DebugVarKind::IntRange { min: 1, max: 32 }, alias_group: None },
    DebugVarSpec { key: "LARP_DSTORAGE_STAGING_MB", kind: DebugVarKind::IntRange { min: 16, max: 2048 }, alias_group: None },
    DebugVarSpec { key: "LARP_DSTORAGE_CACHE_GB", kind: DebugVarKind::IntRange { min: 0, max: 64 }, alias_group: None },
    DebugVarSpec { key: "LARP_CORES", kind: DebugVarKind::Enum(&["fast", "ccd", "title", "free"]), alias_group: None },
    DebugVarSpec { key: "LARP_DXC_JOBS", kind: DebugVarKind::IntRange { min: 1, max: 64 }, alias_group: None },
    DebugVarSpec { key: "LARP_PRELOAD", kind: DebugVarKind::Enum(&["0", "off", "false", "1", "on", "true", "all"]), alias_group: None },
    DebugVarSpec { key: "LARP_PRELOAD_THREADS", kind: DebugVarKind::IntRange { min: 1, max: 32 }, alias_group: None },
    // Display / Upscaler / Frame Gen / Overlay
    DebugVarSpec { key: "LARP_FRAME_RATE", kind: DebugVarKind::IntRange { min: 30, max: 360 }, alias_group: None },
    DebugVarSpec { key: "LARP_UPSCALER", kind: DebugVarKind::Enum(&["off", "none", "taa", "fsr", "xess", "dlss"]), alias_group: None },
    DebugVarSpec { key: "LARP_UPSCALER_SCALE", kind: DebugVarKind::FloatRange { min: 0.25, max: 1.0 }, alias_group: None },
    DebugVarSpec { key: "LARP_SHARPENING", kind: DebugVarKind::FloatRange { min: 0.0, max: 1.0 }, alias_group: None },
    DebugVarSpec { key: "LARP_FRAME_GENERATION", kind: DebugVarKind::Enum(&["0", "off", "false", "none", "1", "2x", "3x", "4x", "auto"]), alias_group: None },
    DebugVarSpec { key: "LARP_FRAME_GENERATOR", kind: DebugVarKind::Enum(&["auto", "off", "none", "fsr", "xess", "dlss"]), alias_group: Some("fg_backend") },
    DebugVarSpec { key: "LARP_FG_BACKEND", kind: DebugVarKind::Enum(&["auto", "off", "none", "fsr", "xess", "dlss"]), alias_group: Some("fg_backend") },
    DebugVarSpec { key: "LARP_XESS_FG", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_XEFG_STANDBY", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_REFLEX", kind: DebugVarKind::Enum(&["0", "off", "false", "1", "on", "true", "boost"]), alias_group: None },
    DebugVarSpec { key: "LARP_ANTILAG2", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_HDR", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DISPLAY_MODE", kind: DebugVarKind::Enum(&["windowed", "borderless", "fullscreen", "exclusive"]), alias_group: None },
    DebugVarSpec { key: "LARP_STRETCH", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_PERF_OVERLAY", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_NO_ADVISOR", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_SKIP_INTRO", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_SKIP_BINK", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_LANGUAGE", kind: DebugVarKind::AsciiToken, alias_group: None },
    DebugVarSpec { key: "LARP_RESOLUTION", kind: DebugVarKind::AsciiToken, alias_group: None },
    // Controls / Input / Audio
    DebugVarSpec { key: "LARP_CONTROLS", kind: DebugVarKind::Enum(&["auto", "mnk", "pad"]), alias_group: None },
    DebugVarSpec { key: "LARP_PROMPTS", kind: DebugVarKind::Enum(&["auto", "keys", "xbox", "ps", "ps5", "dualsense"]), alias_group: None },
    DebugVarSpec { key: "LARP_DUALSENSE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DS_TRIGGERS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DS_TRIGGER_STRENGTH", kind: DebugVarKind::FloatRange { min: 0.0, max: 1.0 }, alias_group: None },
    DebugVarSpec { key: "LARP_DS_LIGHTBAR", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DS_HAPTICS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DS_TOUCHPAD", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DS_TRIGGER_RUMBLE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_HAPTICS_GAIN_DB", kind: DebugVarKind::FloatRange { min: -40.0, max: 12.0 }, alias_group: None },
    DebugVarSpec { key: "LARP_MAP_MOUSE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_MOUSE_CAMERA", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_FIRST_PERSON", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_AUDIO_LOCK", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_DSP_REVERB", kind: DebugVarKind::Bool, alias_group: None },
    // Diagnostics / Logging / Profiling
    DebugVarSpec { key: "LARP_LOG", kind: DebugVarKind::AsciiToken, alias_group: None },
    DebugVarSpec { key: "LARP_D3D12_DEBUG", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_D3D12_DRED", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_D3D12_GBV", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_CARD_TIMES", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_GPU_TIMING", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_PIX", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_PIX_MARKERS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_NAME_OBJECTS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_STALL_S", kind: DebugVarKind::IntRange { min: 1, max: 600 }, alias_group: None },
    DebugVarSpec { key: "LARP_TITLE_WATCHDOG", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_STACKS", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_STACKS_AT_KILL", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_TRACY_FINE", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_TRACY_WAIT", kind: DebugVarKind::Bool, alias_group: None },
    DebugVarSpec { key: "LARP_NO_MODS", kind: DebugVarKind::Bool, alias_group: None },
];

pub fn lookup_spec(canonical_key: &str) -> Option<&'static DebugVarSpec> {
    ALLOWED_DEBUG_VARS.iter().find(|s| s.key == canonical_key)
}

pub fn is_denied_tick_key(canonical_key: &str) -> bool {
    let Some(suffix) = canonical_key.strip_prefix("LARP_TICK_") else {
        return false;
    };
    DENIED_TICK_SUFFIXES.contains(&suffix) || !suffix.is_empty()
}

pub fn is_managed_path_key(canonical_key: &str) -> bool {
    MANAGED_PATH_DENYLIST.contains(&canonical_key)
}

pub fn is_trap_key(canonical_key: &str) -> bool {
    TRAP_DENYLIST.contains(&canonical_key)
}

fn is_valid_hex_hash(token: &str) -> bool {
    matches!(token.len(), 8 | 16) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_typed_value(
    spec: &DebugVarSpec,
    trimmed_val: &str,
    hw: Option<&HardwareInfo>,
) -> Result<String, String> {
    let lower = trimmed_val.to_ascii_lowercase();
    match spec.kind {
        DebugVarKind::Bool => {
            if BOOL_WORDS.contains(&lower.as_str()) {
                Ok(lower)
            } else {
                Err(format!(
                    "Invalid value '{trimmed_val}' for {}: expected boolean (0/1/off/on/false/true/no/yes).",
                    spec.key
                ))
            }
        }
        DebugVarKind::IntRange { min, max } => {
            let parsed = trimmed_val.parse::<i64>().map_err(|_| {
                format!(
                    "Invalid integer value '{trimmed_val}' for {}: expected integer in {min}..={max}.",
                    spec.key
                )
            })?;
            if parsed < min || parsed > max {
                if spec.key == "LARP_LIST_CUT" || spec.key == "LARP_LIST_CUT_MESH" {
                    return Err(format!(
                        "{}={parsed} is blocked: must be between {min} and {max} (Battlemage 64 KiB batch-buffer ceiling).",
                        spec.key
                    ));
                }
                return Err(format!(
                    "Value {parsed} for {} is out of allowed range ({min}..={max}).",
                    spec.key
                ));
            }
            Ok(parsed.to_string())
        }
        DebugVarKind::FloatRange { min, max } => {
            let parsed = trimmed_val.parse::<f64>().map_err(|_| {
                format!(
                    "Invalid numeric value '{trimmed_val}' for {}: expected number in {min}..={max}.",
                    spec.key
                )
            })?;
            if !parsed.is_finite() || parsed < min || parsed > max {
                return Err(format!(
                    "Value '{trimmed_val}' for {} is out of allowed range ({min}..={max}).",
                    spec.key
                ));
            }
            Ok(trimmed_val.to_owned())
        }
        DebugVarKind::Enum(allowed) => {
            if allowed.contains(&lower.as_str()) {
                Ok(lower)
            } else {
                Err(format!(
                    "Invalid value '{trimmed_val}' for {}: expected one of [{}].",
                    spec.key,
                    allowed.join(", ")
                ))
            }
        }
        DebugVarKind::RtMode => {
            if matches!(
                lower.as_str(),
                "0" | "off" | "false" | "no" | "none" | "disabled"
            ) {
                return Err(
                    "LARP_RT=off/0/false/no/none/disabled is blocked (proven stability trap). Use the Lite RT toggle (LARP_RT=gi) instead."
                        .to_owned(),
                );
            }
            if matches!(lower.as_str(), "gi" | "full" | "1" | "on" | "true") {
                Ok(lower)
            } else {
                Err(format!(
                    "Invalid value '{trimmed_val}' for LARP_RT: expected gi, full, 1, on, or true."
                ))
            }
        }
        DebugVarKind::NoLiveQuads => {
            if matches!(lower.as_str(), "all" | "1" | "on" | "true" | "yes") {
                return Err(
                    "LARP_NO_LIVE_QUADS=all is blocked because it causes proven Wave32/Xe2 rendering regressions."
                        .to_owned(),
                );
            }
            if matches!(
                lower.as_str(),
                "none" | "off" | "0" | "false" | "no" | "depth_only" | "depth"
            ) {
                return Ok(lower);
            }
            let hashes: Vec<&str> = trimmed_val
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !hashes.is_empty() && hashes.iter().all(|h| is_valid_hex_hash(h)) {
                Ok(hashes
                    .into_iter()
                    .map(|h| h.to_ascii_lowercase())
                    .collect::<Vec<_>>()
                    .join(","))
            } else {
                Err(format!(
                    "Invalid value '{trimmed_val}' for LARP_NO_LIVE_QUADS: expected none, off, depth_only, or comma-separated hex shader hashes."
                ))
            }
        }
        DebugVarKind::AsyncComputeQueue => {
            if matches!(lower.as_str(), "0" | "off" | "false" | "no") {
                return Ok(lower);
            }
            if matches!(lower.as_str(), "1" | "on" | "true" | "yes" | "auto") {
                if hw.map_or(true, cpu_profile::gpu_vetoes_async_compute) {
                    return Err(format!(
                        "LARP_ASYNC_COMPUTE_QUEUE={trimmed_val} is blocked on Intel/UMA/unknown GPUs (hardware compute queue is vetoed)."
                    ));
                }
                return Ok(lower);
            }
            Err(format!(
                "Invalid value '{trimmed_val}' for LARP_ASYNC_COMPUTE_QUEUE: expected 0/off/false/no or 1/on/true/yes/auto."
            ))
        }
        DebugVarKind::AsciiToken => {
            if trimmed_val.len() > 256
                || trimmed_val
                    .bytes()
                    .any(|b| b < 0x20 || b == 0x7F || matches!(b, b';' | b'|' | b'&' | b'`' | b'$'))
            {
                return Err(format!(
                    "Invalid token value for {}: disallowed control or shell metacharacters.",
                    spec.key
                ));
            }
            Ok(trimmed_val.to_owned())
        }
    }
}

/// Validates and canonicalizes a single debug env var entry against the typed allowlist.
///
/// - Trims whitespace and canonicalizes key to ASCII uppercase.
/// - Rejects NUL/CR/LF, non-ASCII keys/values, `TEQUILA_*`, all 7 Astra Appendix A `LARP_TICK_*`,
///   managed/path overrides, proven-bad traps, unknown keys, and blocked/out-of-range values.
pub fn validate_debug_var_entry(
    key: &str,
    value: &str,
    hw: Option<&HardwareInfo>,
) -> Result<(String, String), String> {
    if key.contains('\0') || key.contains('\r') || key.contains('\n') {
        return Err("Custom env key cannot contain NUL or newline characters.".to_owned());
    }
    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
        return Err("Custom env value cannot contain NUL or newline characters.".to_owned());
    }
    let raw_k = key.trim();
    if raw_k.is_empty() {
        return Err("Custom env key cannot be empty.".to_owned());
    }
    if !raw_k.is_ascii() {
        return Err(format!(
            "Invalid env var '{raw_k}': non-ASCII characters are not allowed."
        ));
    }
    let canonical_k = raw_k.to_ascii_uppercase();

    if canonical_k.starts_with("TEQUILA_") {
        return Err(format!(
            "'{canonical_k}' is rejected: TEQUILA_* prefixes are unsupported; use allowed LARP_* keys only."
        ));
    }
    if !canonical_k.starts_with("LARP_")
        || canonical_k.len() <= 5
        || !canonical_k[5..]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!(
            "Invalid env var '{raw_k}': must be an allowlisted LARP_* key (ASCII letters, digits, underscores)."
        ));
    }

    let trimmed_v = value.trim();
    if trimmed_v.is_empty() {
        return Err(format!(
            "Invalid value for {canonical_k}: value cannot be empty."
        ));
    }
    if !trimmed_v.is_ascii() {
        return Err(format!(
            "Invalid value for {canonical_k}: non-ASCII characters are not allowed."
        ));
    }

    if is_denied_tick_key(&canonical_k) {
        return Err(format!(
            "{canonical_k} is explicitly disallowed (Astra Appendix A LARP_TICK_* key)."
        ));
    }
    if is_managed_path_key(&canonical_k) {
        return Err(format!(
            "{canonical_k} is managed by the launcher and cannot be overridden in Custom Launch Options."
        ));
    }
    if is_trap_key(&canonical_k) {
        return Err(format!(
            "{canonical_k} is blocked because it causes proven stability or rendering regressions."
        ));
    }

    let Some(spec) = lookup_spec(&canonical_k) else {
        return Err(format!(
            "{canonical_k} is not in the launcher's verified LARP_* debug variable allowlist."
        ));
    };

    let normalized_v = validate_typed_value(spec, trimmed_v, hw)?;
    Ok((spec.key.to_owned(), normalized_v))
}

/// Validates a map of custom debug env vars, rejecting duplicate case-folded keys and alias collisions.
pub fn validate_debug_vars_map(
    raw: &BTreeMap<String, String>,
    hw: Option<&HardwareInfo>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut seen_aliases: HashSet<&'static str> = HashSet::new();
    for (k, v) in raw {
        let (nk, nv) = validate_debug_var_entry(k, v, hw)?;
        if out.contains_key(&nk) {
            return Err(format!(
                "Duplicate debug variable '{nk}' (keys are matched ASCII case-insensitively)."
            ));
        }
        if let Some(group) = lookup_spec(&nk).and_then(|s| s.alias_group)
            && !seen_aliases.insert(group)
        {
            return Err(format!(
                "Conflicting alias debug variable '{nk}' (another alias for '{group}' is already set)."
            ));
        }
        out.insert(nk, nv);
    }
    Ok(out)
}

/// Parses newline-delimited `KEY=VALUE` lines (ignoring blank lines and `#`/`;` comments)
/// against the typed allowlist, rejecting malformed lines, NULs, duplicates, and alias conflicts.
pub fn parse_debug_var_lines(
    input: &str,
    hw: Option<&HardwareInfo>,
) -> Result<BTreeMap<String, String>, String> {
    if input.contains('\0') {
        return Err("Custom env input cannot contain NUL characters.".to_owned());
    }
    let mut out = BTreeMap::new();
    let mut seen_aliases: HashSet<&'static str> = HashSet::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!(
                "Line {}: expected KEY=VALUE format (e.g. LARP_CONTROLS=mnk).",
                idx + 1
            ));
        };
        let (nk, nv) = validate_debug_var_entry(k, v, hw)
            .map_err(|e| format!("Line {}: {e}", idx + 1))?;
        if out.contains_key(&nk) {
            return Err(format!(
                "Line {}: duplicate debug variable '{nk}' (including case-folded duplicates).",
                idx + 1
            ));
        }
        if let Some(group) = lookup_spec(&nk).and_then(|s| s.alias_group)
            && !seen_aliases.insert(group)
        {
            return Err(format!(
                "Line {}: conflicting alias '{nk}' (another alias for '{group}' is already set).",
                idx + 1
            ));
        }
        out.insert(nk, nv);
    }
    Ok(out)
}

/// Defense-in-depth filter for persisted `custom_env` maps loaded from disk (`state.json`).
/// Silently drops invalid/disallowed/tampered/duplicate entries while keeping valid allowlisted ones.
pub fn filter_valid_debug_vars(
    raw: &BTreeMap<String, String>,
    hw: Option<&HardwareInfo>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut seen_aliases: HashSet<&'static str> = HashSet::new();
    for (k, v) in raw {
        if let Ok((nk, nv)) = validate_debug_var_entry(k, v, hw) {
            if out.contains_key(&nk) {
                continue;
            }
            if let Some(group) = lookup_spec(&nk).and_then(|s| s.alias_group)
                && !seen_aliases.insert(group)
            {
                continue;
            }
            out.insert(nk, nv);
        }
    }
    out
}

/// Single-quote escaping ONLY for human-readable command preview serialization.
/// Process execution ALWAYS uses `argv` (`CreateProcessW` / `Command::args`) and NEVER
/// interpolates untrusted text into a shell.
pub fn shell_single_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else if ch == '\0' || ch == '\r' || ch == '\n' {
            continue;
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Formats a human-readable display-only command line with single-quoted env values and args.
pub fn format_display_command(
    exe: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> String {
    let mut parts = Vec::with_capacity(env.len() + args.len() + 1);
    for (k, v) in env {
        parts.push(format!("{k}={}", shell_single_quote(v)));
    }
    parts.push(shell_single_quote(&exe.to_string_lossy()));
    for a in args {
        parts.push(shell_single_quote(a));
    }
    parts.join(" ")
}

/// Explicit reset scope so the UI and backend never conflate clearing debug vars,
/// resetting launcher prefs, and resetting game INI settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetScope {
    /// Clears ONLY `state.launch.custom_env` (debug/custom `LARP_*` vars).
    DebugVars,
    /// Resets `state.launch` (`skip_to_iis`, `console_override`, `lite_rt`, `dispatch_overlap`, `custom_env`).
    LaunchPrefs,
    /// Resets game settings (`settings.ini`) while keeping launcher paths and `launch` prefs intact.
    GameSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetScopeResult {
    pub scope: ResetScope,
    pub applied: bool,
    pub cancelled: bool,
    pub message: String,
}

/// Applies an in-memory launcher state reset for `DebugVars` or `LaunchPrefs`.
/// When `confirmed == false`, performs a strict no-op (cancellation) and mutates nothing.
pub fn apply_state_reset_scope(
    launch: &mut crate::state::LaunchPrefs,
    scope: ResetScope,
    confirmed: bool,
) -> ResetScopeResult {
    if !confirmed {
        return ResetScopeResult {
            scope,
            applied: false,
            cancelled: true,
            message: "Reset cancelled; no settings were modified.".to_owned(),
        };
    }
    match scope {
        ResetScope::DebugVars => {
            launch.custom_env.clear();
            ResetScopeResult {
                scope,
                applied: true,
                cancelled: false,
                message: "Cleared custom debug LARP_* variables (launch toggles and game settings kept)."
                    .to_owned(),
            }
        }
        ResetScope::LaunchPrefs => {
            *launch = crate::state::LaunchPrefs::default();
            ResetScopeResult {
                scope,
                applied: true,
                cancelled: false,
                message: "Reset all launcher launch preferences and custom debug variables (game settings kept)."
                    .to_owned(),
            }
        }
        ResetScope::GameSettings => ResetScopeResult {
            scope,
            applied: false,
            cancelled: false,
            message: "Game settings reset applies to settings.ini only (launch preferences kept)."
                .to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::GpuVendor;

    fn make_hw(vendor_id: u32, device_id: u32, is_uma: bool) -> HardwareInfo {
        HardwareInfo {
            gpu_name: Some("Test GPU".to_owned()),
            vendor: GpuVendor::from_pci_id(vendor_id),
            vendor_id,
            device_id,
            vram_mb: 12_288,
            is_uma,
            local_budget_mb: 12_288,
            driver_version: "32.0.101.9261".to_owned(),
            rebar_status: "Enabled".to_owned(),
            logical_cores: 16,
            total_ram_mb: 32_768,
            commit_limit_mb: 49_152,
            os_version: "Windows 11".to_owned(),
        }
    }

    #[test]
    fn allowlist_table_validates_whitespace_casing_and_typed_values() {
        let b580 = make_hw(0x8086, 0xe20b, false);
        let rtx5060 = make_hw(0x10de, 0x2d05, false);

        let valid_cases = [
            ("  larp_controls  ", "  MNK  ", Some(&b580), "LARP_CONTROLS", "mnk"),
            ("LaRp_DuAlSeNsE", " 0 ", Some(&b580), "LARP_DUALSENSE", "0"),
            ("LARP_RT", "GI", Some(&b580), "LARP_RT", "gi"),
            ("larp_list_cut", "192", Some(&b580), "LARP_LIST_CUT", "192"),
            ("LARP_LIST_CUT", "1", Some(&b580), "LARP_LIST_CUT", "1"),
            ("LARP_NO_LIVE_QUADS", "none", Some(&b580), "LARP_NO_LIVE_QUADS", "none"),
            ("LARP_NO_LIVE_QUADS", "depth_only", Some(&b580), "LARP_NO_LIVE_QUADS", "depth_only"),
            ("LARP_NO_LIVE_QUADS", "DEADBEEF", Some(&b580), "LARP_NO_LIVE_QUADS", "deadbeef"),
            ("LARP_ASYNC_COMPUTE_QUEUE", "0", Some(&b580), "LARP_ASYNC_COMPUTE_QUEUE", "0"),
            ("LARP_ASYNC_COMPUTE_QUEUE", "0", None, "LARP_ASYNC_COMPUTE_QUEUE", "0"),
            ("LARP_ASYNC_COMPUTE_QUEUE", "off", None, "LARP_ASYNC_COMPUTE_QUEUE", "off"),
            ("LARP_ASYNC_COMPUTE_QUEUE", "1", Some(&rtx5060), "LARP_ASYNC_COMPUTE_QUEUE", "1"),
            ("LARP_SUBRENDER_WORKERS", "8", Some(&b580), "LARP_SUBRENDER_WORKERS", "8"),
            ("LARP_MIP_BIAS", "-0.5", Some(&b580), "LARP_MIP_BIAS", "-0.5"),
        ];
        for (k, v, hw, exp_k, exp_v) in valid_cases {
            let got = validate_debug_var_entry(k, v, hw)
                .unwrap_or_else(|e| panic!("expected ({k:?}, {v:?}) to succeed, got: {e}"));
            assert_eq!(got, (exp_k.to_owned(), exp_v.to_owned()));
        }
    }

    #[test]
    fn rejects_tequila_non_ascii_malformed_unlisted_and_denied_values() {
        let b580 = make_hw(0x8086, 0xe20b, false);
        let unknown_gpu = make_hw(0, 0, false);

        let rejected: &[(&str, &str, Option<&HardwareInfo>)] = &[
            // TEQUILA_* rejected completely
            ("TEQUILA_RT", "gi", Some(&b580)),
            ("tequila_controls", "mnk", Some(&b580)),
            ("TEQUILA_ASYNC_COMPUTE", "1", Some(&b580)),
            // Non-ASCII keys and values
            ("LARP_CONTRÖLS", "mnk", Some(&b580)),
            ("LARP_LOG", "инфо", Some(&b580)),
            ("LARP_CONTROLS", "ｍｎｋ", Some(&b580)),
            // NUL / CR / LF / empty / unlisted / bogus keys
            ("LARP_CONTROLS", "mnk\0", Some(&b580)),
            ("LARP_CONTROLS", "mnk\r", Some(&b580)),
            ("LARP_CONTROLS", "mnk\n", Some(&b580)),
            ("LARP_CONTROLS\n", "mnk", Some(&b580)),
            ("LARP_CONTROLS", "   ", Some(&b580)),
            ("PATH", r"C:\evil", Some(&b580)),
            ("LARP_", "1", Some(&b580)),
            ("LARP_UNKNOWN_UNAPPROVED_KEY", "1", Some(&b580)),
            ("LARP_ASYNC_COMPUTE", "1", Some(&b580)),
            ("LARP_SDL", "0", Some(&b580)),
            // Blocked LARP_RT values
            ("LARP_RT", "off", Some(&b580)),
            ("LARP_RT", "0", Some(&b580)),
            ("LARP_RT", "false", Some(&b580)),
            ("LARP_RT", "no", Some(&b580)),
            ("LARP_RT", "none", Some(&b580)),
            ("LARP_RT", "disabled", Some(&b580)),
            // Blocked LARP_LIST_CUT values (> 192, <= 0, non-integer)
            ("LARP_LIST_CUT", "193", Some(&b580)),
            ("LARP_LIST_CUT", "512", Some(&b580)),
            ("LARP_LIST_CUT", "0", Some(&b580)),
            ("LARP_LIST_CUT", "-1", Some(&b580)),
            ("LARP_LIST_CUT", "abc", Some(&b580)),
            ("LARP_LIST_CUT", "128.5", Some(&b580)),
            // Blocked LARP_NO_LIVE_QUADS=all (and synonyms)
            ("LARP_NO_LIVE_QUADS", "all", Some(&b580)),
            ("LARP_NO_LIVE_QUADS", "ALL", Some(&b580)),
            ("LARP_NO_LIVE_QUADS", "1", Some(&b580)),
            ("LARP_NO_LIVE_QUADS", "on", Some(&b580)),
            // Intel / unknown GPU / hw=None enabling LARP_ASYNC_COMPUTE_QUEUE blocked
            ("LARP_ASYNC_COMPUTE_QUEUE", "1", Some(&b580)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "on", Some(&b580)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "true", Some(&b580)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "yes", Some(&b580)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "auto", Some(&b580)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "1", Some(&unknown_gpu)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "auto", Some(&unknown_gpu)),
            ("LARP_ASYNC_COMPUTE_QUEUE", "1", None),
            ("LARP_ASYNC_COMPUTE_QUEUE", "on", None),
            ("LARP_ASYNC_COMPUTE_QUEUE", "true", None),
            ("LARP_ASYNC_COMPUTE_QUEUE", "yes", None),
            ("LARP_ASYNC_COMPUTE_QUEUE", "auto", None),
            // Shell metacharacters in token values
            ("LARP_LOG", "info; calc.exe", Some(&b580)),
            ("LARP_LOG", "info | whoami", Some(&b580)),
        ];

        for &(k, v, hw) in rejected {
            assert!(
                validate_debug_var_entry(k, v, hw).is_err(),
                "expected ({k:?}, {v:?}) to be rejected"
            );
        }

        // All managed path overrides rejected (including LARP_PIPELINE_CACHE_DIR).
        for &k in MANAGED_PATH_DENYLIST {
            assert!(
                validate_debug_var_entry(k, r"C:\hijack", Some(&b580)).is_err(),
                "managed path key {k} must be rejected"
            );
        }

        // All proven-bad trap keys rejected.
        for &k in TRAP_DENYLIST {
            assert!(
                validate_debug_var_entry(k, "1", Some(&b580)).is_err(),
                "trap key {k} must be rejected"
            );
        }

        // All 7 Astra Appendix A LARP_TICK_* keys explicitly rejected.
        for suffix in DENIED_TICK_SUFFIXES {
            let tick_key = format!("LARP_TICK_{suffix}");
            assert!(
                validate_debug_var_entry(&tick_key, "1", Some(&b580)).is_err(),
                "Astra Appendix A key {tick_key} must be rejected"
            );
            assert!(
                validate_debug_var_entry(&tick_key.to_ascii_lowercase(), "0", Some(&b580)).is_err(),
                "lowercase Astra Appendix A key {tick_key} must be rejected"
            );
        }
    }

    #[test]
    fn parse_lines_and_map_reject_duplicates_case_folded_and_aliases() {
        let b580 = make_hw(0x8086, 0xe20b, false);

        // Case-folded duplicate in lines
        let dup_lines = "LARP_CONTROLS=mnk\nlarp_controls=pad\n";
        assert!(parse_debug_var_lines(dup_lines, Some(&b580)).is_err());

        // Case-folded duplicate in raw map
        let mut dup_map = BTreeMap::new();
        dup_map.insert("LARP_CONTROLS".into(), "mnk".into());
        dup_map.insert("larp_controls".into(), "pad".into());
        assert!(validate_debug_vars_map(&dup_map, Some(&b580)).is_err());

        // Alias collision (LARP_FRAME_GENERATOR vs LARP_FG_BACKEND)
        let alias_lines = "LARP_FRAME_GENERATOR=xess\nLARP_FG_BACKEND=fsr\n";
        assert!(parse_debug_var_lines(alias_lines, Some(&b580)).is_err());

        let mut alias_map = BTreeMap::new();
        alias_map.insert("LARP_FRAME_GENERATOR".into(), "xess".into());
        alias_map.insert("LARP_FG_BACKEND".into(), "fsr".into());
        assert!(validate_debug_vars_map(&alias_map, Some(&b580)).is_err());

        // Malformed line without '='
        assert!(parse_debug_var_lines("LARP_CONTROLS", Some(&b580)).is_err());
    }

    #[test]
    fn single_quote_escaping_handles_quotes_spaces_and_control_chars() {
        assert_eq!(shell_single_quote("plain"), "'plain'");
        assert_eq!(shell_single_quote("a b"), "'a b'");
        assert_eq!(shell_single_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_single_quote("a\r\nb\0c"), "'abc'");

        let mut env = BTreeMap::new();
        env.insert("LARP_CONTROLS".to_owned(), "mnk".to_owned());
        let preview = format_display_command(
            Path::new(r"D:\My Games\larp's\larp.exe"),
            &["run".to_owned(), "--execute".to_owned()],
            &env,
        );
        assert_eq!(
            preview,
            r"LARP_CONTROLS='mnk' 'D:\My Games\larp'\''s\larp.exe' 'run' '--execute'"
        );
    }

    #[test]
    fn reset_scopes_respect_cancellation_and_isolate_scopes() {
        let mut prefs = crate::state::LaunchPrefs {
            skip_to_iis: true,
            console_override: Some("series-x".to_owned()),
            lite_rt: Some(true),
            dispatch_overlap: Some("all".to_owned()),
            custom_env: BTreeMap::from([("LARP_CONTROLS".to_owned(), "mnk".to_owned())]),
            ..Default::default()
        };

        // Cancellation mutates NOTHING.
        let cancelled = apply_state_reset_scope(&mut prefs, ResetScope::LaunchPrefs, false);
        assert!(cancelled.cancelled);
        assert!(!cancelled.applied);
        assert!(prefs.skip_to_iis);
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));
        assert_eq!(prefs.custom_env.len(), 1);

        // DebugVars scope clears ONLY custom_env, preserving launch toggles.
        let cleared_dbg = apply_state_reset_scope(&mut prefs, ResetScope::DebugVars, true);
        assert!(cleared_dbg.applied);
        assert!(!cleared_dbg.cancelled);
        assert!(prefs.custom_env.is_empty());
        assert!(prefs.skip_to_iis);
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));
        assert_eq!(prefs.lite_rt, Some(true));
        assert_eq!(prefs.dispatch_overlap.as_deref(), Some("all"));

        // GameSettings scope does NOT mutate launch prefs.
        let game_only = apply_state_reset_scope(&mut prefs, ResetScope::GameSettings, true);
        assert!(!game_only.cancelled);
        assert!(prefs.skip_to_iis);
        assert_eq!(prefs.console_override.as_deref(), Some("series-x"));

        // LaunchPrefs scope resets all launch toggles + custom_env.
        prefs.custom_env.insert("LARP_RT".to_owned(), "gi".to_owned());
        let reset_launch = apply_state_reset_scope(&mut prefs, ResetScope::LaunchPrefs, true);
        assert!(reset_launch.applied);
        assert!(!prefs.skip_to_iis);
        assert!(prefs.console_override.is_none());
        assert!(prefs.lite_rt.is_none());
        assert!(prefs.dispatch_overlap.is_none());
        assert!(prefs.custom_env.is_empty());
    }
}
