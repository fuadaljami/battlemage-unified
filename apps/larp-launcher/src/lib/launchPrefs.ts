import type { HardwareInfo, LaunchPrefs } from "../ipc-contract.ts";

/**
 * Discrete 8 GB Intel Arc Alchemist (Xe-HPG, 0x56xx, <= 9216 MiB VRAM, non-UMA)
 * defaults to Lite RT (`LARP_RT=gi`) when `launch.liteRt` is unset.
 * Battlemage (B580/B570), Lunar Lake (UMA), A770 16 GB, NVIDIA, and AMD stay Full RT.
 */
export function defaultLiteRtForHardware(hw: HardwareInfo | null | undefined): boolean {
  if (!hw) return false;
  const isAlchemist = hw.vendorId === 0x8086 && (hw.deviceId & 0xff00) === 0x5600;
  return isAlchemist && !hw.isUma && hw.vramMb > 0 && hw.vramMb <= 9216;
}

export function effectiveLiteRt(
  launch: Pick<LaunchPrefs, "liteRt"> | null | undefined,
  hw: HardwareInfo | null | undefined,
): boolean {
  if (typeof launch?.liteRt === "boolean") {
    return launch.liteRt;
  }
  return defaultLiteRtForHardware(hw);
}

export type DispatchOverlapMode = "off" | "skinning" | "all";

export function normalizeDispatchOverlap(
  pref: string | null | undefined,
): DispatchOverlapMode | null {
  switch (pref?.trim().toLowerCase()) {
    case "off":
      return "off";
    case "skinning":
      return "skinning";
    case "all":
      return "all";
    default:
      return null;
  }
}

/**
 * Intel Arc GPUs (`vendorId === 0x8086`: Battlemage, Alchemist, Lunar Lake/UMA) default to
 * `"skinning"` for `LARP_DISPATCH_OVERLAP`; non-Intel GPUs always default to `"off"`.
 */
export function defaultDispatchOverlapForHardware(
  hw: HardwareInfo | null | undefined,
): DispatchOverlapMode {
  return hw?.vendorId === 0x8086 ? "skinning" : "off";
}

export function effectiveDispatchOverlap(
  launch: Pick<LaunchPrefs, "dispatchOverlap"> | null | undefined,
  hw: HardwareInfo | null | undefined,
): DispatchOverlapMode {
  if (hw?.vendorId !== 0x8086) {
    return "off";
  }
  return (
    normalizeDispatchOverlap(launch?.dispatchOverlap) ??
    defaultDispatchOverlapForHardware(hw)
  );
}

// ---------------------------------------------------------------------------
// Post-resolution Async Compute State & Intel GPU Veto (3C-39 / 3C-69)
// ---------------------------------------------------------------------------

export function isKnownIntelUmaDevice(vendorId: number, deviceId: number): boolean {
  return (
    vendorId === 0x8086 &&
    ((deviceId & 0xff00) === 0x7d00 || deviceId === 0x64a0 || deviceId === 0xb080)
  );
}

export function gpuVetoesAsyncCompute(hw: HardwareInfo | null | undefined): boolean {
  if (!hw) return true;
  return (
    hw.vendorId === 0 ||
    hw.vendor === "unknown" ||
    hw.vendorId === 0x8086 ||
    hw.vendor === "intel" ||
    Boolean(hw.isUma) ||
    isKnownIntelUmaDevice(hw.vendorId, hw.deviceId)
  );
}

export function isEnablingAsyncComputeValue(value: string): boolean {
  const low = value.trim().toLowerCase();
  return low === "1" || low === "on" || low === "true" || low === "yes" || low === "auto";
}

export interface EffectiveAsyncComputeState {
  requested: boolean;
  effective: boolean;
  vetoed: boolean;
  reason: string | null;
}

export function effectiveAsyncCompute(
  launch: Pick<LaunchPrefs, "customEnv"> | null | undefined,
  hw: HardwareInfo | null | undefined,
): EffectiveAsyncComputeState {
  const custom = launch?.customEnv ?? {};
  let rawAsync: string | null = null;
  let rawWorkers: string | null = null;
  for (const [k, v] of Object.entries(custom)) {
    const upper = k.trim().toUpperCase();
    if (upper === "LARP_ASYNC_COMPUTE_QUEUE") rawAsync = v;
    if (upper === "LARP_SUBRENDER_WORKERS") rawWorkers = v;
  }
  const requested = rawAsync != null && isEnablingAsyncComputeValue(rawAsync);
  if (!requested) {
    return { requested: false, effective: false, vetoed: false, reason: null };
  }
  if (gpuVetoesAsyncCompute(hw)) {
    const reason =
      !hw || hw.vendorId === 0 || hw.vendor === "unknown"
        ? "Unknown GPU adapter (fail-closed): async compute forced OFF."
        : hw.isUma || isKnownIntelUmaDevice(hw.vendorId, hw.deviceId)
          ? "Intel UMA / integrated GPU: async compute vetoed OFF."
          : "Intel Arc GPU: async compute vetoed OFF (B580 keeps 8 workers).";
    return { requested: true, effective: false, vetoed: true, reason };
  }
  const logicalCores = hw?.logicalCores ?? 0;
  if (logicalCores <= 0) {
    return {
      requested: true,
      effective: false,
      vetoed: true,
      reason: "Unknown CPU topology (logicalCores=0): async compute fails closed OFF.",
    };
  }
  const defaultWorkers = Math.min(8, Math.max(5, Math.floor(logicalCores / 2)));
  const parsedWorkers =
    rawWorkers != null && /^\d+$/.test(rawWorkers.trim())
      ? Math.min(8, Math.max(5, Number(rawWorkers.trim())))
      : defaultWorkers;
  if (parsedWorkers > 5) {
    return {
      requested: true,
      effective: false,
      vetoed: true,
      reason: `Async compute disabled when subrender workers (${parsedWorkers}) > 5.`,
    };
  }
  return { requested: true, effective: true, vetoed: false, reason: null };
}

// ---------------------------------------------------------------------------
// Typed Debug Variable Allowlist (3C-69 — mirrors src-tauri/src/debug_vars.rs)
// ---------------------------------------------------------------------------

export const MAX_SAFE_LIST_CUT = 192;

export const CUSTOM_ENV_PATH_DENYLIST = new Set([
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
]);

export const CUSTOM_ENV_TRAP_DENYLIST = new Set([
  "LARP_UAV_ORDER",
  "LARP_BARRIER_NARROW",
  "LARP_OPT_BUFFER_BARRIERS",
  "LARP_FAST_LEGACY_MUL",
  "LARP_KEEP_GRAPHICS_PIPELINES",
  "LARP_INTEL_NO_BUF_CLAMP",
  "LARP_WAVE_NO_S32_CS",
  "LARP_HOST_FLOAT",
]);

export const DENIED_TICK_SUFFIXES = new Set([
  "2628",
  "96F50",
  "WORLD",
  "63CD0",
  "CSCENE_B",
  "4DA0",
  "4DCD",
]);

type DebugVarSpec =
  | { kind: "bool"; aliasGroup?: string }
  | { kind: "int"; min: number; max: number; aliasGroup?: string }
  | { kind: "float"; min: number; max: number; aliasGroup?: string }
  | { kind: "enum"; values: readonly string[]; aliasGroup?: string }
  | { kind: "rt"; aliasGroup?: string }
  | { kind: "noLiveQuads"; aliasGroup?: string }
  | { kind: "asyncComputeQueue"; aliasGroup?: string }
  | { kind: "asciiToken"; aliasGroup?: string };

const BOOL_VALUES = new Set(["0", "1", "off", "on", "false", "true", "no", "yes"]);
const STRICT_DECIMAL_FLOAT_RE = /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/;

export const ALLOWED_DEBUG_VAR_SPECS: Readonly<Record<string, DebugVarSpec>> = {
  // GPU / Pipeline / Pacing
  LARP_RT: { kind: "rt" },
  LARP_LIST_CUT: { kind: "int", min: 1, max: MAX_SAFE_LIST_CUT },
  LARP_LIST_CUT_MESH: { kind: "int", min: 1, max: MAX_SAFE_LIST_CUT },
  LARP_NO_LIVE_QUADS: { kind: "noLiveQuads" },
  LARP_ASYNC_COMPUTE_QUEUE: { kind: "asyncComputeQueue" },
  LARP_DISPATCH_OVERLAP: {
    kind: "enum",
    values: ["0", "off", "false", "1", "on", "true", "skinning", "all"],
  },
  LARP_ONE_QUEUE: { kind: "bool" },
  LARP_COPY_ENGINE: { kind: "bool" },
  LARP_ALLOCATOR_PER_LIST: { kind: "bool" },
  LARP_DEFER_CACHED_COMPUTE: { kind: "bool" },
  LARP_DEFER_DISCARDS: { kind: "bool" },
  LARP_PIPELINE_BLOBS: {
    kind: "enum",
    values: ["0", "off", "false", "1", "on", "true", "compute", "all"],
  },
  LARP_PIPELINE_WAIT_MS: { kind: "int", min: 0, max: 60000 },
  LARP_PIPELINE_BLOBS_MEMORY_MB: { kind: "int", min: 0, max: 16384 },
  LARP_PIPELINE_TRIM: { kind: "bool" },
  LARP_KEEP_DRAWN_PIPELINES: { kind: "bool" },
  LARP_QUAD_PREWARM: { kind: "bool" },
  LARP_DEPTH_PLANE_WARM: { kind: "bool" },
  LARP_WARM_MANIFEST: {
    kind: "enum",
    values: ["0", "off", "false", "no", "1", "on", "true", "yes", "verify"],
  },
  LARP_SHADOW_RADIX: { kind: "bool" },
  LARP_WAIT_SPIN_US: { kind: "int", min: 0, max: 10000 },
  LARP_EVEN_PACING: { kind: "bool" },
  LARP_NO_TEARING: { kind: "bool" },
  LARP_CVV: { kind: "bool" },
  LARP_WEATHER_FIX: { kind: "bool" },
  LARP_MIP_BIAS: { kind: "float", min: -4, max: 4 },
  LARP_SAMPLER_LOD_BIAS2: { kind: "bool" },
  LARP_TEX_BLOCK_MB: { kind: "int", min: 16, max: 4096 },
  LARP_GEOMETRY_CHUNK_MB: { kind: "int", min: 16, max: 2048 },
  LARP_RT_POSITIONS_MB: { kind: "int", min: 16, max: 2048 },
  LARP_KEPT_MIPS_MB: { kind: "int", min: 0, max: 4096 },
  LARP_HOST_RAM_FLOOR_MB: { kind: "int", min: 0, max: 65536 },
  LARP_STREAM_RATE: { kind: "int", min: 1, max: 1000 },
  LARP_MAX_STEP_MS: { kind: "int", min: 1, max: 5000 },
  // CPU / Threading / Storage
  LARP_SUBRENDER_WORKERS: { kind: "int", min: 5, max: 8 },
  LARP_DSTORAGE_WORKERS: { kind: "int", min: 1, max: 32 },
  LARP_DSTORAGE_STAGING_MB: { kind: "int", min: 16, max: 2048 },
  LARP_DSTORAGE_CACHE_GB: { kind: "int", min: 0, max: 64 },
  LARP_CORES: { kind: "enum", values: ["fast", "ccd", "title", "free"] },
  LARP_DXC_JOBS: { kind: "int", min: 1, max: 64 },
  LARP_PRELOAD: { kind: "enum", values: ["0", "off", "false", "1", "on", "true", "all"] },
  LARP_PRELOAD_THREADS: { kind: "int", min: 1, max: 32 },
  // Display / Upscaler / Frame Gen / Overlay
  LARP_FRAME_RATE: { kind: "int", min: 30, max: 360 },
  LARP_UPSCALER: { kind: "enum", values: ["off", "none", "taa", "fsr", "xess", "dlss"] },
  LARP_UPSCALER_SCALE: { kind: "float", min: 0.25, max: 1.0 },
  LARP_SHARPENING: { kind: "float", min: 0.0, max: 1.0 },
  LARP_FRAME_GENERATION: {
    kind: "enum",
    values: ["0", "off", "false", "none", "1", "2x", "3x", "4x", "auto"],
  },
  LARP_FRAME_GENERATOR: {
    kind: "enum",
    values: ["auto", "off", "none", "fsr", "xess", "dlss"],
    aliasGroup: "fg_backend",
  },
  LARP_FG_BACKEND: {
    kind: "enum",
    values: ["auto", "off", "none", "fsr", "xess", "dlss"],
    aliasGroup: "fg_backend",
  },
  LARP_XESS_FG: { kind: "bool" },
  LARP_XEFG_STANDBY: { kind: "bool" },
  LARP_REFLEX: { kind: "enum", values: ["0", "off", "false", "1", "on", "true", "boost"] },
  LARP_ANTILAG2: { kind: "bool" },
  LARP_HDR: { kind: "bool" },
  LARP_DISPLAY_MODE: {
    kind: "enum",
    values: ["windowed", "borderless", "fullscreen", "exclusive"],
  },
  LARP_STRETCH: { kind: "bool" },
  LARP_PERF_OVERLAY: { kind: "bool" },
  LARP_NO_ADVISOR: { kind: "bool" },
  LARP_SKIP_INTRO: { kind: "bool" },
  LARP_SKIP_BINK: { kind: "bool" },
  LARP_LANGUAGE: { kind: "asciiToken" },
  LARP_RESOLUTION: { kind: "asciiToken" },
  // Controls / Input / Audio
  LARP_CONTROLS: { kind: "enum", values: ["auto", "mnk", "pad"] },
  LARP_PROMPTS: { kind: "enum", values: ["auto", "keys", "xbox", "ps", "ps5", "dualsense"] },
  LARP_DUALSENSE: { kind: "bool" },
  LARP_DS_TRIGGERS: { kind: "bool" },
  LARP_DS_TRIGGER_STRENGTH: { kind: "float", min: 0.0, max: 1.0 },
  LARP_DS_LIGHTBAR: { kind: "bool" },
  LARP_DS_HAPTICS: { kind: "bool" },
  LARP_DS_TOUCHPAD: { kind: "bool" },
  LARP_DS_TRIGGER_RUMBLE: { kind: "bool" },
  LARP_HAPTICS_GAIN_DB: { kind: "float", min: -40.0, max: 12.0 },
  LARP_MAP_MOUSE: { kind: "bool" },
  LARP_MOUSE_CAMERA: { kind: "bool" },
  LARP_FIRST_PERSON: { kind: "bool" },
  LARP_AUDIO_LOCK: { kind: "bool" },
  LARP_DSP_REVERB: { kind: "bool" },
  // Diagnostics / Logging / Profiling
  LARP_LOG: { kind: "asciiToken" },
  LARP_D3D12_DEBUG: { kind: "bool" },
  LARP_D3D12_DRED: { kind: "bool" },
  LARP_D3D12_GBV: { kind: "bool" },
  LARP_CARD_TIMES: { kind: "bool" },
  LARP_GPU_TIMING: { kind: "bool" },
  LARP_PIX: { kind: "bool" },
  LARP_PIX_MARKERS: { kind: "bool" },
  LARP_NAME_OBJECTS: { kind: "bool" },
  LARP_STALL_S: { kind: "int", min: 1, max: 600 },
  LARP_TITLE_WATCHDOG: { kind: "bool" },
  LARP_STACKS: { kind: "bool" },
  LARP_STACKS_AT_KILL: { kind: "bool" },
  LARP_TRACY_FINE: { kind: "bool" },
  LARP_TRACY_WAIT: { kind: "bool" },
  LARP_NO_MODS: { kind: "bool" },
};

function isAsciiOnly(s: string): boolean {
  for (let i = 0; i < s.length; i++) {
    if (s.charCodeAt(i) > 0x7f) return false;
  }
  return true;
}

function isDeniedTickKey(canonicalKey: string): boolean {
  if (!canonicalKey.startsWith("LARP_TICK_")) return false;
  const suffix = canonicalKey.slice("LARP_TICK_".length);
  return DENIED_TICK_SUFFIXES.has(suffix) || suffix.length > 0;
}

export interface CustomEnvParseResult {
  env: Record<string, string>;
  error: string | null;
  warnings: string[];
}

export function formatCustomEnvText(env: Record<string, string> | null | undefined): string {
  if (!env) return "";
  return Object.keys(env)
    .sort()
    .map((k) => `${k}=${env[k]}`)
    .join("\n");
}

/**
 * Single-quote escaping ONLY for human-readable command preview strings.
 * Process launch always passes explicit `argv` (never shell interpolation).
 */
export function escapeSingleQuoted(raw: string): string {
  const cleaned = raw.replace(/[\0\r\n]/g, "");
  return `'${cleaned.replaceAll("'", "'\\''")}'`;
}

export function parseAndValidateCustomEnvText(
  text: string,
  hw?: HardwareInfo | null,
): CustomEnvParseResult {
  const env: Record<string, string> = {};
  const warnings: string[] = [];
  const seenAliases = new Set<string>();
  const lines = text.split(/\r?\n/);

  for (let i = 0; i < lines.length; i++) {
    const rawLine = lines[i];
    if (rawLine.includes("\0") || rawLine.includes("\r")) {
      return {
        env: {},
        error: `Line ${i + 1}: NUL and stray CR characters are not allowed.`,
        warnings,
      };
    }
    const line = rawLine.trim();
    if (!line || line.startsWith("#") || line.startsWith(";")) {
      continue;
    }
    const eq = line.indexOf("=");
    if (eq < 0) {
      return {
        env: {},
        error: `Line ${i + 1}: expected KEY=VALUE format (e.g. LARP_CONTROLS=mnk).`,
        warnings,
      };
    }
    const rawKey = line.slice(0, eq).trim();
    const val = line.slice(eq + 1).trim();
    if (!rawKey) {
      return { env: {}, error: `Line ${i + 1}: env var key cannot be empty.`, warnings };
    }
    if (!isAsciiOnly(rawKey)) {
      return {
        env: {},
        error: `Line ${i + 1}: invalid env var '${rawKey}' (non-ASCII characters are not allowed).`,
        warnings,
      };
    }
    const key = rawKey.toUpperCase();
    if (key.startsWith("TEQUILA_")) {
      return {
        env: {},
        error: `Line ${i + 1}: '${key}' is rejected (TEQUILA_* prefixes are unsupported; use allowed LARP_* keys only).`,
        warnings,
      };
    }
    if (!/^LARP_[A-Z0-9_]+$/.test(key)) {
      return {
        env: {},
        error: `Line ${i + 1}: invalid env var '${rawKey}' (must be an allowlisted LARP_* key).`,
        warnings,
      };
    }
    if (!val) {
      return {
        env: {},
        error: `Line ${i + 1}: value for ${key} cannot be empty.`,
        warnings,
      };
    }
    if (!isAsciiOnly(val)) {
      return {
        env: {},
        error: `Line ${i + 1}: value for ${key} contains non-ASCII characters.`,
        warnings,
      };
    }
    if (isDeniedTickKey(key)) {
      return {
        env: {},
        error: `Line ${i + 1}: ${key} is explicitly disallowed (Astra Appendix A LARP_TICK_* key).`,
        warnings,
      };
    }
    if (CUSTOM_ENV_PATH_DENYLIST.has(key)) {
      return {
        env: {},
        error: `${key} is managed by the launcher and cannot be overridden here.`,
        warnings,
      };
    }
    if (CUSTOM_ENV_TRAP_DENYLIST.has(key)) {
      return {
        env: {},
        error: `${key} is blocked due to proven stability or rendering regressions.`,
        warnings,
      };
    }

    const spec = ALLOWED_DEBUG_VAR_SPECS[key];
    if (!spec) {
      return {
        env: {},
        error: `Line ${i + 1}: ${key} is not in the launcher's verified LARP_* debug variable allowlist.`,
        warnings,
      };
    }

    if (Object.prototype.hasOwnProperty.call(env, key)) {
      return {
        env: {},
        error: `Line ${i + 1}: duplicate debug variable '${key}' (keys are matched ASCII case-insensitively).`,
        warnings,
      };
    }
    if (spec.aliasGroup) {
      if (seenAliases.has(spec.aliasGroup)) {
        return {
          env: {},
          error: `Line ${i + 1}: conflicting alias '${key}' (another alias for '${spec.aliasGroup}' is already set).`,
          warnings,
        };
      }
      seenAliases.add(spec.aliasGroup);
    }

    const lowerVal = val.toLowerCase();
    let normalizedVal = val;

    switch (spec.kind) {
      case "bool":
        if (!BOOL_VALUES.has(lowerVal)) {
          return {
            env: {},
            error: `Line ${i + 1}: invalid value '${val}' for ${key} (expected 0/1/off/on/false/true/no/yes).`,
            warnings,
          };
        }
        normalizedVal = lowerVal;
        break;
      case "int": {
        if (!/^-?\d+$/.test(val)) {
          return {
            env: {},
            error: `Line ${i + 1}: invalid integer value '${val}' for ${key} (expected ${spec.min}..=${spec.max}).`,
            warnings,
          };
        }
        const parsed = Number(val);
        if (!Number.isSafeInteger(parsed) || parsed < spec.min || parsed > spec.max) {
          if (key === "LARP_LIST_CUT" || key === "LARP_LIST_CUT_MESH") {
            return {
              env: {},
              error: `${key}=${val} is blocked: must be an integer between ${spec.min} and ${spec.max} (Battlemage 64 KiB batch-buffer ceiling).`,
              warnings,
            };
          }
          return {
            env: {},
            error: `Line ${i + 1}: value ${val} for ${key} is outside allowed range (${spec.min}..=${spec.max}).`,
            warnings,
          };
        }
        if (key === "LARP_LIST_CUT") {
          warnings.push("LARP_LIST_CUT is an advanced A/B tuning override (capped at <= 192).");
        }
        normalizedVal = String(parsed);
        break;
      }
      case "float": {
        const parsed = STRICT_DECIMAL_FLOAT_RE.test(val) ? Number(val) : Number.NaN;
        if (!Number.isFinite(parsed) || parsed < spec.min || parsed > spec.max) {
          return {
            env: {},
            error: `Line ${i + 1}: value '${val}' for ${key} is outside allowed range (${spec.min}..=${spec.max}).`,
            warnings,
          };
        }
        break;
      }
      case "enum":
        if (!spec.values.includes(lowerVal)) {
          return {
            env: {},
            error: `Line ${i + 1}: invalid value '${val}' for ${key} (expected one of ${spec.values.join(", ")}).`,
            warnings,
          };
        }
        normalizedVal = lowerVal;
        break;
      case "rt":
        if (
          lowerVal === "0" ||
          lowerVal === "off" ||
          lowerVal === "false" ||
          lowerVal === "no" ||
          lowerVal === "none" ||
          lowerVal === "disabled"
        ) {
          return {
            env: {},
            error: "LARP_RT=off/0/false/no/none/disabled is blocked. Use the Lite RT toggle (LARP_RT=gi) instead.",
            warnings,
          };
        }
        if (!["gi", "full", "1", "on", "true"].includes(lowerVal)) {
          return {
            env: {},
            error: `Line ${i + 1}: invalid value '${val}' for LARP_RT (expected gi, full, 1, on, or true).`,
            warnings,
          };
        }
        normalizedVal = lowerVal;
        break;
      case "noLiveQuads":
        if (["all", "1", "on", "true", "yes"].includes(lowerVal)) {
          return {
            env: {},
            error: "LARP_NO_LIVE_QUADS=all is blocked due to proven Wave32/Xe2 regressions.",
            warnings,
          };
        }
        if (["none", "off", "0", "false", "no", "depth_only", "depth"].includes(lowerVal)) {
          normalizedVal = lowerVal;
        } else {
          const hashes = val
            .split(",")
            .map((s) => s.trim())
            .filter(Boolean);
          if (hashes.length === 0 || !hashes.every((h) => /^[0-9a-fA-F]{8}([0-9a-fA-F]{8})?$/.test(h))) {
            return {
              env: {},
              error: `Line ${i + 1}: invalid value '${val}' for LARP_NO_LIVE_QUADS (expected none, off, depth_only, or hex shader hashes).`,
              warnings,
            };
          }
          normalizedVal = hashes.map((h) => h.toLowerCase()).join(",");
        }
        break;
      case "asyncComputeQueue":
        if (["0", "off", "false", "no"].includes(lowerVal)) {
          normalizedVal = lowerVal;
        } else if (isEnablingAsyncComputeValue(lowerVal)) {
          if (hw == null || gpuVetoesAsyncCompute(hw)) {
            return {
              env: {},
              error: `LARP_ASYNC_COMPUTE_QUEUE=${val} is blocked on Intel/UMA/unknown GPUs (hardware compute queue is vetoed).`,
              warnings,
            };
          }
          normalizedVal = lowerVal;
        } else {
          return {
            env: {},
            error: `Line ${i + 1}: invalid value '${val}' for LARP_ASYNC_COMPUTE_QUEUE.`,
            warnings,
          };
        }
        break;
      case "asciiToken":
        if (val.length > 256 || /[;|&`$\x00-\x1f\x7f]/.test(val)) {
          return {
            env: {},
            error: `Line ${i + 1}: disallowed control or shell metacharacters in ${key}.`,
            warnings,
          };
        }
        break;
    }

    env[key] = normalizedVal;
  }

  return { env, error: null, warnings };
}

// ---------------------------------------------------------------------------
// Explicit Reset Scopes & Cancellation (3C-69)
// ---------------------------------------------------------------------------

export type ResetScope = "debugVars" | "launchPrefs" | "gameSettings";

export interface ScopedResetPlan {
  scope: ResetScope;
  applied: boolean;
  cancelled: boolean;
  nextLaunch: LaunchPrefs;
  touchesGameSettings: boolean;
}

export function applyLaunchPrefsReset(
  current: LaunchPrefs,
  scope: ResetScope,
  confirmed: boolean,
): ScopedResetPlan {
  const cloned: LaunchPrefs = {
    ...current,
    customEnv: { ...(current.customEnv ?? {}) },
  };
  if (!confirmed) {
    return {
      scope,
      applied: false,
      cancelled: true,
      nextLaunch: cloned,
      touchesGameSettings: false,
    };
  }
  switch (scope) {
    case "debugVars":
      return {
        scope,
        applied: true,
        cancelled: false,
        nextLaunch: { ...cloned, customEnv: {} },
        touchesGameSettings: false,
      };
    case "launchPrefs":
      return {
        scope,
        applied: true,
        cancelled: false,
        nextLaunch: {
          skipToIis: false,
          consoleOverride: null,
          streamBudgetOverride: null,
          cardBudgetOverride: null,
          liteRt: null,
          dispatchOverlap: null,
          customEnv: {},
        },
        touchesGameSettings: false,
      };
    case "gameSettings":
      return {
        scope,
        applied: true,
        cancelled: false,
        nextLaunch: cloned,
        touchesGameSettings: true,
      };
  }
}
