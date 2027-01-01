import { useEffect, useMemo, useRef, useState } from "react";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  ChevronLeft,
  ChevronRight,
  Copy,
  Download,
  Info,
  RotateCcw,
  RotateCw,
  Search,
  Upload,
  X,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type PresetId, type SettingDto, type StartDto } from "../ipc-contract";
import { detectActivePreset, resolveConsoleProfile } from "../lib/presets";
import { errText, humanizeKey } from "../lib/format";
import { ESCAPE_PRIORITY } from "../lib/escapeLayer";
import { useEscapeLayer } from "../lib/useEscapeLayer";
import {
  computeVramEstimate,
  estimateSettingVramMb,
  formatDeltaMb,
  formatGb,
  getSettingImpact,
  type CostTier,
} from "../lib/vram";
import { Modal } from "../components/ui";

type TabId =
  | "essentials"
  | "display"
  | "lighting"
  | "shadows"
  | "world"
  | "water"
  | "advanced";

const TABS: { id: TabId; label: string }[] = [
  { id: "essentials", label: "Essentials (Top 15)" },
  { id: "display", label: "Display & Upscaling" },
  { id: "lighting", label: "Lighting & RT" },
  { id: "shadows", label: "Shadows & Fog" },
  { id: "world", label: "Textures & World" },
  { id: "water", label: "Water & Post-FX" },
  { id: "advanced", label: "Memory & Advanced" },
];

const ESSENTIALS_KEYS = [
  "resolution",
  "upscaler",
  "upscaler_mode",
  "upscaler_sharpening",
  "frame_generation",
  "frame_generator",
  "frame_rate",
  "texture_detail",
  "global_illumination_quality",
  "directional_shadow_quality",
  "local_shadow_quality",
  "rt_dynamic_shadows",
  "rt_local_shadows",
  "volumetrics_quality",
  "water_reflection_res_x",
];

const DISPLAY_KEYS = new Set([
  "resolution",
  "frame_rate",
  "sync_interval",
  "upscaler",
  "scaling_mode",
  "upscaler_mode",
  "upscaler_sharpening",
  "frame_generation",
  "frame_generator",
  "taa",
  "reflex",
  "antilag2",
  "hdr",
  "hdr_paper_white",
  "hdr_peak_nits",
  "gamma",
  "exposure",
]);

const LIGHTING_KEYS = new Set([
  "global_illumination_quality",
  "lighting_quality",
  "reflection_quality",
  "full_reflections",
  "mirror_quality",
  "rt_directional_shadows",
  "rt_local_shadows",
  "rt_dynamic_shadows",
  "rt_lod_light_shadows",
  "subsurface_scatter_quality",
]);

const SHADOW_KEYS = new Set([
  "directional_shadow_quality",
  "sun_shadow_sharpness",
  "local_shadow_quality",
  "shadow_soft_shadows",
  "shadow_grass_shadows",
  "shadow_long_shadows",
  "shadow_particle_shadows",
  "volumetrics_quality",
  "volumetrics_lighting_quality",
  "volumetrics_raymarch_resolution_unclamped",
]);

const WORLD_KEYS = new Set([
  "texture_detail",
  "tessellation",
  "pom_quality",
  "grass_lod",
  "object_detail_distance",
  "tree_quality",
  "particle_quality",
  "decal_quality",
  "hair_simulation_quality",
]);

const WATER_KEYS = new Set([
  "water_quality",
  "water_lighting_quality",
  "water_reflection_res_x",
  "water_reflection_res_y",
  "water_reflection_ssr",
  "fov_third_on_foot",
  "fov_third_vehicle",
  "fov_first_on_foot",
  "fov_first_vehicle",
  "first_person",
  "vignette",
  "film_grain",
  "lens_flares",
  "depth_of_field",
  "heat_haze",
  "motion_blur",
  "motion_blur_limit",
  "motion_blur_scale",
]);

const DEAD_START_KEYS = new Set(["panel_shown", "graphics_preset"]);

const PRESETS: { id: PresetId; label: string }[] = [
  { id: "b580Smooth", label: "B580 12 GB Smooth" },
  { id: "recommended", label: "Recommended (This PC)" },
  { id: "seriesS", label: "Series S (Console Parity)" },
  { id: "seriesX", label: "Series X / PS5 (Console Parity)" },
  { id: "ps5Pro", label: "PS5 Pro (High RT · 12 GB+)" },
  { id: "low", label: "Low" },
  { id: "medium", label: "Medium" },
  { id: "high", label: "High" },
  { id: "ultra", label: "Ultra (16 GB+ warning)" },
];

const CONSOLE_PRESET_BUTTONS: { id: PresetId; label: string; hint: string }[] = [
  { id: "seriesS", label: "Series S", hint: "Xbox Series S parity (Balanced scaling, 120 FPS cap)" },
  { id: "seriesX", label: "Series X / PS5", hint: "Xbox Series X / PS5 parity (Quality scaling, 120 FPS cap)" },
  { id: "ps5Pro", label: "PS5 Pro", hint: "PS5 Pro high-RT/shadow/water/texture parity (12 GB+ VRAM recommended)" },
];

type EntryKind = "setting" | "start" | "layer";

interface UnifiedRow {
  key: string;
  label: string;
  about: string;
  kind: EntryKind;
  choices: { value: string; label: string }[];
  defaultValue: string;
  whenKind: "now" | "reset" | "start";
  noReader: boolean;
  settingDto?: SettingDto;
  startDto?: StartDto;
}

function tierLevel(t: CostTier): number {
  switch (t) {
    case "minimal":
      return 1;
    case "low":
      return 2;
    case "med":
      return 3;
    case "high":
      return 4;
    case "ultra":
      return 5;
  }
}

function tierLabel(t: CostTier): string {
  switch (t) {
    case "minimal":
      return "Min";
    case "low":
      return "Low";
    case "med":
      return "Med";
    case "high":
      return "High";
    case "ultra":
      return "Ultra";
  }
}

function tierColor(t: CostTier): string {
  switch (t) {
    case "minimal":
    case "low":
      return "var(--ok)";
    case "med":
      return "var(--info)";
    case "high":
      return "var(--warn)";
    case "ultra":
      return "var(--danger)";
  }
}

function sanitizeSettingAbout(key: string, about: string): string {
  const cleaned = about.replace(/no control of its reaches it/gi, "not exposed in the in-game menu");
  if (
    key === "global_illumination_quality" &&
    (!cleaned.trim() || /^quality of the global illumination\.?$/i.test(cleaned.trim()))
  ) {
    return "Controls indirect bounce lighting and diffuse probe quality across outdoor and interior scenes. Keep at Medium or higher on Arc B580 to avoid lighting flash artifacts.";
  }
  return cleaned || "Engine-controlled graphics option.";
}

const BUDGET_KEYS = new Set(["stream_budget", "card_budget"]);
const BUDGET_MIN_MIB = 512;
const BUDGET_MAX_MIB = 65536;

function isBudgetKey(key: string): boolean {
  return BUDGET_KEYS.has(key);
}

function parseBudgetMib(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed || !/^\d+$/.test(trimmed)) return null;
  const n = Number(trimmed);
  return Number.isSafeInteger(n) && n > 0 ? n : null;
}

function formatBudgetMibLabel(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "0" || trimmed.toLowerCase() === "auto" || trimmed.toLowerCase() === "default") {
    return "Auto";
  }
  const n = parseBudgetMib(trimmed);
  return n !== null ? `${n} MB` : trimmed;
}

function formatMenuChoiceLabel(key: string, value: string): string {
  const raw = value.trim();
  const lower = raw.toLowerCase();
  if (!raw) return "Auto";
  if (isBudgetKey(key)) {
    return formatBudgetMibLabel(raw);
  }
  if (key === "fg_backend") {
    if (lower === "ngx") return "Vendor (NGX)";
    if (lower === "streamline") return "Streamline";
    if (lower === "default" || lower === "auto") return "Auto (Default)";
  }
  if (key === "advisor" || key === "stretch" || key === "mfg_unlocker") {
    if (lower === "0") return "Off";
    if (lower === "1") return "On";
  }
  if (lower === "0" || lower === "off") return "Off";
  if (lower === "1" || lower === "on") return "On";
  return humanizeKey(raw);
}

function formatDefaultLabel(defaultValue: string): string {
  const trimmed = defaultValue.trim();
  if (!trimmed || trimmed.toLowerCase() === "default") return "Auto";
  return trimmed;
}

const INTEL_ARC_CLAMPED_LOW_KEYS = new Set(["shadow_soft_shadows", "tree_quality"]);
const RT_LOCAL_SHADOWS_WARNING =
  "Known engine bug: booting with RT local shadows above Low causes blocky night shadows (even on RTX 5080). Keep Low.";

function isSettingAboveLow(val: string): boolean {
  const norm = val.trim().toLowerCase();
  return Boolean(norm && norm !== "low" && norm !== "off" && norm !== "0" && norm !== "default");
}

export default function GraphicsPage() {
  const ctx = useLauncher();
  const isIntelGpu = ctx.hardware?.vendorId === 0x8086;
  const [activeTab, setActiveTab] = useState<TabId>("essentials");
  const [selectedPreset, setSelectedPreset] = useState<PresetId>("b580Smooth");
  const [filterText, setFilterText] = useState("");
  const [showUnused, setShowUnused] = useState(false);
  const [resizeHintDismissed, setResizeHintDismissed] = useState(false);
  const [selectedKey, setSelectedKey] = useState<string>("global_illumination_quality");
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [diffModalOpen, setDiffModalOpen] = useState(false);

  // Local staged drafts for COD-MW live preview before Apply to settings.ini
  const [draftSettings, setDraftSettings] = useState<Record<string, string>>({});
  const [draftLayer, setDraftLayer] = useState<Record<string, string>>({});
  const [draftMenu, setDraftMenu] = useState<Record<string, string>>({});
  const [applying, setApplying] = useState(false);

  const listRef = useRef<HTMLDivElement>(null);
  const scrollByTabRef = useRef<Record<string, number>>({});

  // Build unified rows covering ALL 76 active + 5 unused settings + layer keys + graphics starts
  const allRows = useMemo<UnifiedRow[]>(() => {
    const out: UnifiedRow[] = [];
    for (const s of ctx.schema?.settings ?? []) {
      const savedLower = (ctx.snap?.settings[s.key] ?? "").trim().toLowerCase();
      const hideDittoChoice =
        (s.key === "upscaler" || s.key === "frame_generator") && savedLower !== "dittosr";
      const filteredChoices = hideDittoChoice
        ? s.choices.filter((c) => c.text.trim().toLowerCase() !== "dittosr")
        : s.choices;
      const choices = s.choices.length
        ? [{ value: "default", label: "Default" }, ...filteredChoices.map((c) => ({ value: c.text, label: c.text }))]
        : [{ value: "default", label: "Default" }, { value: "off", label: "Off" }, { value: "on", label: "On" }];
      out.push({
        key: s.key,
        label: s.label || humanizeKey(s.key),
        about: sanitizeSettingAbout(s.key, s.about || ""),
        kind: "setting",
        choices,
        defaultValue: s.defaultValue ?? "default",
        whenKind: s.when.kind,
        noReader: s.noReader,
        settingDto: s,
      });
    }
    // Layer keys (`keep_graphics_pipelines`, `pipeline_cache_dir`)
    out.push({
      key: "keep_graphics_pipelines",
      label: "Keep Graphics Pipelines",
      about: "Retains driver pipeline objects in resident memory after creation. Leave OFF by default on 12 GB GPUs to save ~640 MB VRAM.",
      kind: "layer",
      choices: [
        { value: "off", label: "Off" },
        { value: "on", label: "On" },
      ],
      defaultValue: "off",
      whenKind: "start",
      noReader: false,
    });
    // Key menu_style starts (`console`, `stream_budget`)
    const menuKeys = new Set(["console", "stream_budget", "card_budget", "display_mode", "stretch", "fg_backend", "perf_overlay", "advisor"]);
    for (const st of ctx.schema?.starts ?? []) {
      if (DEAD_START_KEYS.has(st.key) || st.store !== "menu" || !menuKeys.has(st.key)) continue;
      out.push({
        key: st.key,
        label: humanizeKey(st.key),
        about: st.key === "stream_budget"
          ? "Texture streaming memory pool (MiB). Leave blank (Auto) on 12 GB Arc B580 for the native 3,977 MB pool."
          : st.key === "console"
            ? "Target console hardware profile (Series S recommended on 12 GB GPUs for VRAM headroom)."
            : "Launcher/runtime startup option stored in menu_style.ini.",
        kind: "start",
        choices: st.values.length
          ? st.values.map((v) => ({ value: v.value, label: formatMenuChoiceLabel(st.key, v.value) }))
          : [{ value: "", label: "Auto" }],
        defaultValue: st.defaultValue,
        whenKind: "start",
        noReader: false,
        startDto: st,
      });
    }
    return out;
  }, [ctx.schema, ctx.snap?.settings]);

  const rowByKey = useMemo(() => {
    const m = new Map<string, UnifiedRow>();
    allRows.forEach((r) => m.set(r.key, r));
    return m;
  }, [allRows]);

  const unusedRows = useMemo(() => allRows.filter((r) => r.noReader), [allRows]);

  const savedValueFor = (row: UnifiedRow): string => {
    if (row.kind === "layer") return (ctx.snap?.layer[row.key] ?? row.defaultValue).trim();
    if (row.kind === "start") return (ctx.snap?.menu[row.key] ?? row.defaultValue).trim();
    return (ctx.snap?.settings[row.key] ?? "default").trim();
  };

  const effectiveValueFor = (row: UnifiedRow): string => {
    if (row.kind === "layer" && row.key in draftLayer) return draftLayer[row.key];
    if (row.kind === "start" && row.key in draftMenu) return draftMenu[row.key];
    if (row.kind === "setting" && row.key in draftSettings) return draftSettings[row.key];
    return savedValueFor(row);
  };

  const stageValue = (row: UnifiedRow, nextVal: string) => {
    if (ctx.hardLocked || row.noReader) return;
    const saved = savedValueFor(row);
    const same = nextVal === saved;
    if (row.kind === "layer") {
      setDraftLayer((prev) => {
        const copy = { ...prev };
        if (same) delete copy[row.key];
        else copy[row.key] = nextVal;
        return copy;
      });
    } else if (row.kind === "start") {
      setDraftMenu((prev) => {
        const copy = { ...prev };
        if (same) delete copy[row.key];
        else copy[row.key] = nextVal;
        return copy;
      });
    } else {
      setDraftSettings((prev) => {
        const copy = { ...prev };
        if (same) delete copy[row.key];
        else copy[row.key] = nextVal;
        return copy;
      });
    }
  };

  const dirtyEntries = useMemo(() => {
    const rows: { row: UnifiedRow; from: string; to: string }[] = [];
    for (const [k, to] of Object.entries(draftSettings)) {
      const r = rowByKey.get(k);
      if (r) rows.push({ row: r, from: savedValueFor(r), to });
    }
    for (const [k, to] of Object.entries(draftLayer)) {
      const r = rowByKey.get(k);
      if (r) rows.push({ row: r, from: savedValueFor(r), to });
    }
    for (const [k, to] of Object.entries(draftMenu)) {
      const r = rowByKey.get(k);
      if (r) rows.push({ row: r, from: savedValueFor(r), to });
    }
    return rows;
  }, [draftSettings, draftLayer, draftMenu, rowByKey, ctx.snap]);

  const dirtyCount = dirtyEntries.length;
  const restartRequiredCount = dirtyEntries.filter((e) => e.row.whenKind !== "now").length;

  const discardDrafts = () => {
    setDraftSettings({});
    setDraftLayer({});
    setDraftMenu({});
  };

  const applyDrafts = async () => {
    if (dirtyCount === 0 || ctx.hardLocked) return;
    setApplying(true);
    try {
      await ctx.patch({
        settings: Object.keys(draftSettings).length ? draftSettings : undefined,
        layer: Object.keys(draftLayer).length ? draftLayer : undefined,
        menu: Object.keys(draftMenu).length ? draftMenu : undefined,
      });
      discardDrafts();
      ctx.notify(
        ctx.running
          ? `Applied ${dirtyCount} change(s) to settings.ini — restart the game to apply (use F10 for live changes).`
          : `Applied ${dirtyCount} change(s) to settings.ini.`
      );
    } catch (e) {
      ctx.notify(`Apply failed: ${errText(e)}`);
    } finally {
      setApplying(false);
    }
  };

  const applyDraftsRef = useRef(applyDrafts);
  applyDraftsRef.current = applyDrafts;

  // Ctrl+S applies staged drafts immediately and always suppresses webview Save-Page
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        if (dirtyCount > 0 && !applying && !ctx.hardLocked) {
          void applyDraftsRef.current();
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [dirtyCount, applying, ctx.hardLocked]);

  // Auto-close inspector drawer when resizing back to desktop (>= 1024px)
  useEffect(() => {
    const onResize = () => {
      if (window.innerWidth >= 1024) setDrawerOpen(false);
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  // Close inspector drawer & pending-changes modal via unified single-layer Escape coordinator
  useEscapeLayer(
    "graphics-inspector-drawer",
    drawerOpen,
    () => setDrawerOpen(false),
    ESCAPE_PRIORITY.POPOVER,
  );
  useEscapeLayer(
    "graphics-diff-modal",
    diffModalOpen,
    () => setDiffModalOpen(false),
    ESCAPE_PRIORITY.DIALOG,
  );

  // Live merged VRAM estimation (reflects unsaved drafts immediately!)
  const liveSettings = useMemo(() => ({ ...(ctx.snap?.settings ?? {}), ...draftSettings }), [ctx.snap, draftSettings]);
  const liveLayer = useMemo(() => ({ ...(ctx.snap?.layer ?? {}), ...draftLayer }), [ctx.snap, draftLayer]);
  const liveMenu = useMemo(() => ({ ...(ctx.snap?.menu ?? {}), ...draftMenu }), [ctx.snap, draftMenu]);
  const vram = useMemo(
    () => computeVramEstimate(ctx.hardware, liveSettings, liveLayer, liveMenu),
    [ctx.hardware, liveSettings, liveLayer, liveMenu],
  );

  // Jump request handler (from Command Palette / Graphics Tools link)
  useEffect(() => {
    const req = ctx.jumpRequest;
    if (!req || req.page !== "graphics") return;
    const hit = rowByKey.get(req.key);
    if (hit) {
      setSelectedKey(hit.key);
      if (hit.kind === "layer" || hit.key === "stream_budget") setActiveTab("advanced");
      else if (DISPLAY_KEYS.has(hit.key)) setActiveTab("display");
      else if (LIGHTING_KEYS.has(hit.key)) setActiveTab("lighting");
      else if (SHADOW_KEYS.has(hit.key)) setActiveTab("shadows");
      else if (WORLD_KEYS.has(hit.key)) setActiveTab("world");
      else if (WATER_KEYS.has(hit.key)) setActiveTab("water");
      else setActiveTab("advanced");
    }
    window.requestAnimationFrame(() => {
      const el = document.getElementById(`gfx-row-${req.key}`);
      el?.scrollIntoView({ block: "center" });
      ctx.clearJumpRequest();
    });
  }, [ctx.jumpRequest, rowByKey, ctx]);

  const rowsForTab = (tab: TabId): UnifiedRow[] => {
    const active = allRows.filter((r) => !r.noReader);
    if (tab === "essentials") {
      return ESSENTIALS_KEYS.map((k) => rowByKey.get(k)).filter(
        (r): r is UnifiedRow => Boolean(r && !r.noReader),
      );
    }
    if (tab === "display") return active.filter((r) => DISPLAY_KEYS.has(r.key));
    if (tab === "lighting") return active.filter((r) => LIGHTING_KEYS.has(r.key));
    if (tab === "shadows") return active.filter((r) => SHADOW_KEYS.has(r.key));
    if (tab === "world") return active.filter((r) => WORLD_KEYS.has(r.key));
    if (tab === "water") return active.filter((r) => WATER_KEYS.has(r.key));
    return active.filter(
      (r) =>
        !DISPLAY_KEYS.has(r.key) &&
        !LIGHTING_KEYS.has(r.key) &&
        !SHADOW_KEYS.has(r.key) &&
        !WORLD_KEYS.has(r.key) &&
        !WATER_KEYS.has(r.key),
    );
  };

  // Filter rows per tab (or search across all active keys when filterText is non-empty!)
  const visibleRows = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    const active = allRows.filter((r) => !r.noReader);
    if (q) {
      const pool = showUnused ? allRows : active;
      return pool.filter(
        (r) =>
          r.label.toLowerCase().includes(q) ||
          r.key.toLowerCase().includes(q) ||
          r.about.toLowerCase().includes(q),
      );
    }
    return rowsForTab(activeTab);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeTab, allRows, filterText, rowByKey, showUnused]);

  const activeSettingCount = allRows.filter((r) => r.kind === "setting" && !r.noReader).length;

  const switchTab = (next: TabId) => {
    if (listRef.current) {
      scrollByTabRef.current[activeTab] = listRef.current.scrollTop;
    }
    setActiveTab(next);
    const nextRows = rowsForTab(next);
    if (nextRows.length > 0) setSelectedKey(nextRows[0].key);
    window.requestAnimationFrame(() => {
      if (listRef.current) {
        listRef.current.scrollTop = scrollByTabRef.current[next] ?? 0;
      }
    });
  };

  const inspectKey = selectedKey;
  const inspectedRow = rowByKey.get(inspectKey) ?? visibleRows[0] ?? null;

  const activePreset = useMemo<PresetId | "custom">(() => {
    const consoleProfile = resolveConsoleProfile(
      ctx.state?.launch.consoleOverride,
      ctx.snap?.menu.console,
    );
    return detectActivePreset(ctx.snap?.settings, consoleProfile);
  }, [ctx.snap, ctx.state?.launch.consoleOverride]);

  const effectiveGpuVramMb = useMemo(() => {
    const hw = ctx.hardware;
    if (!hw) return 0;
    if (hw.isUma) {
      const budget = hw.localBudgetMb ?? 0;
      return budget > 0 ? budget : Math.floor((hw.totalRamMb ?? 0) / 2);
    }
    return hw.vramMb ?? 0;
  }, [ctx.hardware]);
  const ps5ProLowVram = effectiveGpuVramMb > 0 && effectiveGpuVramMb < 10_240;

  const moveSelection = (dir: -1 | 1) => {
    if (visibleRows.length === 0) return;
    const curIdx = visibleRows.findIndex((r) => r.key === selectedKey);
    const nextIdx =
      curIdx < 0
        ? 0
        : Math.max(0, Math.min(visibleRows.length - 1, curIdx + dir));
    const nextKey = visibleRows[nextIdx].key;
    setSelectedKey(nextKey);
    window.requestAnimationFrame(() => {
      const el = document.getElementById(`gfx-row-${nextKey}`);
      el?.focus();
      el?.scrollIntoView({ block: "nearest" });
    });
  };
  const inspectedVal = inspectedRow ? effectiveValueFor(inspectedRow) : "default";
  const inspectedDeltaMb = inspectedRow ? Math.max(0, estimateSettingVramMb(inspectedRow.key, inspectedVal)) : 0;

  // Stacked VRAM bar percentages against physical adapter capacity
  const basePct = Math.min(100, (vram.baseMb / vram.totalMb) * 100);
  const settingsNoDeltaMb = Math.max(0, vram.settingsMb - inspectedDeltaMb);
  const settingsPct = Math.min(100 - basePct, (settingsNoDeltaMb / vram.totalMb) * 100);
  const deltaPct = Math.min(100 - basePct - settingsPct, (inspectedDeltaMb / vram.totalMb) * 100);
  const reservePct = Math.min(35, (vram.reserveMb / vram.totalMb) * 100);
  const capTickPct = Math.min(100, (vram.budgetMb / vram.totalMb) * 100);
  const barFillColor =
    vram.status === "over" ? "var(--danger)" : vram.status === "warn" ? "var(--warn)" : "var(--ok)";

  const exportIni = async () => {
    try {
      const dest = await saveDialog({
        defaultPath: "settings.ini",
        filters: [{ name: "INI", extensions: ["ini"] }],
      });
      if (!dest) return;
      await ipc.exportSettingsIni(dest);
      ctx.notify(`Exported settings.ini to ${dest}`);
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const importIni = async () => {
    try {
      const src = await openDialog({
        multiple: false,
        filters: [{ name: "INI", extensions: ["ini"] }],
      });
      if (!src || Array.isArray(src)) return;
      const res = await ipc.importSettingsIni(src);
      ctx.notify(
        res.warnings.length
          ? `Imported settings.ini (${res.warnings.length} warning(s)).`
          : "Imported settings.ini cleanly.",
      );
      await ctx.refreshBootstrap();
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  return (
    <div className="flex flex-col h-full min-h-0 gap-2.5 overflow-hidden">
      {/* Compact Header Row (~110px reclaimed vs Stitch v1!) */}
      <div className="flex items-center justify-between gap-2.5 flex-none flex-wrap">
        <div className="flex items-center gap-2.5 min-w-0 flex-wrap">
          <h1 className="text-[20px] font-bold tracking-tight flex-none">Graphics</h1>

          <div className="flex items-center gap-1.5 flex-none">
            <select
              className="l-select !min-h-[30px] !py-0.5 text-[12px] font-medium"
              aria-label="Graphics preset"
              value={selectedPreset}
              disabled={ctx.disabled}
              onChange={(e) => setSelectedPreset(e.target.value as PresetId)}
            >
              {PRESETS.map((p) => (
                <option key={p.id} value={p.id}>
                  Preset: {p.label}
                </option>
              ))}
            </select>
            <button
              type="button"
              className={`l-btn !min-h-[30px] !py-0.5 text-[12px] ${selectedPreset !== activePreset ? "l-btn-primary" : ""}`}
              disabled={ctx.disabled}
              onClick={() => void ctx.openPreset(selectedPreset)}
            >
              Apply
            </button>
          </div>

          <div className="flex items-center gap-1 flex-none" role="group" aria-label="Console presets">
            {CONSOLE_PRESET_BUTTONS.map((cp) => {
              const isCurrent = activePreset === cp.id;
              const isPs5Warn = cp.id === "ps5Pro" && ps5ProLowVram;
              return (
                <button
                  key={cp.id}
                  type="button"
                  disabled={ctx.disabled}
                  title={
                    isPs5Warn
                      ? `${cp.hint} — GPU reports ${formatGb(effectiveGpuVramMb)} (< 10 GB VRAM warning)`
                      : cp.hint
                  }
                  onClick={() => {
                    setSelectedPreset(cp.id);
                    void ctx.openPreset(cp.id);
                  }}
                  className="l-btn !min-h-[28px] !py-0 !px-2 text-[11.5px]"
                  style={
                    isCurrent
                      ? {
                          background: "var(--accent-soft)",
                          borderColor: "var(--accent-line)",
                          color: "var(--accent-2)",
                        }
                      : undefined
                  }
                >
                  <span>{cp.label}</span>
                  {isPs5Warn && (
                    <AlertTriangle size={11} style={{ color: "var(--warn)" }} aria-label="Low VRAM warning" />
                  )}
                </button>
              );
            })}
          </div>

          <div className="relative flex items-center">
            <Search size={13} className="absolute left-2.5 pointer-events-none" style={{ color: "var(--text-faint)" }} />
            <input
              type="text"
              className="l-input !min-h-[30px] !py-0.5 !pl-7 !pr-7 w-[205px] text-[12px]"
              placeholder={activeSettingCount > 0 ? `Filter ${activeSettingCount} settings…` : "Filter settings…"}
              aria-label="Filter graphics settings"
              value={filterText}
              onChange={(e) => setFilterText(e.target.value)}
            />
            {filterText && (
              <button
                type="button"
                aria-label="Clear filter"
                onClick={() => setFilterText("")}
                className="absolute right-2 cursor-pointer"
                style={{ color: "var(--text-faint)" }}
              >
                <X size={13} />
              </button>
            )}
          </div>
          {filterText && (
            <span className="mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>
              {visibleRows.length} match(es)
            </span>
          )}
        </div>

        <div className="flex items-center gap-1.5 flex-none">
          <button type="button" className="l-btn !min-h-[30px] !py-0.5 text-[12px]" onClick={() => void importIni()}>
            <Upload size={12} /> Import
          </button>
          <button type="button" className="l-btn !min-h-[30px] !py-0.5 text-[12px]" onClick={() => void exportIni()}>
            <Download size={12} /> Export
          </button>
          <span className="lg:hidden">
            <button
              type="button"
              className="l-btn !min-h-[30px] !py-0.5 text-[12px]"
              onClick={() => setDrawerOpen((o) => !o)}
            >
              Inspector
            </button>
          </span>
        </div>
      </div>

      {/* Non-blocking PS5 Pro low-VRAM advisory when GPU < 10 GB */}
      {selectedPreset === "ps5Pro" && ps5ProLowVram && (
        <div
          className="flex-none flex items-center gap-2 px-3 py-1.5 rounded-md text-[11.5px]"
          style={{
            background: "var(--warn-soft)",
            border: "var(--border-width) solid var(--warn-line)",
            color: "var(--warn)",
          }}
        >
          <AlertTriangle size={13} className="flex-none" />
          <span>
            PS5 Pro targets 12 GB+ VRAM (high RT, shadows, water &amp; textures). Detected {formatGb(effectiveGpuVramMb)} — you can still apply it, or use Series S / B580 Smooth for extra VRAM headroom.
          </span>
        </div>
      )}

      {/* Pinned 52px Single-Row Stacked Dynamic VRAM Budget Bar */}
      <section
        aria-label="Estimated VRAM Budget"
        className="flex-none rounded-lg px-3.5 py-2 flex flex-col gap-1.5"
        style={{
          background: "var(--bg-low)",
          border: "var(--border-width) solid var(--border-subtle)",
        }}
      >
        <div className="flex items-center justify-between gap-3 text-[11.5px] flex-wrap">
          <div className="flex items-center gap-2 min-w-0">
            <span className="mono-sm font-semibold truncate">
              Est. VRAM: {formatGb(vram.estimatedMb)} / {formatGb(vram.budgetMb)} budget
            </span>
            <span className="mono-sm text-[10.5px] truncate hidden sm:inline" style={{ color: "var(--text-faint)" }}>
              ({vram.adapterName})
            </span>
            {vram.status === "over" && (
              <span className="l-badge text-[10px]" style={{ color: "var(--danger)", borderColor: "var(--danger-line)", background: "var(--danger-soft)" }}>
                Over budget
              </span>
            )}
          </div>

          <div className="flex items-center gap-3 mono-sm text-[10.5px] flex-none" style={{ color: "var(--text-muted)" }}>
            <span className="inline-flex items-center gap-1">
              <span className="w-2 h-2 rounded-xs" style={{ background: barFillColor }} />
              Base+Settings
            </span>
            {inspectedDeltaMb > 0 && (
              <span className="inline-flex items-center gap-1" style={{ color: "var(--accent-2)" }}>
                <span className="w-2 h-2 rounded-xs" style={{ background: "var(--accent)" }} />
                Selected (+{inspectedDeltaMb} MB)
              </span>
            )}
            <span className="inline-flex items-center gap-1 hidden md:inline-flex">
              <span className="w-3 h-2 rounded-xs l-hatch" style={{ border: "1px solid var(--border-default)" }} />
              OS Reserve
            </span>
            <span
              className="font-semibold"
              style={{ color: vram.status === "over" ? "var(--danger)" : vram.status === "warn" ? "var(--warn)" : "var(--ok)" }}
            >
              {vram.headroomMb >= 0 ? `${formatGb(vram.headroomMb)} free` : `${formatGb(Math.abs(vram.headroomMb))} over`}
            </span>
          </div>
        </div>

        <div className="relative h-2.5 w-full rounded-full overflow-hidden flex" style={{ background: "var(--bg-high)" }}>
          <div style={{ width: `${basePct + settingsPct}%`, background: barFillColor }} className="h-full transition-all duration-150" />
          {deltaPct > 0 && (
            <div style={{ width: `${deltaPct}%`, background: "var(--accent)" }} className="h-full transition-all duration-150" />
          )}
          <div className="flex-1" />
          {reservePct > 0 && (
            <div style={{ width: `${reservePct}%` }} className="h-full l-hatch border-l border-[var(--border-default)]" />
          )}
          <div
            style={{ left: `${capTickPct}%` }}
            className="absolute top-0 bottom-0 w-[1.5px] bg-white/75 pointer-events-none"
            title={`DXGI budget cap: ${formatGb(vram.budgetMb)}`}
          />
        </div>
      </section>

      {/* Dismissible 12 GB live-resize advisory */}
      {!resizeHintDismissed && (
        <div
          className="flex-none flex items-center justify-between gap-2 px-3 py-1 rounded-md text-[11px]"
          style={{ background: "var(--bg-card-2)", color: "var(--text-muted)" }}
        >
          <span className="flex items-center gap-1.5 min-w-0 truncate">
            <Info size={12} style={{ color: "var(--accent-2)" }} className="flex-none" />
            Change upscaler mode &amp; resolution here before launching — live in-game resize on 12 GB can trigger permanent 8–10 FPS WDDM paging until restart.
          </span>
          <button
            type="button"
            aria-label="Dismiss resize tip"
            onClick={() => setResizeHintDismissed(true)}
            className="cursor-pointer flex-none"
            style={{ color: "var(--text-faint)" }}
          >
            <X size={12} />
          </button>
        </div>
      )}

      {/* Clean Underline Category Tabs (zero competing cobalt boxes!) */}
      <nav
        aria-label="Graphics categories"
        className="flex-none flex items-center gap-1 overflow-x-auto"
        style={{ borderBottom: "var(--border-width) solid var(--border-subtle)" }}
      >
        {TABS.map((tab) => {
          const active = activeTab === tab.id && !filterText.trim();
          return (
            <button
              key={tab.id}
              type="button"
              onClick={() => {
                if (filterText) setFilterText("");
                switchTab(tab.id);
              }}
              className="relative px-2.5 py-2 text-[12px] font-medium whitespace-nowrap cursor-pointer transition-colors duration-100"
              style={{
                color: active ? "var(--accent-2)" : "var(--text-muted)",
              }}
            >
              {tab.label}
              {active && (
                <span
                  className="absolute left-2 right-2 bottom-0 h-[2px] rounded-full"
                  style={{ background: "var(--accent)" }}
                />
              )}
            </button>
          );
        })}
      </nav>

      {/* Two-Column Independent Split Workspace */}
      <div className="flex-1 min-h-0 flex gap-3 overflow-hidden relative pb-2">
        {/* Left Scrollable Settings List */}
        <div ref={listRef} className="flex-1 min-w-0 min-h-0 overflow-y-auto pr-1 flex flex-col gap-1">
          {visibleRows.length === 0 ? (
            <div className="py-10 text-center text-[12.5px]" style={{ color: "var(--text-muted)" }}>
              No settings match &ldquo;{filterText}&rdquo;.
            </div>
          ) : (
            visibleRows.map((row) => (
              <StepperRow
                key={row.key}
                row={row}
                value={effectiveValueFor(row)}
                savedValue={savedValueFor(row)}
                selected={selectedKey === row.key}
                disabled={ctx.hardLocked}
                isIntelGpu={isIntelGpu}
                gameRunning={ctx.running}
                onNavigate={moveSelection}
                onSelect={() => {
                  setSelectedKey(row.key);
                  if (window.innerWidth < 1024) setDrawerOpen(true);
                }}
                onChange={(val) => {
                  setSelectedKey(row.key);
                  stageValue(row, val);
                }}
              />
            ))
          )}

          {/* Subtle bottom toggle for the 5 UNUSED_BY_TITLE_KEYS */}
          {!filterText.trim() && activeTab === "advanced" && unusedRows.length > 0 && (
            <div className="pt-3 pb-2 flex flex-col gap-1.5">
              <button
                type="button"
                onClick={() => setShowUnused((v) => !v)}
                className="self-start text-[11.5px] font-medium cursor-pointer hover:underline"
                style={{ color: "var(--text-faint)" }}
              >
                {showUnused
                  ? `Hide legacy/unwired keys (${unusedRows.length})`
                  : `Show legacy/unwired keys (${unusedRows.length})`}
              </button>
              {showUnused &&
                unusedRows.map((row) => (
                  <StepperRow
                    key={row.key}
                    row={row}
                    value={effectiveValueFor(row)}
                    savedValue={savedValueFor(row)}
                    selected={selectedKey === row.key}
                    disabled
                    isIntelGpu={isIntelGpu}
                    gameRunning={ctx.running}
                    onNavigate={moveSelection}
                    onSelect={() => setSelectedKey(row.key)}
                    onChange={() => {}}
                  />
                ))}
            </div>
          )}
        </div>

        {/* Right Sticky COD-MW Inspector Panel (desktop >= 1024px / drawer below) */}
        {inspectedRow && (
          <aside
            className={`${
              drawerOpen
                ? "fixed right-4 top-[148px] bottom-14 z-40 w-[330px] shadow-2xl flex"
                : "hidden lg:flex w-[328px] flex-none"
            } min-h-0 flex-col rounded-xl overflow-hidden`}
            style={{
              background: "var(--bg-panel)",
              border: "var(--border-width) solid var(--border-subtle)",
            }}
          >
            <InspectorPanel
              row={inspectedRow}
              value={inspectedVal}
              disabled={ctx.hardLocked}
              isIntelGpu={isIntelGpu}
              gameRunning={ctx.running}
              onCloseDrawer={() => setDrawerOpen(false)}
              onCopyKey={async () => {
                try {
                  await navigator.clipboard.writeText(inspectedRow.key);
                  ctx.notify(`Copied '${inspectedRow.key}'`);
                } catch {
                  ctx.notify("Clipboard unavailable.");
                }
              }}
              onResetDefault={() => stageValue(inspectedRow, inspectedRow.defaultValue)}
              onPickValue={(v) => stageValue(inspectedRow, v)}
            />
          </aside>
        )}
      </div>

      {/* Sticky Bottom Dirty-State Action Bar */}
      {dirtyCount > 0 && (
        <div
          className="flex-none -mx-5 px-5 py-2.5 flex items-center justify-between gap-3 flex-wrap z-30"
          style={{
            background: "var(--bg-panel)",
            borderTop: "1px solid var(--accent-line)",
          }}
          role="region"
          aria-label="Unsaved graphics changes"
        >
          <div className="flex items-center gap-2.5 text-[12.5px]">
            <span className="l-dot l-dot-accent" />
            <span className="font-semibold">
              {dirtyCount} unsaved change{dirtyCount === 1 ? "" : "s"}
            </span>
            {ctx.running && restartRequiredCount > 0 && (
              <span className="mono-sm text-[11.5px]" style={{ color: "var(--warn)" }}>
                · {restartRequiredCount} require restart
              </span>
            )}
          </div>
          <div className="flex items-center gap-2 flex-none">
            <button type="button" className="l-btn !min-h-[30px]" onClick={() => setDiffModalOpen(true)}>
              Preview Diff
            </button>
            <button type="button" className="l-btn l-btn-ghost !min-h-[30px]" onClick={discardDrafts}>
              Discard
            </button>
            <button
              type="button"
              className="l-btn l-btn-primary !min-h-[30px]"
              disabled={applying || ctx.hardLocked}
              onClick={() => void applyDrafts()}
            >
              {applying ? "Applying…" : "Apply to settings.ini"}
            </button>
          </div>
        </div>
      )}

      {/* Staged Diff Modal */}
      {diffModalOpen && (
        <Modal title="Pending Changes Preview" onClose={() => setDiffModalOpen(false)} wide>
          <table className="w-full text-[12.5px]">
            <thead>
              <tr className="mono-sm text-[10.5px] uppercase text-left" style={{ color: "var(--text-faint)" }}>
                <th className="py-1.5 pr-3">Key</th>
                <th className="py-1.5 pr-3">Saved</th>
                <th className="py-1.5 pr-3">New Value</th>
                <th className="py-1.5">Applies</th>
              </tr>
            </thead>
            <tbody className="l-divide-y">
              {dirtyEntries.map((d) => (
                <tr key={d.row.key}>
                  <td className="py-1.5 pr-3 mono-sm font-semibold">{d.row.key}</td>
                  <td className="py-1.5 pr-3 mono-sm" style={{ color: "var(--text-muted)" }}>{d.from || "default"}</td>
                  <td className="py-1.5 pr-3 mono-sm" style={{ color: "var(--accent-2)" }}>{d.to || "default"}</td>
                  <td className="py-1.5">
                    {d.row.whenKind === "now" ? (
                      <span className="l-badge l-pill-now">Live</span>
                    ) : ctx.running ? (
                      <span
                        className={`l-badge ${d.row.whenKind === "reset" ? "l-pill-reset" : "l-pill-start"}`}
                      >
                        {isIntelGpu
                          ? "Restart required"
                          : d.row.whenKind === "reset"
                            ? "Reset"
                            : "Restart"}
                      </span>
                    ) : (
                      <span
                        className="l-badge"
                        style={{
                          color: "var(--text-muted)",
                          borderColor: "var(--border-default)",
                          background: "var(--bg-card-2)",
                        }}
                      >
                        Next launch
                      </span>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <div className="flex justify-end gap-2 mt-4">
            <button type="button" className="l-btn" onClick={() => setDiffModalOpen(false)}>Close</button>
            <button
              type="button"
              className="l-btn l-btn-primary"
              disabled={applying || ctx.hardLocked}
              onClick={() => {
                setDiffModalOpen(false);
                void applyDrafts();
              }}
            >
              Apply to settings.ini
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}

function StepperRow({
  row,
  value,
  savedValue,
  selected,
  disabled,
  isIntelGpu,
  gameRunning,
  onNavigate,
  onSelect,
  onChange,
}: {
  row: UnifiedRow;
  value: string;
  savedValue: string;
  selected: boolean;
  disabled: boolean;
  isIntelGpu: boolean;
  gameRunning: boolean;
  onNavigate: (dir: -1 | 1) => void;
  onSelect: () => void;
  onChange: (nextVal: string) => void;
}) {
  const impact = getSettingImpact(row.key);
  const vramMb = estimateSettingVramMb(row.key, value);
  const isDirty = value !== savedValue;
  const matchIdx = row.choices.findIndex((c) => c.value.toLowerCase() === value.toLowerCase());
  const isCustomBudget = isBudgetKey(row.key) && matchIdx === -1 && value.trim() !== "";
  const idx = Math.max(0, matchIdx);
  const currentChoice =
    matchIdx >= 0
      ? row.choices[matchIdx]
      : {
          value,
          label: isBudgetKey(row.key)
            ? formatBudgetMibLabel(value)
            : row.kind === "start"
              ? formatMenuChoiceLabel(row.key, value)
              : value || "Default",
        };
  const displayLabel = isBudgetKey(row.key)
    ? formatBudgetMibLabel(currentChoice.value)
    : !currentChoice.label.trim()
      ? "Auto"
      : row.key === "fg_backend"
        ? formatMenuChoiceLabel(row.key, currentChoice.value)
        : row.kind === "start" && (currentChoice.value === "0" || currentChoice.value === "1")
          ? formatMenuChoiceLabel(row.key, currentChoice.value)
          : currentChoice.label || "Auto";

  const step = (dir: -1 | 1) => {
    if (disabled || row.choices.length < 2) return;
    if (isCustomBudget) {
      const currentMib = parseBudgetMib(value);
      const numericStops = row.choices
        .map((c) => ({ value: c.value, mib: parseBudgetMib(c.value) }))
        .filter((s): s is { value: string; mib: number } => s.mib !== null)
        .sort((a, b) => a.mib - b.mib);
      const autoStop = row.choices.find((c) => parseBudgetMib(c.value) === null);
      if (currentMib !== null && numericStops.length > 0) {
        if (dir === 1) {
          const higher = numericStops.find((s) => s.mib > currentMib);
          onChange(higher ? higher.value : autoStop ? autoStop.value : numericStops[0].value);
          return;
        }
        const lower = [...numericStops].reverse().find((s) => s.mib < currentMib);
        onChange(lower ? lower.value : autoStop ? autoStop.value : numericStops[numericStops.length - 1].value);
        return;
      }
    }
    const nextIdx = (idx + dir + row.choices.length) % row.choices.length;
    onChange(row.choices[nextIdx].value);
  };

  return (
    <div
      id={`gfx-row-${row.key}`}
      role="group"
      tabIndex={0}
      aria-label={row.label}
      onClick={onSelect}
      onKeyDown={(e) => {
        if (e.key === "ArrowUp") {
          e.preventDefault();
          onNavigate(-1);
        } else if (e.key === "ArrowDown") {
          e.preventDefault();
          onNavigate(1);
        } else if (e.key === "ArrowLeft") {
          e.preventDefault();
          step(-1);
        } else if (e.key === "ArrowRight") {
          e.preventDefault();
          step(1);
        } else if (e.key === "Enter") {
          e.preventDefault();
          onSelect();
        }
      }}
      className="px-3 py-2 rounded-lg flex items-center justify-between gap-3 cursor-pointer transition-colors duration-100"
      style={{
        background: selected ? "var(--bg-high)" : "var(--bg-low)",
        border: `1px solid ${selected ? "var(--accent-line)" : "var(--border-subtle)"}`,
      }}
    >
      {/* Left: label + modified cobalt dot + standardized micro-tags */}
      <div className="min-w-0 flex-1 flex flex-col gap-0.5">
        <div className="flex items-center gap-2 min-w-0 flex-wrap">
          {isDirty && (
            <span className="w-1.5 h-1.5 rounded-full flex-none" style={{ background: "var(--accent)" }} title="Modified (unsaved)" />
          )}
          <span className="font-medium text-[13px] truncate" style={{ color: "var(--text-primary)" }}>
            {row.label}
          </span>
          {row.noReader && (
            <span className="l-badge text-[10px]" style={{ color: "var(--text-faint)" }}>
              No effect in game
            </span>
          )}
          {row.whenKind !== "now" && !row.noReader && (
            gameRunning ? (
              <span
                className="l-badge text-[10px] inline-flex items-center gap-1"
                style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
                title={
                  isIntelGpu
                    ? "Live renderer resets are disabled on Intel Arc; restart the game to apply this setting."
                    : "Restart the game to apply this setting."
                }
              >
                <RotateCw size={10} className="flex-none" /> Restart required
              </span>
            ) : (
              <span
                className="inline-flex items-center flex-none opacity-55"
                style={{ color: "var(--text-faint)" }}
                title="Applies on next launch (requires game restart if changed while running)."
                aria-label="Applies on next launch"
              >
                <RotateCw size={11} className="flex-none" />
              </span>
            )
          )}
          {isIntelGpu && INTEL_ARC_CLAMPED_LOW_KEYS.has(row.key) && isSettingAboveLow(value) && (
            <span
              className="l-badge text-[10px] inline-flex items-center gap-1"
              style={{ color: "var(--info)", borderColor: "var(--info)" }}
            >
              <Info size={10} className="flex-none" /> Clamped to Low by Intel Arc safety guard
            </span>
          )}
        </div>
        <div className="flex items-center gap-2 mono-sm text-[10.5px]" style={{ color: "var(--text-faint)" }}>
          <span style={{ color: tierColor(impact.gpuCost) }}>GPU: {tierLabel(impact.gpuCost)}</span>
          <span>·</span>
          <span>VRAM: {formatDeltaMb(vramMb)}</span>
        </div>
        {row.key === "rt_local_shadows" && isSettingAboveLow(value) && (
          <div
            className="text-[11px] leading-snug mt-1 px-2 py-1 rounded flex items-start gap-1.5"
            style={{
              color: "var(--warn)",
              background: "var(--bg-high)",
              border: "var(--border-width) solid var(--warn)",
            }}
          >
            <AlertTriangle size={12} className="flex-none mt-0.5" />
            <span>{RT_LOCAL_SHADOWS_WARNING}</span>
          </div>
        )}
      </div>

      {/* Right: COD-MW Inline Stepper (◄ Value ►) */}
      <div
        className="flex items-center flex-none rounded-md overflow-hidden h-[30px]"
        style={{
          background: "var(--bg-input)",
          border: "var(--border-width) solid var(--border-default)",
        }}
        onClick={(e) => e.stopPropagation()}
      >
        <button
          type="button"
          disabled={disabled || row.choices.length < 2}
          aria-label={`Previous ${row.label}`}
          onClick={() => step(-1)}
          className="w-7 h-full inline-flex items-center justify-center cursor-pointer disabled:opacity-35 hover:bg-[var(--bg-hover)]"
          style={{ color: "var(--text-muted)" }}
        >
          <ChevronLeft size={14} />
        </button>
        <span
          className="min-w-[116px] px-2 text-center mono-sm text-[11.5px] font-semibold truncate select-none"
          style={{ color: isDirty ? "var(--accent-2)" : "var(--text-primary)" }}
        >
          {displayLabel}
        </span>
        <button
          type="button"
          disabled={disabled || row.choices.length < 2}
          aria-label={`Next ${row.label}`}
          onClick={() => step(1)}
          className="w-7 h-full inline-flex items-center justify-center cursor-pointer disabled:opacity-35 hover:bg-[var(--bg-hover)]"
          style={{ color: "var(--text-muted)" }}
        >
          <ChevronRight size={14} />
        </button>
      </div>
    </div>
  );
}

function InspectorPanel({
  row,
  value,
  disabled,
  isIntelGpu,
  gameRunning,
  onCloseDrawer,
  onCopyKey,
  onResetDefault,
  onPickValue,
}: {
  row: UnifiedRow;
  value: string;
  disabled: boolean;
  isIntelGpu: boolean;
  gameRunning: boolean;
  onCloseDrawer: () => void;
  onCopyKey: () => void;
  onResetDefault: () => void;
  onPickValue: (v: string) => void;
}) {
  const impact = getSettingImpact(row.key);
  const vramMb = estimateSettingVramMb(row.key, value);
  const vramLevel = vramMb >= 700 ? 5 : vramMb >= 400 ? 4 : vramMb >= 180 ? 3 : vramMb > 0 ? 2 : 1;
  const resolvedDefault = formatDefaultLabel(row.defaultValue);
  const choiceList = row.choices.slice(0, 8);
  const hasNonZeroVramDelta = choiceList.some((c) => estimateSettingVramMb(row.key, c.value) !== 0);
  const isBudget = isBudgetKey(row.key);
  const [customBudgetText, setCustomBudgetText] = useState(isBudget ? value.trim() : "");
  const [budgetError, setBudgetError] = useState<string | null>(null);

  useEffect(() => {
    if (isBudget) {
      setCustomBudgetText(value.trim());
      setBudgetError(null);
    }
  }, [isBudget, row.key, value]);

  const handleBudgetInputChange = (raw: string) => {
    const digits = raw.replace(/\D/g, "");
    setCustomBudgetText(digits);
    if (digits === "") {
      setBudgetError(null);
      onPickValue("");
      return;
    }
    const parsed = Number(digits);
    if (!Number.isSafeInteger(parsed) || parsed < BUDGET_MIN_MIB || parsed > BUDGET_MAX_MIB) {
      setBudgetError(`Enter ${BUDGET_MIN_MIB}–${BUDGET_MAX_MIB} MiB (or leave blank for Auto)`);
      return;
    }
    setBudgetError(null);
    onPickValue(String(parsed));
  };

  const commitBudgetInput = () => {
    if (customBudgetText === "") {
      setBudgetError(null);
      onPickValue("");
      return;
    }
    const parsed = Number(customBudgetText);
    const clamped = Number.isFinite(parsed)
      ? Math.min(BUDGET_MAX_MIB, Math.max(BUDGET_MIN_MIB, Math.round(parsed)))
      : BUDGET_MIN_MIB;
    const next = String(clamped);
    setCustomBudgetText(next);
    setBudgetError(null);
    onPickValue(next);
  };

  return (
    <div className="flex flex-col h-full min-h-0 overflow-y-auto p-4 gap-3.5">
      {/* Header */}
      <div className="flex items-start justify-between gap-2">
        <div className="min-w-0">
          <div className="font-semibold text-[15px] leading-snug">{row.label}</div>
          <button
            type="button"
            onClick={onCopyKey}
            className="mono-sm text-[11px] inline-flex items-center gap-1 mt-0.5 cursor-pointer hover:underline"
            style={{ color: "var(--text-muted)" }}
            title="Click to copy exact settings.ini key"
          >
            {row.key} <Copy size={11} />
          </button>
        </div>
        <div className="flex items-center gap-1 flex-none">
          <button
            type="button"
            onClick={onCloseDrawer}
            aria-label="Close inspector drawer"
            className="l-btn l-btn-ghost !min-h-[26px] !px-1.5 lg:hidden"
          >
            <X size={14} />
          </button>
        </div>
      </div>

      {/* Live / Reset / Restart + Default */}
      <div className="flex items-center gap-2 flex-wrap">
        {row.whenKind === "now" ? (
          <span className="l-badge l-pill-now">Live</span>
        ) : gameRunning ? (
          <span
            className={`l-badge ${
              row.whenKind === "reset" ? "l-pill-reset" : "l-pill-start"
            }`}
          >
            {isIntelGpu
              ? "Restart required"
              : row.whenKind === "reset"
                ? "Renderer Reset"
                : "Restart required"}
          </span>
        ) : (
          <span
            className="l-badge"
            style={{
              color: "var(--text-muted)",
              borderColor: "var(--border-default)",
              background: "var(--bg-card-2)",
            }}
          >
            Applies on launch
          </span>
        )}
        <span className="mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>
          Default ({resolvedDefault})
        </span>
      </div>

      {row.key === "rt_local_shadows" && isSettingAboveLow(value) && (
        <div
          className="rounded-lg p-2.5 text-[11.5px] leading-snug flex items-start gap-2"
          style={{
            color: "var(--warn)",
            background: "var(--bg-card-2)",
            border: "var(--border-width) solid var(--warn)",
          }}
        >
          <AlertTriangle size={14} className="flex-none mt-0.5" />
          <span>{RT_LOCAL_SHADOWS_WARNING}</span>
        </div>
      )}

      {isIntelGpu && INTEL_ARC_CLAMPED_LOW_KEYS.has(row.key) && isSettingAboveLow(value) && (
        <div
          className="rounded-lg p-2.5 text-[11.5px] leading-snug flex items-start gap-2"
          style={{
            color: "var(--info)",
            background: "var(--bg-card-2)",
            border: "var(--border-width) solid var(--info)",
          }}
        >
          <Info size={14} className="flex-none mt-0.5" />
          <span>Clamped to Low by Intel Arc safety guard — higher values are ignored at runtime on Intel Arc GPUs.</span>
        </div>
      )}

      <p className="text-[12.5px] leading-relaxed" style={{ color: "var(--text-muted)" }}>
        {row.about}
      </p>

      {/* GPU / CPU / VRAM Impact Meters */}
      <div
        className="rounded-lg p-3 flex flex-col gap-2"
        style={{ background: "var(--bg-card-2)", border: "var(--border-width) solid var(--border-subtle)" }}
      >
        <MeterRow label="GPU" level={tierLevel(impact.gpuCost)} color={tierColor(impact.gpuCost)} text={tierLabel(impact.gpuCost)} />
        <MeterRow label="CPU" level={tierLevel(impact.cpuCost)} color={tierColor(impact.cpuCost)} text={tierLabel(impact.cpuCost)} />
        <MeterRow
          label="VRAM"
          level={vramLevel}
          color={vramLevel >= 5 ? "var(--danger)" : vramLevel >= 4 ? "var(--warn)" : "var(--accent-2)"}
          text={formatDeltaMb(vramMb)}
        />
      </div>

      {/* Custom manual MiB input for stream_budget / card_budget */}
      {isBudget && (
        <div
          className="rounded-lg p-3 flex flex-col gap-2"
          style={{ background: "var(--bg-card-2)", border: "var(--border-width) solid var(--border-subtle)" }}
        >
          <div className="flex items-center justify-between gap-2">
            <label
              htmlFor={`budget-input-${row.key}`}
              className="text-[10.5px] font-semibold uppercase tracking-[0.06em]"
              style={{ color: "var(--text-faint)" }}
            >
              Custom Budget (MiB)
            </label>
            <button
              type="button"
              disabled={disabled || row.noReader || !value.trim()}
              onClick={() => {
                setCustomBudgetText("");
                setBudgetError(null);
                onPickValue("");
              }}
              className="l-btn !min-h-[22px] !px-2 !text-[10.5px]"
            >
              Auto
            </button>
          </div>
          <div className="flex items-center gap-2">
            <input
              id={`budget-input-${row.key}`}
              type="text"
              inputMode="numeric"
              disabled={disabled || row.noReader}
              value={customBudgetText}
              placeholder="Auto (blank)"
              aria-label={`Custom ${row.label} in MiB`}
              aria-invalid={budgetError !== null}
              onChange={(e) => handleBudgetInputChange(e.target.value)}
              onBlur={commitBudgetInput}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  commitBudgetInput();
                }
              }}
              className="flex-1 min-w-0 h-[30px] px-2.5 rounded-md mono-sm text-[12px] outline-none"
              style={{
                background: "var(--bg-input)",
                border: `1px solid ${budgetError ? "var(--danger)" : "var(--border-default)"}`,
                color: "var(--text-primary)",
              }}
            />
            <span className="mono-sm text-[11px] flex-none" style={{ color: "var(--text-faint)" }}>
              MiB
            </span>
          </div>
          <div
            className="text-[11px] leading-snug"
            style={{ color: budgetError ? "var(--danger)" : "var(--text-faint)" }}
          >
            {budgetError ?? `Digits only (${BUDGET_MIN_MIB}–${BUDGET_MAX_MIB} MiB). Blank = Auto.`}
          </div>
        </div>
      )}

      {/* Value Impact Matrix (hidden when every option has 0 MB VRAM delta) */}
      {hasNonZeroVramDelta ? (
        <div className="flex flex-col gap-1.5">
          <div className="text-[10.5px] font-semibold uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>
            Value Impact Matrix
          </div>
          <div className="flex flex-col gap-1">
            {choiceList.map((c) => {
              const active = c.value.toLowerCase() === value.toLowerCase();
              const mb = estimateSettingVramMb(row.key, c.value);
              return (
                <button
                  key={c.value}
                  type="button"
                  disabled={disabled || row.noReader}
                  onClick={() => onPickValue(c.value)}
                  className="px-2.5 py-1.5 rounded-md flex items-center justify-between gap-2 text-[12px] cursor-pointer disabled:opacity-50"
                  style={{
                    background: active ? "var(--accent-soft)" : "var(--bg-card-2)",
                    border: `1px solid ${active ? "var(--accent-line)" : "var(--border-subtle)"}`,
                    color: active ? "var(--accent-2)" : "var(--text-primary)",
                  }}
                >
                  <span className="truncate font-medium">{c.label}</span>
                  <span className="mono-sm text-[11px] flex-none" style={{ color: active ? "var(--accent-2)" : "var(--text-muted)" }}>
                    {formatDeltaMb(mb)}
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      ) : (
        <div
          className="rounded-md px-3 py-2 text-[11.5px] mono-sm"
          style={{
            background: "var(--bg-card-2)",
            border: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          VRAM impact: None (0 MB across all values)
        </div>
      )}

      {/* B580 Hardware Advisory */}
      {impact.b580Advisory && (
        <div
          className="rounded-lg p-3 flex items-start gap-2 text-[11.5px] leading-relaxed"
          style={{
            background: "var(--warn-soft)",
            border: "1px solid var(--warn-line)",
            color: "var(--warn)",
          }}
        >
          <AlertTriangle size={14} className="flex-none mt-0.5" />
          <span>{impact.b580Advisory}</span>
        </div>
      )}

      <div className="mt-auto pt-2">
        <button
          type="button"
          className="l-btn w-full"
          disabled={disabled || row.noReader || value === row.defaultValue}
          onClick={onResetDefault}
        >
          <RotateCcw size={13} /> Reset to Default
        </button>
      </div>
    </div>
  );
}

function MeterRow({
  label,
  level,
  color,
  text,
}: {
  label: string;
  level: number;
  color: string;
  text: string;
}) {
  return (
    <div className="flex items-center gap-2.5 text-[11.5px]">
      <span className="w-10 mono-sm font-semibold" style={{ color: "var(--text-muted)" }}>
        {label}
      </span>
      <div className="flex-1 flex gap-1">
        {[1, 2, 3, 4, 5].map((i) => (
          <span
            key={i}
            className="h-1.5 flex-1 rounded-full"
            style={{ background: i <= level ? color : "var(--bg-high)" }}
          />
        ))}
      </div>
      <span className="w-14 text-right mono-sm text-[11px]" style={{ color }}>
        {text}
      </span>
    </div>
  );
}
