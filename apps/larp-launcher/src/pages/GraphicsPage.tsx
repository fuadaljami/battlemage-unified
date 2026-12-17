import { useEffect, useMemo, useState } from "react";
import { save as saveDialog, open } from "@tauri-apps/plugin-dialog";
import { AlertTriangle, CheckCircle2, Download, FolderOpen, RotateCcw, Upload, X } from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type PresetId, type SettingDto, type StartDto } from "../ipc-contract";
import { computeResReadout, errText, humanizeKey } from "../lib/format";
import type { UiKey } from "../lib/i18n";
import { Card, Modal, RowShell, SegmentedControl, SettingControl, StartControl, StreamBudgetControl } from "../components/ui";

const DEAD_START_KEYS = new Set(["panel_shown", "graphics_preset"]);

const PRESET_FALLBACKS: { id: PresetId; titleKey: UiKey; descKey: UiKey }[] = [
  { id: "recommended", titleKey: "preset.recommended", descKey: "preset.recommendedDesc" },
  { id: "low", titleKey: "preset.low", descKey: "preset.lowDesc" },
  { id: "medium", titleKey: "preset.medium", descKey: "preset.mediumDesc" },
  { id: "high", titleKey: "preset.high", descKey: "preset.highDesc" },
  { id: "ultra", titleKey: "preset.ultra", descKey: "preset.ultraDesc" },
];

interface Category {
  id: string;
  shortLabelKey: UiKey;
  titleKey: UiKey;
  subtitleKey: UiKey;
  settings?: string[];
  starts?: string[];
  layer?: boolean;
}

const CATEGORIES: Category[] = [
  {
    id: "cat-output",
    shortLabelKey: "graphics.jumpOutput",
    titleKey: "graphics.catOutputTitle",
    subtitleKey: "graphics.catOutputSub",
    settings: ["resolution", "frame_rate", "sync_interval"],
    starts: ["display_mode", "stretch"],
  },
  {
    id: "cat-upscaling",
    shortLabelKey: "graphics.jumpUpscaling",
    titleKey: "graphics.catUpscalingTitle",
    subtitleKey: "graphics.catUpscalingSub",
    settings: [
      "upscaler",
      "scaling_mode",
      "upscaler_mode",
      "upscaler_sharpening",
      "frame_generation",
      "frame_generator",
      "taa",
      "reflex",
      "antilag2",
    ],
    starts: ["fg_backend", "mfg_unlocker"],
  },
  {
    id: "cat-hdr",
    shortLabelKey: "graphics.jumpHdr",
    titleKey: "graphics.catHdrTitle",
    subtitleKey: "graphics.catHdrSub",
    settings: ["hdr", "hdr_paper_white", "hdr_peak_nits", "gamma", "exposure"],
  },
  {
    id: "cat-memory",
    shortLabelKey: "graphics.jumpMemory",
    titleKey: "graphics.catMemoryTitle",
    subtitleKey: "graphics.catMemorySub",
    settings: ["texture_detail", "nvapi_cvv"],
    starts: ["stream_budget", "card_budget"],
  },
  {
    id: "cat-camera",
    shortLabelKey: "graphics.jumpCamera",
    titleKey: "graphics.catCameraTitle",
    subtitleKey: "graphics.catCameraSub",
    settings: [
      "fov_third_on_foot",
      "fov_third_vehicle",
      "fov_first_on_foot",
      "fov_first_vehicle",
      "first_person",
      "vignette",
      "film_grain",
      "lens_flares",
      "motion_blur",
      "motion_blur_limit",
      "motion_blur_scale",
    ],
  },
  {
    id: "cat-overlay",
    shortLabelKey: "graphics.jumpOverlay",
    titleKey: "graphics.catOverlayTitle",
    subtitleKey: "graphics.catOverlaySub",
    starts: [
      "perf_overlay",
      "panel_corner",
      "panel_scale",
      "panel_opacity",
      "panel_color",
      "panel_graph",
      "panel_vram",
      "panel_fg",
      "panel_small_detail",
      "advisor",
    ],
  },
  {
    id: "cat-layer",
    shortLabelKey: "graphics.jumpLayer",
    titleKey: "graphics.catLayerTitle",
    subtitleKey: "graphics.catLayerSub",
    settings: ["weather_fix"],
    layer: true,
  },
];

const QUICK_JUMPS: { id: string; labelKey: UiKey }[] = [
  { id: "cat-presets", labelKey: "graphics.jumpPresets" },
  { id: "cat-output", labelKey: "graphics.jumpOutput" },
  { id: "cat-upscaling", labelKey: "graphics.jumpUpscaling" },
  { id: "cat-hdr", labelKey: "graphics.jumpHdr" },
  { id: "cat-memory", labelKey: "graphics.jumpMemory" },
  { id: "cat-camera", labelKey: "graphics.jumpCamera" },
  { id: "cat-overlay", labelKey: "graphics.jumpOverlay" },
  { id: "cat-layer", labelKey: "graphics.jumpLayer" },
  { id: "cat-advanced", labelKey: "graphics.jumpAdvanced" },
];

export default function GraphicsPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [untestedOpen, setUntestedOpen] = useState(false);
  const [untestedTab, setUntestedTab] = useState(0);
  const [showUnused, setShowUnused] = useState(false);
  const [extrasOpen, setExtrasOpen] = useState(false);
  const [resetModalOpen, setResetModalOpen] = useState(false);
  const [resetIncludeOther, setResetIncludeOther] = useState(false);
  const [resetIncludeUntested, setResetIncludeUntested] = useState(false);

  const presets = useMemo(() => {
    const qpMap = new Map(
      (ctx.schema?.qualityPresets ?? []).map((qp) => [qp.id.toLowerCase(), qp])
    );
    return PRESET_FALLBACKS.map((fb) => {
      const qp = qpMap.get(fb.id);
      const fbTitle = uiT(fb.titleKey);
      const fbDesc = uiT(fb.descKey);
      if (!qp) return { id: fb.id, title: fbTitle, desc: fbDesc };
      const tLabel = ctx.t(qp.labelKey);
      const tAbout = ctx.t(qp.aboutKey);
      return {
        id: fb.id,
        title: tLabel !== qp.labelKey ? tLabel : fbTitle,
        desc: tAbout !== qp.aboutKey ? tAbout : fbDesc,
      };
    });
  }, [ctx.schema, ctx.t, uiT]);

  const settingByKey = useMemo(() => {
    const m = new Map<string, SettingDto>();
    ctx.schema?.settings.forEach((s) => m.set(s.key, s));
    return m;
  }, [ctx.schema]);

  const startByKey = useMemo(() => {
    const m = new Map<string, StartDto>();
    ctx.schema?.starts.forEach((s) => m.set(s.key, s));
    return m;
  }, [ctx.schema]);

  const covered = useMemo(() => {
    const set = new Set<string>();
    CATEGORIES.forEach((c) => {
      (c.settings ?? []).forEach((k) => set.add(k));
      (c.starts ?? []).forEach((k) => set.add(k));
    });
    (ctx.schema?.layerKeys ?? []).forEach((k) => set.add(k));
    return set;
  }, [ctx.schema]);

  const unusedSettings = (ctx.schema?.settings ?? []).filter((s) => s.noReader);

  const pictureExtras = (ctx.schema?.settings ?? []).filter(
    (s) => s.page === "picture" && !s.noReader && !covered.has(s.key)
  );
  const startExtras = (ctx.schema?.starts ?? []).filter(
    (s) => !DEAD_START_KEYS.has(s.key) && !covered.has(s.key)
  );

  const untested = (ctx.schema?.settings ?? []).filter(
    (s) => s.page === "untested" && !s.noReader
  );
  const untestedForTab = untested.filter((s) => (s.untestedTab ?? 0) === untestedTab);

  useEffect(() => {
    const req = ctx.jumpRequest;
    if (!req || req.page !== "graphics") return;

    const isExtra =
      pictureExtras.some((s) => s.key === req.key) ||
      startExtras.some((s) => s.key === req.key);
    if (isExtra && !extrasOpen) {
      setExtrasOpen(true);
      return;
    }

    const untestedHit = untested.find((s) => s.key === req.key);
    if (untestedHit) {
      const targetTab = untestedHit.untestedTab ?? 0;
      if (!untestedOpen || untestedTab !== targetTab) {
        if (!untestedOpen) setUntestedOpen(true);
        if (untestedTab !== targetTab) setUntestedTab(targetTab);
        return;
      }
    }

    const raf = window.requestAnimationFrame(() => {
      const prefix = req.kind === "setting" ? "setting-" : req.kind === "start" ? "start-" : "control-";
      const el =
        document.getElementById(`${prefix}${req.key}`) ??
        document.getElementById(`setting-${req.key}`) ??
        document.getElementById(`start-${req.key}`) ??
        document.getElementById(`control-${req.key}`);
      el?.scrollIntoView({ block: "center", behavior: "auto" });
      el?.classList.add("l-flash");
      window.setTimeout(() => el?.classList.remove("l-flash"), 1800);
      ctx.clearJumpRequest();
    });
    return () => window.cancelAnimationFrame(raf);
  }, [ctx, extrasOpen, pictureExtras, startExtras, untested, untestedOpen, untestedTab]);

  const modifiedKeys = useMemo(() => {
    if (!ctx.schema || !ctx.snap) return new Set<string>();
    const out = new Set<string>();
    ctx.schema.settings.forEach((s) => {
      if (s.noReader) return;
      if (ctx.isModified(s.key, "default")) out.add(s.key);
    });
    ctx.schema.starts.forEach((s) => {
      if (DEAD_START_KEYS.has(s.key)) return;
      if (ctx.isModified(s.key, s.defaultValue)) out.add(s.key);
    });
    ctx.schema.layerKeys.forEach((k) => {
      const raw = (ctx.snap?.layer[k] ?? "").trim();
      if (k === "keep_graphics_pipelines") {
        if (raw === "on") out.add(k);
      } else if (raw && raw.toLowerCase() !== "default" && raw.toLowerCase() !== "off" && raw !== "0") {
        out.add(k);
      }
    });
    return out;
  }, [ctx.schema, ctx.snap, ctx]);

  const categoryModified = (c: Category): number => {
    let n = 0;
    (c.settings ?? []).forEach((k) => {
      if (modifiedKeys.has(k)) n++;
    });
    (c.starts ?? []).forEach((k) => {
      if (modifiedKeys.has(k)) n++;
    });
    if (c.layer) {
      (ctx.schema?.layerKeys ?? []).forEach((k) => {
        if (modifiedKeys.has(k)) n++;
      });
    }
    return n;
  };

  const revertCategory = async (c: Category) => {
    const settingsPatch: Record<string, string> = {};
    const menuPatch: Record<string, string> = {};
    const controlsPatch: Record<string, string> = {};
    const layerPatch: Record<string, string> = {};
    (c.settings ?? []).forEach((k) => {
      const s = settingByKey.get(k);
      if (s && !s.noReader) settingsPatch[k] = "default";
    });
    (c.starts ?? []).forEach((k) => {
      const s = startByKey.get(k);
      if (!s) return;
      if (s.store === "menu") menuPatch[k] = s.defaultValue;
      else controlsPatch[k] = s.defaultValue;
    });
    if (c.layer) {
      (ctx.schema?.layerKeys ?? []).forEach((k) => {
        layerPatch[k] = "";
      });
    }
    try {
      await ctx.patch({ settings: settingsPatch, menu: menuPatch, controls: controlsPatch, layer: layerPatch });
      ctx.notify(uiT("graphics.categoryReverted", { title: uiT(c.titleKey) }));
    } catch (e) {
      ctx.notify(uiT("graphics.revertFailed", { error: errText(e) }));
    }
  };

  const readout = computeResReadout({
    resolution: ctx.currentValue("resolution"),
    consoleProfile: ctx.state?.launch.consoleOverride ?? ctx.snap?.menu["console"],
    upscaler: ctx.currentValue("upscaler"),
    upscalerMode: ctx.currentValue("upscaler_mode"),
    scalingMode: ctx.currentValue("scaling_mode"),
    uiT,
  });

  const fgValue = (ctx.currentValue("frame_generator") ?? "").toLowerCase();
  const upValue = (ctx.currentValue("upscaler") ?? "").toLowerCase();
  const needsSdkNotice =
    fgValue === "xess" || upValue === "xess" || upValue === "dlss" || upValue === "fsr" || fgValue === "dlss" || fgValue === "fsr";
  const sdkMissing = useMemo(() => {
    if (!ctx.sdkScan) return needsSdkNotice;
    if (upValue === "xess" || fgValue === "xess") return !(ctx.sdkScan.xessSrReady || ctx.sdkScan.xessFgReady);
    if (upValue === "dlss" || fgValue === "dlss") return !(ctx.sdkScan.dlssSrReady || ctx.sdkScan.dlssFgReady);
    if (upValue === "fsr" || fgValue === "fsr") return !ctx.sdkScan.fsrReady;
    return false;
  }, [ctx.sdkScan, fgValue, upValue, needsSdkNotice]);

  const exportIni = async () => {
    try {
      const dest = await saveDialog({ filters: [{ name: "settings.ini", extensions: ["ini"] }] });
      if (!dest) return;
      await ipc.exportSettingsIni(dest);
      ctx.notify(uiT("graphics.exportedIni", { path: dest }));
    } catch (e) {
      ctx.notify(uiT("graphics.exportFailed", { error: errText(e) }));
    }
  };

  const importIni = async () => {
    try {
      const picked = await open({ multiple: false, filters: [{ name: "settings.ini", extensions: ["ini"] }] });
      if (!picked || Array.isArray(picked)) return;
      const r = await ipc.importSettingsIni(picked);
      ctx.notify(
        r.warnings.length
          ? uiT("graphics.importedIniWarn", { count: r.warnings.length, first: r.warnings[0] })
          : uiT("graphics.importedIni")
      );
      try {
        await ipc.reloadAllSettings();
        await ctx.refreshBootstrap();
      } catch {
        /* snap reload is best-effort */
      }
    } catch (e) {
      ctx.notify(uiT("graphics.importFailed", { error: errText(e) }));
    }
  };

  const openResetModal = () => {
    setResetIncludeOther(false);
    setResetIncludeUntested(false);
    setResetModalOpen(true);
  };

  const confirmResetAll = async () => {
    if (!ctx.schema) return;
    const settingsPatch: Record<string, string> = {};
    const menuPatch: Record<string, string> = {};
    const controlsPatch: Record<string, string> = {};
    const layerPatch: Record<string, string> = {};

    CATEGORIES.forEach((c) => {
      (c.settings ?? []).forEach((k) => {
        const s = settingByKey.get(k);
        if (s && !s.noReader) settingsPatch[k] = "default";
      });
      (c.starts ?? []).forEach((k) => {
        const s = startByKey.get(k);
        if (!s) return;
        if (s.store === "menu") menuPatch[k] = s.defaultValue;
        else controlsPatch[k] = s.defaultValue;
      });
      if (c.layer) {
        (ctx.schema?.layerKeys ?? []).forEach((k) => {
          layerPatch[k] = "";
        });
      }
    });

    if (resetIncludeOther) {
      pictureExtras.forEach((s) => {
        settingsPatch[s.key] = "default";
      });
      startExtras.forEach((s) => {
        if (s.store === "menu") menuPatch[s.key] = s.defaultValue;
        else controlsPatch[s.key] = s.defaultValue;
      });
    }

    if (resetIncludeUntested) {
      untested.forEach((s) => {
        settingsPatch[s.key] = "default";
      });
    }

    try {
      await ctx.patch({ settings: settingsPatch, menu: menuPatch, controls: controlsPatch, layer: layerPatch });
      setResetModalOpen(false);
      ctx.notify(uiT("graphics.resetAllDone"));
    } catch (e) {
      ctx.notify(uiT("graphics.resetFailed", { error: errText(e) }));
    }
  };

  const jumpToCategory = (id: string) => {
    if (id === "cat-advanced") setUntestedOpen(true);
    window.setTimeout(() => {
      document.getElementById(id)?.scrollIntoView({ behavior: "smooth", block: "start" });
    }, 10);
  };

  if (!ctx.schema) return null;

  const extraLayerKeys = (ctx.schema.layerKeys ?? []).filter(
    (k) => k !== "keep_graphics_pipelines" && k !== "pipeline_cache_dir"
  );

  return (
    <div className="flex flex-col gap-4">
      {/* Page Header with INI actions */}
      <div className="flex items-start justify-between gap-3 flex-wrap">
        <div>
          <h2 className="text-2xl font-black">{uiT("graphics.title")}</h2>
          <p className="text-sm mt-1" style={{ color: "var(--text-muted)" }}>
            {uiT("graphics.subtitle")}
          </p>
        </div>
        <div className="flex items-center gap-2 flex-wrap">
          <button type="button" className="l-btn" disabled={ctx.disabled} onClick={() => void exportIni()}>
            <Download size={14} /> {uiT("graphics.exportIni")}
          </button>
          <button type="button" className="l-btn" disabled={ctx.disabled} onClick={() => void importIni()}>
            <Upload size={14} /> {uiT("graphics.importIni")}
          </button>
          <button type="button" className="l-btn" disabled={ctx.disabled} onClick={openResetModal}>
            <RotateCcw size={14} /> {uiT("graphics.resetAll")}
          </button>
        </div>
      </div>

      <p
        className="l-card-2 px-3 py-2 text-xs leading-snug"
        style={{ color: "var(--text-muted)" }}
      >
        {uiT("graphics.autoVsDefaultGuide")}
      </p>

      {/* Sticky quick-jump category pill bar */}
      <nav className="l-jump-bar flex items-center gap-1.5 overflow-x-auto" aria-label={uiT("graphics.categoriesAria")}>
        {QUICK_JUMPS.map((j) => (
          <button
            key={j.id}
            type="button"
            className="l-jump-pill"
            onClick={() => jumpToCategory(j.id)}
          >
            {uiT(j.labelKey)}
          </button>
        ))}
      </nav>

      {/* Preset cards */}
      <div id="cat-presets" className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-5 gap-3 scroll-mt-14">
        {presets.map((p) => (
          <button
            key={p.id}
            type="button"
            className="l-card p-4 text-left hover:border-[var(--accent)] transition-colors"
            disabled={ctx.disabled}
            onClick={() => void ctx.openPreset(p.id)}
          >
            <div className="font-bold text-[15px] leading-tight">{p.title}</div>
            <p className="text-xs mt-1.5 leading-snug" style={{ color: "var(--text-muted)" }}>
              {p.desc}
            </p>
            <span className="text-xs font-bold mt-3 inline-block" style={{ color: "var(--accent-2)" }}>
              {uiT("graphics.previewDiff")}
            </span>
          </button>
        ))}
      </div>

      {/* Live Output -> Render readout */}
      <Card
        title={uiT("graphics.outputRenderTitle")}
        subtitle={uiT("graphics.outputRenderSub")}
      >
        <div className="tnum text-xl font-bold">{readout.label}</div>
        <p className="text-xs mt-1" style={{ color: "var(--text-muted)" }}>
          {(() => {
            if (upValue === "off") {
              const sm = ctx.currentValue("scaling_mode");
              return uiT("graphics.activeScalerGameDefault", {
                mode: !sm || sm === "default" ? uiT("common.gameDefault") : sm,
              });
            }
            const um = ctx.currentValue("upscaler_mode");
            const modeText = !um || um === "default" || um === "auto" ? uiT("common.autoPerfDefault") : um;
            const scalerText =
              upValue === "" || upValue === "default"
                ? uiT("common.autoByGpu")
                : ctx.currentValue("upscaler") ?? "";
            return uiT("graphics.activeScaler", { scaler: scalerText, mode: modeText });
          })()}
        </p>
        {needsSdkNotice && (
          <p className="text-sm mt-2 flex items-center gap-2 flex-wrap" style={{ color: sdkMissing ? "var(--warn)" : "var(--ok)" }}>
            {sdkMissing ? <AlertTriangle size={15} /> : <CheckCircle2 size={15} />}
            {ctx.sdkScan
              ? sdkMissing
                ? uiT("graphics.sdkUnavailable")
                : uiT("graphics.sdkDetected", {
                    xessSr: ctx.sdkScan.xessSrReady ? "✓" : "✗",
                    xessFg: ctx.sdkScan.xessFgReady ? "✓" : "✗",
                    fsr: ctx.sdkScan.fsrReady ? "✓" : "✗",
                    dlssSr: ctx.sdkScan.dlssSrReady ? "✓" : "✗",
                    dlssFg: ctx.sdkScan.dlssFgReady ? "✓" : "✗",
                  })
              : uiT("graphics.scanningSdkDlls")}
          </p>
        )}
      </Card>

      {/* Category cards */}
      {CATEGORIES.map((c) => {
        const mod = categoryModified(c);
        return (
          <Card
            key={c.id}
            id={c.id}
            title={
              <span className="flex items-center gap-2 flex-wrap">
                {uiT(c.titleKey)}
                {mod > 0 && (
                  <span className="l-badge tnum" style={{ color: "var(--warn)", borderColor: "var(--warn)" }}>
                    {uiT("graphics.modifiedCount", { count: mod })}
                  </span>
                )}
              </span>
            }
            subtitle={uiT(c.subtitleKey)}
            right={
              <button
                type="button"
                className="l-btn !min-h-[28px]"
                disabled={ctx.disabled || mod === 0}
                onClick={() => void revertCategory(c)}
              >
                <RotateCcw size={13} /> {uiT("common.revert")}
              </button>
            }
          >
            {(c.settings ?? []).map((k) => {
              const s = settingByKey.get(k);
              if (!s || s.noReader) return null;
              return <SettingControl key={k} setting={s} />;
            })}
            {c.id === "cat-upscaling" && (() => {
              const fgMode = ctx.currentValue("frame_generation");
              const um = ctx.currentValue("upscaler_mode");
              const showUmaFgWarn = !!ctx.hardware?.isUma && (fgMode === "3x" || fgMode === "4x");
              const showNativeFgWarn = um === "native" && (fgMode === "2x" || fgMode === "3x" || fgMode === "4x");
              if (!showUmaFgWarn && !showNativeFgWarn) return null;
              return (
                <div className="flex flex-col gap-2 mt-3">
                  {showUmaFgWarn && (
                    <p
                      className="l-card-2 px-3 py-2 text-xs leading-snug flex items-start gap-2"
                      style={{ borderColor: "var(--warn)", color: "var(--warn)" }}
                      role="alert"
                    >
                      <AlertTriangle size={14} className="flex-none mt-0.5" />
                      <span>{uiT("graphics.umaFgHighWarn")}</span>
                    </p>
                  )}
                  {showNativeFgWarn && (
                    <p
                      className="l-card-2 px-3 py-2 text-xs leading-snug flex items-start gap-2"
                      style={{ borderColor: "var(--warn)", color: "var(--warn)" }}
                      role="alert"
                    >
                      <AlertTriangle size={14} className="flex-none mt-0.5" />
                      <span>{uiT("graphics.nativeFgWarn")}</span>
                    </p>
                  )}
                </div>
              );
            })()}
            {(c.starts ?? []).map((k) => {
              const st = startByKey.get(k);
              if (!st) return null;
              if (k === "stream_budget") return <StreamBudgetRow key={k} start={st} />;
              if (k === "panel_color") return <PanelColorRow key={k} startKey={k} />;
              return <StartControl key={k} start={st} />;
            })}
            {c.layer && (
              <>
                <KeepGraphicsPipelinesRow />
                <PipelineCacheDirRow />
                {extraLayerKeys.map((k) => (
                  <LayerTextRow key={k} settingKey={k} />
                ))}
              </>
            )}
          </Card>
        );
      })}

      {/* Any remaining picture settings / starts not bucketed above */}
      {(pictureExtras.length > 0 || startExtras.length > 0) && (
        <Card
          title={uiT("graphics.otherSettingsTitle")}
          subtitle={uiT("graphics.otherSettingsSub")}
          right={
            <button type="button" className="l-btn" onClick={() => setExtrasOpen((o) => !o)}>
              {extrasOpen ? uiT("common.collapse") : uiT("common.expand")}
            </button>
          }
        >
          {extrasOpen ? (
            <>
              {pictureExtras.map((s) => (
                <SettingControl key={s.key} setting={s} />
              ))}
              {startExtras.map((s) => (
                <StartControl key={s.key} start={s} />
              ))}
            </>
          ) : (
            <p className="text-sm" style={{ color: "var(--text-muted)" }}>
              {uiT("graphics.otherSettingsHidden", { settings: pictureExtras.length, starts: startExtras.length })}{" "}
              <button type="button" className="underline" onClick={() => setExtrasOpen(true)}>
                {uiT("graphics.showAll")}
              </button>
            </p>
          )}
        </Card>
      )}

      {/* Collapsed Advanced drawer: experimental settings */}
      <section id="cat-advanced" className="l-card p-4 scroll-mt-14">
        <p
          className="text-xs px-3 py-2 rounded mb-3 flex gap-2 items-center"
          style={{ background: "var(--bg-card-2)", border: "1px solid var(--warn)", color: "var(--warn)" }}
          role="alert"
        >
          <AlertTriangle size={15} className="flex-none" />
          <span>{uiT("graphics.advancedWarning", { count: untested.length })}</span>
        </p>
        <button
          type="button"
          className="w-full flex items-center justify-between gap-3 text-left"
          onClick={() => setUntestedOpen((o) => !o)}
          aria-expanded={untestedOpen}
        >
          <span>
            <span className="font-bold text-[15px]">{uiT("graphics.advancedTitle", { count: untested.length })}</span>
            <span className="block text-xs mt-0.5" style={{ color: "var(--text-muted)" }}>
              {uiT("graphics.advancedSub")}
            </span>
          </span>
          <span className="l-btn !min-h-[28px]">{untestedOpen ? uiT("common.collapse") : uiT("common.expand")}</span>
        </button>
        {untestedOpen && (
          <div className="mt-3">
            <div className="flex gap-2 flex-wrap mb-2">
              {(ctx.schema.untestedTabs.length ? ctx.schema.untestedTabs : ["look.tab.quality", "look.tab.shadows", "look.tab.textures", "look.tab.water"]).map(
                (tab, i) => (
                  <button
                    key={tab}
                    type="button"
                    className={`l-btn !min-h-[28px] ${untestedTab === i ? "l-btn-primary" : ""}`}
                    onClick={() => setUntestedTab(i)}
                  >
                    {ctx.t(tab) !== tab ? ctx.t(tab) : humanizeKey(tab, ctx.t, uiT)}
                  </button>
                )
              )}
            </div>
            {untestedForTab.length ? (
              untestedForTab.map((s) => <SettingControl key={s.key} setting={s} />)
            ) : (
              <p className="text-sm py-2" style={{ color: "var(--text-muted)" }}>
                {uiT("graphics.noUntestedInTab")}
              </p>
            )}

            {/* Developer opt-in: reveal the 5 dead UNUSED_BY_TITLE_KEYS */}
            {unusedSettings.length > 0 && (
              <div className="mt-4 pt-3 border-t" style={{ borderColor: "var(--border-strong)" }}>
                <label className="flex items-center gap-2 text-xs cursor-pointer select-none" style={{ color: "var(--text-muted)" }}>
                  <input
                    type="checkbox"
                    checked={showUnused}
                    onChange={(e) => setShowUnused(e.target.checked)}
                  />
                  <span>{uiT("graphics.showUnused", { count: unusedSettings.length })}</span>
                </label>
                {showUnused && (
                  <div className="mt-2">
                    {unusedSettings.map((s) => (
                      <SettingControl key={s.key} setting={s} />
                    ))}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
      </section>

      {resetModalOpen && (
        <Modal title={uiT("graphics.resetModalTitle")} onClose={() => setResetModalOpen(false)}>
          <p className="text-sm leading-relaxed">{uiT("graphics.resetModalBody")}</p>
          {(pictureExtras.length + startExtras.length > 0 || untested.length > 0) && (
            <div className="flex flex-col gap-2 mt-4">
              {pictureExtras.length + startExtras.length > 0 && (
                <label className="flex items-center gap-2 text-sm cursor-pointer select-none">
                  <input
                    type="checkbox"
                    checked={resetIncludeOther}
                    onChange={(e) => setResetIncludeOther(e.target.checked)}
                  />
                  <span>{uiT("graphics.resetIncludeOther", { count: pictureExtras.length + startExtras.length })}</span>
                </label>
              )}
              {untested.length > 0 && (
                <label className="flex items-center gap-2 text-sm cursor-pointer select-none">
                  <input
                    type="checkbox"
                    checked={resetIncludeUntested}
                    onChange={(e) => setResetIncludeUntested(e.target.checked)}
                  />
                  <span>{uiT("graphics.resetIncludeUntested", { count: untested.length })}</span>
                </label>
              )}
            </div>
          )}
          <div className="flex gap-2 justify-end mt-5">
            <button type="button" className="l-btn" onClick={() => setResetModalOpen(false)}>
              {uiT("common.cancel")}
            </button>
            <button type="button" className="l-btn l-btn-danger" disabled={ctx.disabled} onClick={() => void confirmResetAll()}>
              {uiT("graphics.resetConfirmBtn")}
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}

function StreamBudgetRow({ start }: { start: StartDto }) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const current = (ctx.snap?.menu["stream_budget"] ?? "").trim();
  const rec = ctx.recommendedMap["stream_budget"];
  const recDiffers = rec !== undefined && rec !== current;
  const recDisplay = rec ? `${rec} MiB` : uiT("common.auto");

  return (
    <RowShell
      id="start-stream_budget"
      label={uiT("graphics.streamBudgetTitle")}
      labelTitle="menu_style.ini: stream_budget · CLI flag: --stream-budget (MiB)"
      about={uiT("graphics.streamBudgetAbout")}
      modified={current.length > 0}
      highlight={ctx.highlightKey === "stream_budget"}
    >
      <span className="l-badge l-pill-start" title={uiT("common.whenStartLaunchTip")}>
        {uiT("common.whenStart")}
      </span>
      {recDiffers && (
        <button
          type="button"
          className="l-badge"
          style={{
            color: "var(--accent-2)",
            borderColor: "var(--accent)",
            background: "transparent",
            cursor: ctx.disabled ? "not-allowed" : "pointer",
          }}
          disabled={ctx.disabled}
          onClick={() => void ctx.applyRecommendedKey("stream_budget")}
          title={uiT("common.recommendedTip", { value: recDisplay })}
        >
          {uiT("common.recommendedBadge", { value: recDisplay })}
        </button>
      )}
      <StreamBudgetControl
        value={current}
        disabled={ctx.disabled}
        ariaLabel={uiT("streamBudget.aria")}
        onCommit={(next) => void ctx.setStartValue(start, next)}
        onError={(msg) => ctx.notify(msg)}
      />
    </RowShell>
  );
}

function KeepGraphicsPipelinesRow() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  // M6: Engine reads [layer] keep_graphics_pipelines ONLY when exact "on".
  const raw = (ctx.snap?.layer["keep_graphics_pipelines"] ?? "").trim();
  const isOn = raw === "on";
  const envVal = ctx.activeEnv["LARP_KEEP_GRAPHICS_PIPELINES"];

  return (
    <RowShell
      id="setting-keep_graphics_pipelines"
      label={uiT("graphics.keepPipelinesTitle")}
      labelTitle={`[layer] keep_graphics_pipelines · ${
        envVal !== undefined
          ? uiT("common.envVarActive", { name: "LARP_KEEP_GRAPHICS_PIPELINES", value: envVal })
          : uiT("common.envVarNotSet", { name: "LARP_KEEP_GRAPHICS_PIPELINES" })
      }`}
      about={uiT("graphics.keepPipelinesAbout")}
      modified={isOn}
      highlight={ctx.highlightKey === "keep_graphics_pipelines"}
    >
      <span className="l-badge l-pill-start" title={uiT("common.whenStartDeviceTip")}>
        {uiT("common.whenStart")}
      </span>
      {envVal !== undefined && (
        <span
          className="l-badge tnum"
          style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
          title={uiT("common.envOverrideTip", { name: "LARP_KEEP_GRAPHICS_PIPELINES", value: envVal })}
        >
          {uiT("common.envPrefix", { name: "LARP_KEEP_GRAPHICS_PIPELINES" })}
        </span>
      )}
      <SegmentedControl
        options={[
          { value: "off", label: uiT("common.off") },
          { value: "on", label: uiT("common.on") },
        ]}
        value={isOn ? "on" : "off"}
        disabled={ctx.disabled}
        ariaLabel={uiT("graphics.keepPipelinesTitle")}
        onChange={(v) => void ctx.patch({ layer: { keep_graphics_pipelines: v === "on" ? "on" : "" } })}
      />
    </RowShell>
  );
}

function PipelineCacheDirRow() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [draft, setDraft] = useState<string | null>(null);
  const stored = ctx.snap?.layer["pipeline_cache_dir"] ?? "";
  const value = draft ?? stored;
  const envVal = ctx.activeEnv["LARP_PIPELINE_CACHE_DIR"];

  const browse = async () => {
    try {
      const picked = await open({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      setDraft(null);
      await ctx.patch({ layer: { pipeline_cache_dir: picked } });
      ctx.notify(uiT("graphics.pipelineDirUpdated"));
    } catch (e) {
      ctx.notify(uiT("play.folderPickerFailed", { error: errText(e) }));
    }
  };

  return (
    <RowShell
      id="setting-pipeline_cache_dir"
      label={uiT("graphics.pipelineDirTitle")}
      labelTitle={`[layer] pipeline_cache_dir · ${
        envVal !== undefined
          ? uiT("common.envVarActive", { name: "LARP_PIPELINE_CACHE_DIR", value: envVal })
          : uiT("common.envVarNotSet", { name: "LARP_PIPELINE_CACHE_DIR" })
      }`}
      about={uiT("graphics.pipelineDirAbout")}
      modified={stored.trim().length > 0}
      highlight={ctx.highlightKey === "pipeline_cache_dir"}
    >
      <span className="l-badge l-pill-start" title={uiT("common.whenStartDeviceTip")}>
        {uiT("common.whenStart")}
      </span>
      {envVal !== undefined && (
        <span
          className="l-badge tnum"
          style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
          title={uiT("common.envOverrideTip", { name: "LARP_PIPELINE_CACHE_DIR", value: envVal })}
        >
          {uiT("common.envPrefix", { name: "LARP_PIPELINE_CACHE_DIR" })}
        </span>
      )}
      <div className="flex items-center gap-1.5">
        <input
          className="l-input min-w-[230px] tnum"
          value={value}
          placeholder={
            ctx.resolved?.cacheDir
              ? uiT("graphics.pipelineDirPlaceholder", { path: ctx.resolved.cacheDir })
              : uiT("graphics.pipelineDirDefaultPlaceholder")
          }
          disabled={ctx.disabled}
          aria-label={uiT("graphics.pipelineDirTitle")}
          onChange={(e) => setDraft(e.target.value)}
          onBlur={() => {
            if (draft !== null && draft.trim() !== stored.trim()) {
              void ctx.patch({ layer: { pipeline_cache_dir: draft.trim() } }).then(() => setDraft(null));
            }
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") (e.target as HTMLInputElement).blur();
          }}
        />
        <button
          type="button"
          className="l-btn !px-2.5"
          disabled={ctx.disabled}
          aria-label={uiT("graphics.pipelineDirBrowseAria")}
          title={uiT("graphics.chooseFolder")}
          onClick={() => void browse()}
        >
          <FolderOpen size={15} />
        </button>
        {stored.trim().length > 0 && (
          <button
            type="button"
            className="l-btn !px-2"
            disabled={ctx.disabled}
            aria-label={uiT("graphics.pipelineDirClearAria")}
            title={uiT("graphics.pipelineDirResetTip")}
            onClick={() => {
              setDraft(null);
              void ctx.patch({ layer: { pipeline_cache_dir: "" } });
            }}
          >
            <X size={14} />
          </button>
        )}
      </div>
    </RowShell>
  );
}

function LayerTextRow({ settingKey }: { settingKey: string }) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [draft, setDraft] = useState<string | null>(null);
  const value = draft ?? ctx.currentValue(settingKey) ?? "";
  const label = humanizeKey(settingKey, ctx.t, uiT);
  return (
    <RowShell
      id={`setting-${settingKey}`}
      label={label}
      about={uiT("graphics.layerStoredAbout")}
      modified={value.trim().length > 0}
      highlight={ctx.highlightKey === settingKey}
    >
      <input
        className="l-input min-w-[240px] tnum"
        value={value}
        disabled={ctx.disabled}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={() => {
          if (draft !== null && draft !== (ctx.currentValue(settingKey) ?? "")) {
            void ctx.patch({ layer: { [settingKey]: draft } }).then(() => setDraft(null));
          }
        }}
        aria-label={label}
      />
    </RowShell>
  );
}

function PanelColorRow({ startKey }: { startKey: string }) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const start = ctx.schema?.starts.find((s) => s.key === startKey);
  if (!start) return null;
  const rawCurrent = ctx.currentValue(startKey) ?? start.defaultValue;
  const current = start.values.some((v) => v.value === rawCurrent) ? rawCurrent : start.defaultValue;
  const activeEnvVal = start.first ? ctx.activeEnv[start.first] : undefined;
  const swatches: Record<string, string> = {
    auto: "linear-gradient(135deg, #38bdf8 0%, #34d399 50%, #f43f5e 100%)",
    cobalt: "#38bdf8",
    emerald: "#34d399",
    crimson: "#f43f5e",
    graphite: "#94a3b8",
  };
  return (
    <RowShell
      id={`start-${startKey}`}
      label={uiT("graphics.panelColorTitle")}
      labelTitle={
        start.first
          ? activeEnvVal !== undefined
            ? uiT("common.envVarActive", { name: start.first, value: activeEnvVal })
            : uiT("common.envVarNotSet", { name: start.first })
          : undefined
      }
      about={uiT("graphics.panelColorAbout")}
      modified={ctx.isModified(startKey, start.defaultValue)}
      highlight={ctx.highlightKey === startKey}
    >
      {start.first && activeEnvVal !== undefined && (
        <span
          className="l-badge tnum"
          style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
          title={uiT("common.envOverrideTip", { name: start.first, value: activeEnvVal })}
        >
          {uiT("common.envPrefix", { name: start.first })}
        </span>
      )}
      <div className="flex items-center gap-1.5 flex-wrap justify-end max-w-[520px]">
        {start.values.map((v) => {
          const active = current === v.value;
          const label = ctx.t(v.labelKey) !== v.labelKey ? ctx.t(v.labelKey) : humanizeKey(v.value, ctx.t, uiT);
          return (
            <button
              key={v.value}
              type="button"
              className="l-btn !px-2 !py-1 !min-h-[28px]"
              style={
                active
                  ? {
                      borderColor: "var(--accent)",
                      background: "var(--accent-soft)",
                      boxShadow: "0 0 0 1px var(--accent)",
                    }
                  : undefined
              }
              disabled={ctx.disabled}
              title={label}
              aria-label={uiT("graphics.panelColorAria", { label })}
              aria-pressed={active}
              onClick={() => void ctx.setStartValue(start, v.value)}
            >
              <span
                className="inline-block w-3.5 h-3.5 rounded-sm border"
                style={{
                  background: swatches[v.value] ?? "#888",
                  borderColor: "var(--border-strong)",
                }}
              />
              <span className="text-[11px]">{label}</span>
            </button>
          );
        })}
      </div>
    </RowShell>
  );
}
