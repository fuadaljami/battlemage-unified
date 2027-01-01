import { useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Lock, X } from "lucide-react";
import { LauncherContext, useLauncher } from "../context";
import type { GpuVendor, SettingDto, StartDto } from "../ipc-contract";
import { humanizeKey } from "../lib/format";
import type { UiKey, UiTranslateFn } from "../lib/i18n";

export function Card({
  id,
  title,
  subtitle,
  right,
  children,
  className = "",
}: {
  id?: string;
  title?: ReactNode;
  subtitle?: ReactNode;
  right?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <section id={id} className={`l-card p-4 scroll-mt-14 ${className}`}>
      {(title || right) && (
        <div className="flex items-start justify-between gap-3 mb-3 flex-wrap">
          <div className="min-w-0 flex-1">
            {title && <h3 className="font-bold text-[15px] leading-tight">{title}</h3>}
            {subtitle && (
              <p className="text-xs mt-0.5" style={{ color: "var(--text-muted)" }}>
                {subtitle}
              </p>
            )}
          </div>
          {right && <div className="flex items-center gap-2 flex-wrap">{right}</div>}
        </div>
      )}
      {children}
    </section>
  );
}

export function Modal({
  title,
  children,
  onClose,
  wide = false,
  headerActions,
}: {
  title: string;
  children: ReactNode;
  onClose: () => void;
  wide?: boolean;
  headerActions?: ReactNode;
}) {
  const ctx = useContext(LauncherContext);
  const closeLabel = ctx?.uiT("common.close") ?? "Close";
  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
      style={{ background: "rgba(0,0,0,0.62)" }}
      role="dialog"
      aria-modal="true"
      aria-label={title}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className={`l-card w-full ${wide ? "max-w-3xl" : "max-w-lg"} max-h-[86vh] flex flex-col p-5`}
        style={{ background: "var(--bg-card)", boxShadow: "var(--shadow)" }}
      >
        <div className="flex items-center justify-between gap-3 mb-3 flex-none flex-wrap">
          <h2 className="font-bold text-lg">{title}</h2>
          <div className="flex items-center gap-2 flex-none">
            {headerActions}
            <button type="button" className="l-btn l-btn-ghost !px-2" onClick={onClose} aria-label={closeLabel}>
              <X size={18} />
            </button>
          </div>
        </div>
        <div className="overflow-y-auto min-h-0">{children}</div>
      </div>
    </div>
  );
}

export function WhenPill({ setting }: { setting: SettingDto }) {
  const { uiT } = useLauncher();
  const w = setting.when;
  if (w.kind === "now") {
    return (
      <span className="l-badge l-pill-now" title={uiT("common.whenNowTip")}>
        {uiT("common.whenNow")}
      </span>
    );
  }
  if (w.kind === "reset") {
    return (
      <span className="l-badge l-pill-reset" title={uiT("common.whenResetTip")}>
        {uiT("common.whenReset")}
      </span>
    );
  }
  return (
    <span className="l-badge l-pill-start" title={w.reason}>
      {uiT("common.whenStart")}
    </span>
  );
}

export interface SegOption {
  value: string;
  label: string;
}

export function SegmentedControl({
  options,
  value,
  disabled,
  ariaLabel,
  onChange,
}: {
  options: SegOption[];
  value: string;
  disabled?: boolean;
  ariaLabel: string;
  onChange: (value: string) => void;
}) {
  return (
    <div className="l-seg" role="group" aria-label={ariaLabel}>
      {options.map((opt) => {
        const active = opt.value === value;
        return (
          <button
            key={opt.value}
            type="button"
            className={`l-seg-btn ${active ? "l-seg-btn-active" : ""}`}
            aria-pressed={active}
            disabled={disabled}
            onClick={() => {
              if (!active) onChange(opt.value);
            }}
          >
            {opt.label}
          </button>
        );
      })}
    </div>
  );
}

export interface SliderStop {
  value: string;
  label: string;
}

export function DiscreteSlider({
  stops,
  value,
  disabled,
  ariaLabel,
  onChange,
  isDefault,
  resetLabel,
  onResetDefault,
}: {
  stops: SliderStop[];
  value: string;
  disabled?: boolean;
  ariaLabel: string;
  onChange: (value: string) => void;
  isDefault?: boolean;
  resetLabel?: string;
  onResetDefault?: () => void;
}) {
  const ctx = useContext(LauncherContext);
  const resolvedResetLabel = resetLabel ?? ctx?.uiT("common.default") ?? "Default";
  const exactIdx = stops.findIndex((s) => s.value === value);
  const currentIdx = exactIdx >= 0 ? exactIdx : 0;
  const [draftIdx, setDraftIdx] = useState<number | null>(null);
  const draggingRef = useRef(false);

  useEffect(() => {
    setDraftIdx(null);
  }, [value]);

  const activeIdx = draftIdx ?? currentIdx;
  const activeStop = stops[activeIdx] ?? { value, label: value || resolvedResetLabel };
  const displayLabel = exactIdx < 0 && draftIdx === null ? value || activeStop.label : activeStop.label;

  const commit = (idx: number) => {
    const next = stops[idx];
    setDraftIdx(null);
    if (next && next.value !== value) {
      onChange(next.value);
    }
  };

  return (
    <div className="flex items-center gap-2">
      <input
        type="range"
        className="w-[132px]"
        min={0}
        max={Math.max(0, stops.length - 1)}
        step={1}
        value={activeIdx}
        disabled={disabled}
        aria-label={ariaLabel}
        onPointerDown={() => {
          draggingRef.current = true;
        }}
        onChange={(e) => {
          const idx = Number(e.target.value);
          setDraftIdx(idx);
          if (!draggingRef.current) {
            commit(idx);
          }
        }}
        onPointerUp={(e) => {
          draggingRef.current = false;
          commit(Number((e.target as HTMLInputElement).value));
        }}
        onPointerCancel={() => {
          draggingRef.current = false;
          setDraftIdx(null);
        }}
        onBlur={() => {
          if (draftIdx !== null) {
            draggingRef.current = false;
            commit(draftIdx);
          }
        }}
      />
      <span
        className="tnum text-xs font-semibold min-w-[78px] text-right px-2 py-1 rounded"
        style={{
          background: "var(--bg-input)",
          border: "var(--border-width) solid var(--border)",
          color: "var(--text)",
        }}
      >
        {displayLabel}
      </span>
      {onResetDefault && !isDefault && (
        <button
          type="button"
          className="l-btn !px-2 !py-0.5 !min-h-[26px] text-[11px]"
          disabled={disabled}
          title={ctx ? ctx.uiT("common.resetTo", { label: resolvedResetLabel }) : `Reset to ${resolvedResetLabel}`}
          onClick={onResetDefault}
        >
          {resolvedResetLabel}
        </button>
      )}
    </div>
  );
}

export const STREAM_BUDGET_PRESETS = [2048, 3072, 4096, 6144, 8192] as const;

export function StreamBudgetControl({
  value,
  disabled,
  autoLabel,
  ariaLabel,
  onCommit,
  onError,
}: {
  value: string;
  disabled?: boolean;
  autoLabel?: string;
  ariaLabel?: string;
  onCommit: (next: string) => void;
  onError?: (msg: string) => void;
}) {
  const ctx = useContext(LauncherContext);
  const uiT = ctx?.uiT;
  const resolvedAutoLabel = autoLabel ?? uiT?.("common.auto") ?? "Auto";
  const resolvedAriaLabel = ariaLabel ?? uiT?.("streamBudget.aria") ?? "Stream Budget (MiB)";
  const normalized = value.trim();
  const [draft, setDraft] = useState<string>(normalized);

  useEffect(() => {
    setDraft(normalized);
  }, [normalized]);

  const commitCustom = (raw: string) => {
    const trimmed = raw.trim();
    if (trimmed === "" || trimmed.toLowerCase() === "auto" || trimmed.toLowerCase() === "default") {
      setDraft("");
      if (normalized !== "") onCommit("");
      return;
    }
    if (!/^\d+$/.test(trimmed)) {
      onError?.(
        uiT?.("streamBudget.errInvalid") ??
          "Stream Budget must be blank (Auto) or a whole number in MiB (1–1048576)."
      );
      setDraft(normalized);
      return;
    }
    const n = Number(trimmed);
    if (!Number.isSafeInteger(n) || n < 1 || n > 1048576) {
      onError?.(
        uiT?.("streamBudget.errRange") ??
          "Stream Budget must be between 1 and 1048576 MiB (use Auto to clear, never 0)."
      );
      setDraft(normalized);
      return;
    }
    const clean = String(n);
    setDraft(clean);
    if (clean !== normalized) onCommit(clean);
  };

  return (
    <div className="flex flex-col items-end gap-1.5">
      <div className="flex items-center gap-1 flex-wrap justify-end">
        <button
          type="button"
          className={`l-btn !px-2 !py-0.5 !min-h-[26px] text-[11px] ${normalized === "" ? "l-btn-primary" : ""}`}
          disabled={disabled}
          aria-pressed={normalized === ""}
          onClick={() => {
            setDraft("");
            if (normalized !== "") onCommit("");
          }}
        >
          {resolvedAutoLabel}
        </button>
        {STREAM_BUDGET_PRESETS.map((mib) => {
          const s = String(mib);
          const active = normalized === s;
          return (
            <button
              key={mib}
              type="button"
              className={`l-btn !px-2 !py-0.5 !min-h-[26px] text-[11px] tnum ${active ? "l-btn-primary" : ""}`}
              disabled={disabled}
              aria-pressed={active}
              onClick={() => {
                setDraft(s);
                if (!active) onCommit(s);
              }}
            >
              {mib}
            </button>
          );
        })}
      </div>
      <div className="flex items-center gap-1.5">
        <input
          type="number"
          inputMode="numeric"
          min={1}
          max={1048576}
          step={1}
          className="l-input !py-1 !min-h-[28px] w-[132px] text-xs tnum"
          value={draft}
          placeholder={uiT?.("streamBudget.placeholder") ?? "Custom MiB (Auto)"}
          disabled={disabled}
          aria-label={resolvedAriaLabel}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              commitCustom(draft);
            }
          }}
          onBlur={() => {
            if (draft.trim() !== normalized) {
              commitCustom(draft);
            }
          }}
        />
        <span className="text-[11px] tnum" style={{ color: "var(--text-faint)" }}>
          MiB
        </span>
        {draft.trim() !== normalized && (
          <button
            type="button"
            className="l-btn l-btn-primary !px-2 !py-0.5 !min-h-[26px] text-[11px]"
            disabled={disabled}
            onClick={() => commitCustom(draft)}
          >
            {uiT?.("common.apply") ?? "Apply"}
          </button>
        )}
      </div>
    </div>
  );
}

export function RowShell({
  id,
  label,
  labelTitle,
  about,
  badge,
  modified,
  dimmed,
  children,
  highlight,
}: {
  id?: string;
  label: string;
  labelTitle?: string;
  about?: string;
  badge?: ReactNode;
  modified?: boolean;
  dimmed?: boolean;
  children: ReactNode;
  highlight?: boolean;
}) {
  const ctx = useContext(LauncherContext);
  const modifiedLabel = ctx?.uiT("common.modifiedFromDefault") ?? "Modified from default";
  return (
    <div
      id={id}
      className={`flex items-start justify-between gap-4 py-2.5 border-b last:border-b-0 ${highlight ? "l-flash rounded px-1" : ""} ${dimmed ? "opacity-55 hover:opacity-90 transition-opacity" : ""}`}
      style={{ borderColor: "var(--border)" }}
    >
      <div className="min-w-0">
        <div className="flex items-center gap-2 flex-wrap">
          <span
            className={`font-semibold text-[13px] ${labelTitle ? "cursor-help" : ""}`}
            title={labelTitle}
          >
            {label}
          </span>
          {badge}
          {modified && (
            <span
              className="l-dot"
              style={{ background: "var(--warn)" }}
              title={modifiedLabel}
              aria-label={modifiedLabel}
            />
          )}
        </div>
        {about && (
          <p className="text-xs mt-0.5 leading-snug" style={{ color: "var(--text-muted)" }}>
            {about}
          </p>
        )}
      </div>
      <div className="flex items-center gap-2 flex-none flex-wrap justify-end">{children}</div>
    </div>
  );
}

const VENDOR_LOCKS: Record<string, { vendor: GpuVendor; vendorName: string; badgeKey: UiKey }> = {
  reflex: { vendor: "nvidia", vendorName: "NVIDIA", badgeKey: "common.nvidiaOnly" },
  nvapi_cvv: { vendor: "nvidia", vendorName: "NVIDIA", badgeKey: "common.nvidiaOnly" },
  fg_backend: { vendor: "nvidia", vendorName: "NVIDIA", badgeKey: "common.nvidiaOnly" },
  antilag2: { vendor: "amd", vendorName: "AMD", badgeKey: "common.amdOnly" },
};

const SLIDER_SETTING_KEYS = new Set([
  "frame_rate",
  "hdr_paper_white",
  "hdr_peak_nits",
  "exposure",
  "gamma",
  "fov_third_on_foot",
  "fov_third_vehicle",
  "fov_first_on_foot",
  "fov_first_vehicle",
  "upscaler_sharpening",
  "hud_scale",
  "motion_blur_limit",
  "motion_blur_scale",
]);

const SLIDER_START_KEYS = new Set([
  "panel_scale",
  "panel_opacity",
  "sensitivity",
  "haptics_gain",
]);

const START_ABOUT: Record<string, string> = {
  advisor:
    "Show performance and setup tips in the overlay. (Environment override LARP_NO_ADVISOR=1 is inverted and forces it off.)",
  stream_budget: "Maximum texture/asset streaming pool; leave uncapped unless tuning VRAM pressure.",
  card_budget: "Override GPU video-memory budget reported to the title.",
  fg_backend: "NVIDIA DLSS only. Pacing backend for DLSS generated frames: Built-in (NGX) or NVIDIA Streamline.",
  mfg_unlocker: "Enable multi-frame generation unlock on supported drivers.",
  display_mode: "Window presentation mode on launch.",
  stretch: "Stretch output to fill the display window.",
  perf_overlay: "Overlay preset at launch (Off, Minimal, Horizontal Bar, Normal, or Dev).",
  panel_corner: "Screen corner anchor for the performance overlay (also selects Top or Bottom edge for Horizontal Bar).",
  panel_scale: "Scale factor for the in-game overlay panel.",
  panel_opacity: "Background opacity for the in-game overlay panel.",
  panel_graph: "Show the live frame-time graph in Horizontal Bar, Normal, and Dev presets.",
  panel_vram: "Show GPU usage and VRAM budget telemetry in Horizontal Bar, Normal, and Dev presets.",
  panel_fg: "Show frame-generation status in Horizontal Bar, Normal, and Dev presets.",
  panel_small_detail: "Include 1% low FPS in the Minimal overlay pill.",
  sensitivity: "Mouse look sensitivity multiplier.",
  invert_y: "Invert vertical mouse look axis.",
  wheel_invert: "Invert scroll wheel direction for weapon/radio cycling.",
  vehicle_auto_center: "Automatically re-center the camera while driving.",
  controls: "Force mouse & keyboard, gamepad, or auto-switch on input.",
  prompts: "Choose which button icons are shown on screen.",
  ds_triggers: "DualSense adaptive trigger effects.",
  ds_trigger_strength: "Resistance strength of DualSense adaptive triggers.",
  ds_lightbar: "DualSense controller lightbar color mode.",
  ds_haptics: "DualSense advanced haptic feedback.",
  haptics_gain: "DualSense haptics output gain in decibels (dB).",
};

function formatChoiceLabel(
  text: string,
  t: (key: string) => string,
  uiT: UiTranslateFn
): string {
  const low = text.toLowerCase();
  if (low === "default") return uiT("common.auto");
  if (low === "centered") return uiT("common.centered");
  if (low === "screen edges") return uiT("common.screenEdges");
  const slug = low.replace(/[\s-]+/g, "_");
  const schemaKey = `menu.choice.${slug}`;
  const schemaHit = t(schemaKey);
  if (schemaHit !== schemaKey) return schemaHit;
  if (low === "off") return uiT("common.off");
  if (low === "on") return uiT("common.on");
  if (low === "boost") return uiT("common.boost");
  if (low === "full") return uiT("common.full");
  return text;
}

function formatSettingSliderLabel(key: string, value: string, uiT: UiTranslateFn): string {
  if (value === "" || value === "default") return uiT("common.auto");
  if (key === "hdr_paper_white" || key === "hdr_peak_nits") return `${value} nits`;
  if (key === "exposure") return `${value} EV`;
  if (key === "gamma") {
    const n = Number(value);
    return Number.isFinite(n) ? `${value} (${(n * 0.0533 + 1.6).toFixed(2)})` : value;
  }
  if (key.startsWith("fov_")) return `${value}°`;
  if (key === "upscaler_sharpening") return value === "off" ? uiT("common.off") : value;
  return value;
}

const START_CHOICE_LABELS: Record<string, string> = {
  off: "Off",
  on: "On",
  auto: "Auto",
  xbox: "Xbox",
  playstation: "PlayStation",
  keyboard: "Keyboard",
  strong: "Strong",
  medium: "Medium",
  weak: "Weak",
};

function formatStartChoiceLabel(
  start: StartDto,
  choice: { value: string; labelKey: string },
  t: (key: string) => string,
  uiT: UiTranslateFn
): string {
  if (start.key === "stream_budget" && choice.value === "") {
    return uiT("common.autoUncapped");
  }
  if (start.key === "card_budget" && choice.value === "") {
    return uiT("common.auto");
  }
  const translated = t(choice.labelKey);
  if (translated !== choice.labelKey) {
    const tLow = translated.trim().toLowerCase();
    return START_CHOICE_LABELS[tLow] ?? translated;
  }
  if (choice.labelKey === "look.fg_backend.larp") return uiT("common.builtInNgx");
  if (start.key === "haptics_gain") {
    const n = Number(choice.value);
    return Number.isFinite(n) ? (n > 0 ? `+${n} dB` : `${n} dB`) : choice.value;
  }
  const raw = choice.value.trim();
  if (!raw) return uiT("common.auto");
  const low = raw.toLowerCase();
  if (low === "off") return uiT("common.off");
  if (low === "on") return uiT("common.on");
  if (low === "auto") return uiT("common.auto");
  if (START_CHOICE_LABELS[low]) return START_CHOICE_LABELS[low];
  return raw;
}

function canUseSegmented(options: SegOption[], key: string): boolean {
  if (key === "frame_generation") return options.length >= 2 && options.length <= 6;
  if (options.length < 2 || options.length > 4) return false;
  const maxLen = Math.max(...options.map((o) => o.label.length));
  const totalLen = options.reduce((acc, o) => acc + o.label.length, 0);
  return maxLen <= 16 && totalLen <= 46;
}

function ActiveEnvPill({ envName, activeValue }: { envName: string; activeValue: string }) {
  const { uiT } = useLauncher();
  const invertedNote = envName === "LARP_NO_ADVISOR" ? uiT("common.envAdvisorInverted") : "";
  return (
    <span
      className="l-badge tnum"
      style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
      title={`${uiT("common.envOverrideTip", { name: envName, value: activeValue })}${invertedNote}`}
    >
      {uiT("common.envPrefix", { name: envName })}
    </span>
  );
}

function normalizeSliderSettingValue(setting: SettingDto, raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "default") return "default";
  if (setting.choices.some((c) => c.text === trimmed)) return trimmed;
  // Handle human-readable layer_default strings like "0.0 EV" or "150 nits".
  const stripped = trimmed.replace(/\s*(EV|nits)$/i, "").trim();
  if (setting.choices.some((c) => c.text === stripped)) return stripped;
  return "default";
}

/** Control for a schema setting: tactile segmented pills (2–4 choices / FG multipliers),
 *  range slider with live value readout (numeric scales), or select/text fallback. */
export function SettingControl({ setting }: { setting: SettingDto }) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const rawCurrent = ctx.currentValue(setting.key);
  const current = rawCurrent && rawCurrent.trim() !== "" ? rawCurrent : "default";
  const modified = ctx.isModified(setting.key, "default");
  const rec = ctx.recommendedMap[setting.key];
  const recDiffers = rec !== undefined && rec !== current;
  const hasChoices = setting.choices.length > 0;
  const isLayerDefault = setting.defaultValue !== null;
  const shortDefaultLabel = isLayerDefault ? uiT("common.auto") : uiT("common.gameDefault");
  const defaultDisplayLabel = isLayerDefault
    ? setting.defaultValue && setting.defaultValue.toLowerCase() !== "auto"
      ? uiT("common.autoValue", { value: setting.defaultValue })
      : uiT("common.auto")
    : uiT("common.gameDefault");
  const controlDisabled = ctx.hardLocked || setting.noReader;

  const tLabelKey = `setting.${setting.key}.label`;
  const tLabel = ctx.t(tLabelKey);
  const displayLabel = tLabel !== tLabelKey ? tLabel : setting.label || humanizeKey(setting.key, ctx.t, uiT);
  const tAboutKey = `setting.${setting.key}.about`;
  const tAbout = ctx.t(tAboutKey);
  const displayAbout = tAbout !== tAboutKey ? tAbout : setting.about;

  const activeEnvVal =
    setting.env && setting.env.startsWith("LARP_") ? ctx.activeEnv[setting.env] : undefined;
  const labelTitle = setting.env
    ? activeEnvVal !== undefined
      ? uiT("common.envVarActive", { name: setting.env, value: activeEnvVal })
      : uiT("common.envVarNotSet", { name: setting.env })
    : undefined;

  const vendorLock = VENDOR_LOCKS[setting.key];
  const vendorBadge = vendorLock ? uiT(vendorLock.badgeKey) : "";
  const vendorMismatch =
    !!vendorLock &&
    !!ctx.hardware &&
    ctx.hardware.vendor !== "unknown" &&
    ctx.hardware.vendor !== vendorLock.vendor;

  // M10: Always expose a "default" stop on numeric/choice sliders so resetting writes wire value "default".
  const sliderStops = useMemo<SliderStop[] | null>(() => {
    if (!SLIDER_SETTING_KEYS.has(setting.key) || !hasChoices) return null;
    const base: SliderStop[] = [];
    if (!setting.choices.some((c) => c.text === "default")) {
      base.push({ value: "default", label: shortDefaultLabel });
    }
    for (const c of setting.choices) {
      base.push({
        value: c.text,
        label: formatSettingSliderLabel(setting.key, c.text, uiT),
      });
    }
    return base;
  }, [setting, hasChoices, shortDefaultLabel, uiT]);

  const segOptions = useMemo<SegOption[] | null>(() => {
    if (sliderStops || !hasChoices) return null;
    const opts = setting.choices.map((c) => ({
      value: c.text,
      label: formatChoiceLabel(c.text, ctx.t, uiT),
    }));
    return canUseSegmented(opts, setting.key) ? opts : null;
  }, [sliderStops, hasChoices, setting.choices, setting.key, ctx.t, uiT]);

  const effectiveSliderVal = sliderStops ? normalizeSliderSettingValue(setting, current) : current;
  const effectiveSegVal =
    segOptions &&
    current === "default" &&
    setting.defaultValue &&
    segOptions.some((o) => o.value === setting.defaultValue)
      ? setting.defaultValue
      : current;
  const recDisplay = !rec || rec === "default" ? shortDefaultLabel : rec;

  return (
    <RowShell
      id={`setting-${setting.key}`}
      label={displayLabel}
      labelTitle={labelTitle}
      about={
        setting.defaultValue && setting.defaultValue.toLowerCase() !== "auto"
          ? `${displayAbout}${displayAbout ? " " : ""}${uiT("common.autoSentence", { value: setting.defaultValue })}`
          : displayAbout
      }
      badge={
        vendorLock ? (
          <span
            className="l-badge"
            style={{
              color: vendorMismatch ? "var(--text-faint)" : "var(--text-muted)",
              borderColor: "var(--border-strong)",
            }}
            title={
              vendorMismatch
                ? uiT("common.vendorRequiresGpu", {
                    vendor: vendorLock.vendorName,
                    gpu: ctx.hardware?.gpuName ?? ctx.hardware?.vendor ?? "",
                  })
                : vendorBadge
            }
          >
            {vendorBadge}
          </span>
        ) : undefined
      }
      modified={modified}
      dimmed={vendorMismatch || setting.noReader}
      highlight={ctx.highlightKey === setting.key}
    >
      <WhenPill setting={setting} />
      {setting.noReader && (
        <span
          className="l-badge"
          style={{ color: "var(--danger)", borderColor: "var(--danger)" }}
          title={uiT("common.unusedByTitleTip")}
        >
          <Lock size={11} /> {uiT("common.unusedByTitle")}
        </span>
      )}
      {setting.env && activeEnvVal !== undefined && (
        <ActiveEnvPill envName={setting.env} activeValue={activeEnvVal} />
      )}
      {recDiffers && !setting.noReader && (
        <button
          type="button"
          className="l-badge"
          style={{
            color: "var(--accent-2)",
            borderColor: "var(--accent)",
            background: "transparent",
            cursor: ctx.disabled || setting.noReader ? "not-allowed" : "pointer",
          }}
          disabled={ctx.disabled || setting.noReader}
          onClick={() => void ctx.applyRecommendedKey(setting.key)}
          title={uiT("common.recommendedTip", { value: recDisplay })}
        >
          {uiT("common.recommendedBadge", { value: recDisplay })}
        </button>
      )}
      {sliderStops ? (
        <DiscreteSlider
          stops={sliderStops}
          value={effectiveSliderVal}
          disabled={controlDisabled}
          ariaLabel={displayLabel}
          isDefault={effectiveSliderVal === "default"}
          resetLabel={shortDefaultLabel}
          onResetDefault={() => void ctx.setSettingValue(setting, "default")}
          onChange={(v) => void ctx.setSettingValue(setting, v)}
        />
      ) : segOptions ? (
        <div className="flex items-center gap-1.5">
          <SegmentedControl
            options={segOptions}
            value={effectiveSegVal}
            disabled={controlDisabled}
            ariaLabel={displayLabel}
            onChange={(v) => void ctx.setSettingValue(setting, v)}
          />
          {modified && (
            <button
              type="button"
              className="l-btn !px-2 !py-0.5 !min-h-[26px] text-[11px]"
              disabled={controlDisabled}
              title={`${uiT("common.resetTo", { label: defaultDisplayLabel })} — ${isLayerDefault ? uiT("common.autoTip") : uiT("common.gameDefaultTip")}`}
              onClick={() => void ctx.setSettingValue(setting, "default")}
            >
              {shortDefaultLabel}
            </button>
          )}
        </div>
      ) : hasChoices ? (
        <select
          className="l-select min-w-[170px]"
          value={current}
          disabled={controlDisabled}
          aria-label={displayLabel}
          onChange={(e) => void ctx.setSettingValue(setting, e.target.value)}
        >
          {!setting.choices.some((c) => c.text === "default") && (
            <option value="default">{defaultDisplayLabel}</option>
          )}
          {setting.choices.map((c) => (
            <option key={`${setting.key}:${c.text}`} value={c.text}>
              {formatChoiceLabel(c.text, ctx.t, uiT)}
            </option>
          ))}
          {current !== "default" && !setting.choices.some((c) => c.text === current) && (
            <option value={current}>{current}</option>
          )}
        </select>
      ) : (
        <input
          className="l-input min-w-[200px] tnum"
          value={current === "default" ? "" : current}
          placeholder={defaultDisplayLabel}
          disabled={controlDisabled}
          aria-label={displayLabel}
          onChange={(e) => void ctx.setSettingValue(setting, e.target.value || "default")}
        />
      )}
    </RowShell>
  );
}

/** Control for a STARTS entry (menu_style.ini or controls.ini store). */
export function StartControl({ start }: { start: StartDto }) {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const current = ctx.currentValue(start.key) ?? start.defaultValue ?? "";
  const modified = ctx.isModified(start.key, start.defaultValue);
  const rec = ctx.recommendedMap[start.key];
  const recDiffers = rec !== undefined && rec !== current;

  const displayLabel = humanizeKey(start.key, ctx.t, uiT);
  const tAboutKey = `look.start.${start.key}.about`;
  const tAbout = ctx.t(tAboutKey);
  const displayAbout = tAbout !== tAboutKey ? tAbout : START_ABOUT[start.key];

  const isLarpEnv = !!start.first && start.first.startsWith("LARP_");
  const activeEnvVal = isLarpEnv && start.first ? ctx.activeEnv[start.first] : undefined;
  const labelTitle = start.first
    ? isLarpEnv
      ? `${
          activeEnvVal !== undefined
            ? uiT("common.envVarActive", { name: start.first, value: activeEnvVal })
            : uiT("common.envVarNotSet", { name: start.first })
        }${start.key === "advisor" ? uiT("common.envVarAdvisorInverted") : ""}`
      : uiT("common.cliFlag", { flag: start.first })
    : undefined;

  const sliderStops = useMemo<SliderStop[] | null>(() => {
    if (!SLIDER_START_KEYS.has(start.key)) return null;
    const mapped = start.values.map((v) => ({
      value: v.value,
      num: Number(v.value),
      label: formatStartChoiceLabel(start, v, ctx.t, uiT),
    }));
    // Sort numerically ascending since schema puts defaults at index 0 (e.g. panel_opacity, sensitivity, haptics_gain).
    mapped.sort((a, b) => a.num - b.num);
    return mapped.map((m) => ({
      value: m.value,
      label:
        start.key === "sensitivity"
          ? `${Number(m.value).toFixed(2).replace(/\.00$/, ".0")}×`
          : m.label,
    }));
  }, [start, ctx.t, uiT]);

  const segOptions = useMemo<SegOption[] | null>(() => {
    if (sliderStops) return null;
    const opts = start.values.map((v) => ({
      value: v.value,
      label: formatStartChoiceLabel(start, v, ctx.t, uiT),
    }));
    // Normalize Off before On on 2-option switches for left=Off, right=On consistency.
    if (
      opts.length === 2 &&
      opts[0].value === "1" &&
      opts[1].value === "0"
    ) {
      opts.reverse();
    }
    return canUseSegmented(opts, start.key) ? opts : null;
  }, [sliderStops, start, ctx.t, uiT]);

  const vendorLock = VENDOR_LOCKS[start.key];
  const vendorBadge = vendorLock ? uiT(vendorLock.badgeKey) : "";
  const vendorMismatch =
    !!vendorLock &&
    !!ctx.hardware &&
    ctx.hardware.vendor !== "unknown" &&
    ctx.hardware.vendor !== vendorLock.vendor;
  const recDisplay = rec || uiT("common.default");

  return (
    <RowShell
      id={`start-${start.key}`}
      label={displayLabel}
      labelTitle={labelTitle}
      about={displayAbout}
      badge={
        vendorLock ? (
          <span
            className="l-badge"
            style={{
              color: vendorMismatch ? "var(--text-faint)" : "var(--text-muted)",
              borderColor: "var(--border-strong)",
            }}
            title={
              vendorMismatch
                ? uiT("common.vendorRequiresGpu", {
                    vendor: vendorLock.vendorName,
                    gpu: ctx.hardware?.gpuName ?? ctx.hardware?.vendor ?? "",
                  })
                : vendorBadge
            }
          >
            {vendorBadge}
          </span>
        ) : undefined
      }
      modified={modified}
      dimmed={vendorMismatch}
      highlight={ctx.highlightKey === start.key}
    >
      {isLarpEnv && start.first && activeEnvVal !== undefined && (
        <ActiveEnvPill envName={start.first} activeValue={activeEnvVal} />
      )}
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
          onClick={() => void ctx.applyRecommendedKey(start.key)}
          title={uiT("common.recommendedTip", { value: recDisplay })}
        >
          {uiT("common.recommendedBadge", { value: recDisplay })}
        </button>
      )}
      {sliderStops ? (
        <DiscreteSlider
          stops={sliderStops}
          value={current}
          disabled={ctx.hardLocked}
          ariaLabel={displayLabel}
          isDefault={current === start.defaultValue}
          onResetDefault={() => void ctx.setStartValue(start, start.defaultValue)}
          onChange={(v) => void ctx.setStartValue(start, v)}
        />
      ) : segOptions ? (
        <SegmentedControl
          options={segOptions}
          value={current}
          disabled={ctx.hardLocked}
          ariaLabel={displayLabel}
          onChange={(v) => void ctx.setStartValue(start, v)}
        />
      ) : (
        <select
          className="l-select min-w-[170px]"
          value={current}
          disabled={ctx.hardLocked}
          aria-label={displayLabel}
          onChange={(e) => void ctx.setStartValue(start, e.target.value)}
        >
          {start.values.map((v) => (
            <option key={`${start.key}:${v.value}`} value={v.value}>
              {formatStartChoiceLabel(start, v, ctx.t, uiT)}
            </option>
          ))}
          {current && !start.values.some((v) => v.value === current) && (
            <option value={current}>{current}</option>
          )}
        </select>
      )}
    </RowShell>
  );
}

export function EmptyNote({ children }: { children: ReactNode }) {
  return (
    <p className="text-sm py-3" style={{ color: "var(--text-muted)" }}>
      {children}
    </p>
  );
}
