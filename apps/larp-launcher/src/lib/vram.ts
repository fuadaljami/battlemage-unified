/**
 * Shared dynamic DXGI VRAM estimation model used 1:1 by PlayPage and GraphicsPage.
 * Adapter capacity & OS/driver reserve derive directly from real DXGI `HardwareInfo`
 * (`localBudgetMb` / `vramMb`), while setting deltas provide consistent directional guidance.
 */

import type { HardwareInfo } from "../ipc-contract";

export type CostTier = "minimal" | "low" | "med" | "high" | "ultra";

export interface SettingImpactMeta {
  gpuCost: CostTier;
  cpuCost: CostTier;
  /** Approximate VRAM delta in MiB relative to baseline default/low for each raw value. */
  vramByValue: Record<string, number>;
  /** Optional relative GPU tier per raw value for Inspector Value Impact Matrix. */
  gpuByValue?: Record<string, CostTier>;
  /** Optional hardware advisory shown in the COD-MW Inspector. */
  b580Advisory?: string;
}

export const SETTING_IMPACT: Record<string, SettingImpactMeta> = {
  texture_detail: {
    gpuCost: "low",
    cpuCost: "low",
    vramByValue: { default: 1800, full: 1800, "1 level down": 950, "2 levels down": 350 },
    gpuByValue: { full: "low", "1 level down": "minimal", "2 levels down": "minimal" },
    b580Advisory: "Full textures fit cleanly on 12 GB B580 when Series S and RT Local Shadows stay Low.",
  },
  resolution: {
    gpuCost: "high",
    cpuCost: "minimal",
    vramByValue: {
      default: 240,
      "1280x720": 0,
      "1600x900": 120,
      "1920x1080": 240,
      "2560x1440": 520,
      "3840x2160": 1100,
    },
    gpuByValue: {
      "1280x720": "low",
      "1600x900": "low",
      "1920x1080": "med",
      "2560x1440": "high",
      "3840x2160": "ultra",
    },
    b580Advisory: "Set output resolution here before launching — live resize on 12 GB can trigger permanent 8–10 FPS WDDM paging until restart.",
  },
  upscaler: {
    gpuCost: "high",
    cpuCost: "low",
    vramByValue: { default: 80, off: 0, fsr: 80, xess: 120, dlss: 120 },
    b580Advisory: "XeSS 2.0 XMX delivers the sharpest image and best stability on Arc B580 when libxess.dll is installed.",
  },
  upscaler_mode: {
    gpuCost: "high",
    cpuCost: "minimal",
    vramByValue: {
      default: 60,
      "ultra performance": -80,
      performance: 0,
      balanced: 60,
      quality: 180,
      "ultra quality": 280,
      native: 420,
      dlaa: 420,
    },
    gpuByValue: {
      "ultra performance": "minimal",
      performance: "low",
      balanced: "med",
      quality: "high",
      "ultra quality": "high",
      native: "ultra",
      dlaa: "ultra",
    },
    b580Advisory: "Balanced is the recommended B580 12 GB sweet spot. Change upscaler mode before launching to avoid live resize paging.",
  },
  upscaler_sharpening: {
    gpuCost: "minimal",
    cpuCost: "minimal",
    vramByValue: { default: 0 },
  },
  frame_generation: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, off: 0, "2x": 380, "3x": 540, "4x": 700 },
    gpuByValue: { off: "minimal", "2x": "med", "3x": "high", "4x": "ultra" },
    b580Advisory: "XeSS-FG 2x uses ~380 MB extra VRAM; pair with libxell.dll for lowest input latency.",
  },
  frame_generator: {
    gpuCost: "minimal",
    cpuCost: "minimal",
    vramByValue: { default: 0, xess: 0, fsr: 0, dlss: 0 },
  },
  global_illumination_quality: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 320, low: 0, medium: 320, high: 640, ultra: 980 },
    gpuByValue: { low: "low", medium: "med", high: "high", ultra: "ultra" },
    b580Advisory: "Keep at Medium minimum on Intel Arc B580 — Low triggers RTGI lighting-flash regressions.",
  },
  lighting_quality: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 80, low: 0, medium: 80, high: 180, ultra: 280 },
  },
  directional_shadow_quality: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 0, low: 0, medium: 220, high: 460, ultra: 720 },
  },
  local_shadow_quality: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 160, high: 360, ultra: 580 },
    b580Advisory: "Low cuts local shadow atlas pressure in dense urban night scenes.",
  },
  shadow_soft_shadows: {
    gpuCost: "med",
    cpuCost: "minimal",
    vramByValue: { default: 0, low: 0, medium: 80, high: 180, ultra: 280 },
  },
  shadow_grass_shadows: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 60, high: 140, ultra: 220 },
  },
  rt_dynamic_shadows: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 0, off: 0, on: 480 },
    b580Advisory: "Recommended OFF in B580 12 GB Smooth — avoids heavy BVH/draw spikes during traffic flyovers.",
  },
  rt_directional_shadows: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 180, off: 0, low: 180, medium: 340, high: 520, ultra: 720 },
  },
  rt_local_shadows: {
    gpuCost: "ultra",
    cpuCost: "high",
    vramByValue: { default: 240, off: 0, low: 240, medium: 480, high: 760, ultra: 1080 },
    b580Advisory: "High/Ultra triggers major RT shadow cost on 12 GB GPUs; keep Low or Off.",
  },
  rt_lod_light_shadows: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 0, off: 0, on: 320 },
    b580Advisory: "OFF by default on B580 12 GB Smooth to stabilize distant-light frame pacing.",
  },
  reflection_quality: {
    gpuCost: "high",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 180, high: 380, ultra: 620 },
  },
  mirror_quality: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 120, high: 260, ultra: 400 },
  },
  volumetrics_quality: {
    gpuCost: "high",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 140, high: 280, ultra: 460 },
  },
  volumetrics_lighting_quality: {
    gpuCost: "med",
    cpuCost: "minimal",
    vramByValue: { default: 0, low: 0, medium: 100, high: 220, ultra: 360 },
  },
  water_quality: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 80, high: 160, ultra: 280 },
  },
  water_reflection_res_x: {
    gpuCost: "med",
    cpuCost: "minimal",
    vramByValue: { default: 0, "256": -40, "512": 0, "1024": 160, "2048": 440 },
  },
  water_reflection_res_y: {
    gpuCost: "low",
    cpuCost: "minimal",
    vramByValue: { default: 0, "128": -20, "256": 0, "512": 90, "1024": 240 },
  },
  hair_simulation_quality: {
    gpuCost: "med",
    cpuCost: "med",
    vramByValue: { default: 0, low: 0, medium: 60, high: 120, ultra: 200 },
  },
  subsurface_scatter_quality: {
    gpuCost: "low",
    cpuCost: "minimal",
    vramByValue: { default: 0, low: 0, medium: 40, high: 90, ultra: 150 },
  },
  particle_quality: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 50, high: 120, ultra: 220 },
  },
  decal_quality: {
    gpuCost: "low",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 60, high: 140, ultra: 240 },
  },
  tessellation: {
    gpuCost: "med",
    cpuCost: "low",
    vramByValue: { default: 0, low: 0, medium: 40, high: 110, ultra: 190 },
  },
  pom_quality: {
    gpuCost: "med",
    cpuCost: "minimal",
    vramByValue: { default: 0, low: 0, medium: 40, high: 100, ultra: 180 },
  },
  tree_quality: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 0, low: 0, medium: 120, high: 260, ultra: 420 },
  },
  grass_lod: {
    gpuCost: "high",
    cpuCost: "med",
    vramByValue: { default: 0, "0.25": -60, "0.5": 0, "0.75": 80, "1": 180, "1.5": 320 },
  },
  object_detail_distance: {
    gpuCost: "high",
    cpuCost: "high",
    vramByValue: { default: 0, "0.5": -120, "0.75": 0, "1": 160, "1.5": 360, "2": 620 },
  },
  keep_graphics_pipelines: {
    gpuCost: "minimal",
    cpuCost: "minimal",
    vramByValue: { default: 0, off: 0, on: 640 },
    b580Advisory: "Keep OFF by default on 12 GB GPUs to save ~640 MB of resident driver/PSO memory.",
  },
  stream_budget: {
    gpuCost: "minimal",
    cpuCost: "low",
    vramByValue: { default: 0 },
    b580Advisory: "Leave blank (Auto) on 12 GB Arc B580 so the engine uses its native 3,977 MB pool — avoid capping below the native pool.",
  },
};

export function getSettingImpact(key: string): SettingImpactMeta {
  return (
    SETTING_IMPACT[key] ?? {
      gpuCost: "low",
      cpuCost: "minimal",
      vramByValue: { default: 0 },
    }
  );
}

export function estimateSettingVramMb(key: string, rawValue: string | undefined): number {
  const meta = getSettingImpact(key);
  const v = (rawValue ?? "default").trim().toLowerCase();
  if (v in meta.vramByValue) return meta.vramByValue[v];
  return meta.vramByValue.default ?? 0;
}

export interface VramEstimate {
  adapterName: string;
  /** Physical dedicated VRAM (or UMA budget fallback) in MiB. */
  totalMb: number;
  /** Usable DXGI budget in MiB (or 90% safe budget if QueryVideoMemoryInfo unavailable). */
  budgetMb: number;
  /** Reserved OS/driver slice in MiB (`totalMb - budgetMb`). */
  reserveMb: number;
  /** Base engine + OS/D3D12 heaps in MiB. */
  baseMb: number;
  /** Estimated sum of active setting deltas in MiB. */
  settingsMb: number;
  /** Total estimated memory (`baseMb + settingsMb`). */
  estimatedMb: number;
  /** Percentage of `budgetMb` (`0..200`). */
  pctOfBudget: number;
  /** Status tone strictly derived from `<85%`, `85-95%`, `>95%`. */
  status: "ok" | "warn" | "over";
  headroomMb: number;
}

export function computeVramEstimate(
  hw: HardwareInfo | null,
  settings: Record<string, string>,
  layer: Record<string, string>,
  menu: Record<string, string>,
): VramEstimate {
  const rawVram = hw?.vramMb ?? 0;
  const rawBudget = hw?.localBudgetMb ?? 0;
  const isUma = Boolean(hw?.isUma);
  const totalMb = isUma
    ? rawBudget > 0
      ? rawBudget
      : hw?.totalRamMb
        ? Math.round(hw.totalRamMb * 0.5)
        : 12288
    : rawVram > 0
      ? rawVram
      : 12288;
  const budgetMb =
    rawBudget > 0 && rawBudget <= totalMb
      ? rawBudget
      : Math.round(totalMb * 0.9);
  const reserveMb = Math.max(0, totalMb - budgetMb);

  const consoleMode = (menu.console ?? "series-s").trim().toLowerCase();
  const baseMb = consoleMode === "series-x" ? 5200 : 4300;

  let settingsMb = 0;
  for (const key of Object.keys(SETTING_IMPACT)) {
    if (key === "keep_graphics_pipelines") {
      settingsMb += estimateSettingVramMb(key, layer[key] ?? "off");
    } else if (key === "stream_budget") {
      continue;
    } else {
      settingsMb += estimateSettingVramMb(key, settings[key]);
    }
  }
  const estimatedMb = Math.max(baseMb, baseMb + settingsMb);
  const pctOfBudget = budgetMb > 0 ? (estimatedMb / budgetMb) * 100 : 0;
  const status: "ok" | "warn" | "over" =
    pctOfBudget > 95 ? "over" : pctOfBudget >= 85 ? "warn" : "ok";

  return {
    adapterName: hw?.gpuName ?? "Adapter pending",
    totalMb,
    budgetMb,
    reserveMb,
    baseMb,
    settingsMb: Math.max(0, settingsMb),
    estimatedMb,
    pctOfBudget,
    status,
    headroomMb: budgetMb - estimatedMb,
  };
}

export function formatGb(mb: number): string {
  return `${(mb / 1024).toFixed(1)} GB`;
}

export function formatDeltaMb(mb: number): string {
  if (mb === 0) return "0 MB";
  return mb > 0 ? `+${mb} MB` : `${mb} MB`;
}
