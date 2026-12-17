import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  Gamepad2,
  HeartPulse,
  History,
  Lock,
  PanelLeft,
  Play,
  Puzzle,
  Search,
  Settings2,
  SlidersHorizontal,
} from "lucide-react";
import {
  IPC_EVENTS,
  ipc,
  onLauncherEvent,
  type AllSettingsSnapshot,
  type BootstrapPayload,
  type CacheInfo,
  type GameStatusPayload,
  type GpuVendor,
  type HardwareInfo,
  type LaunchMode,
  type PlayerProfileInfo,
  type PresetDiffRow,
  type PresetId,
  type SaveSlotInfo,
  type SdkScanResult,
  type SettingDto,
  type SettingsPatch,
  type SnapshotInfo,
  type StartDto,
  type UiPrefs,
  type WarmProgressPayload,
} from "./ipc-contract";
import brandIcon from "./assets/brand-icon.png";
import {
  LauncherContext,
  PAGE_ORDER,
  type JumpRequest,
  type LauncherContextValue,
  type PageId,
  type PresetModalState,
} from "./context";
import { useGamepadNav } from "./hooks/useGamepadNav";
import { errText, humanizeKey } from "./lib/format";
import { createUiTranslator, resolveUiLocale, type UiKey } from "./lib/i18n";
import {
  createBootstrapHydrator,
  formatExtrasStatusMessage,
  INITIAL_EXTRAS_STATUS,
  isAnyExtrasLoading,
  type BootstrapHydrator,
  type ExtrasStatus,
  type SavesSection,
} from "./lib/bootstrapHydration";
import { Card, Modal } from "./components/ui";
import PlayPage from "./pages/PlayPage";
import GraphicsPage from "./pages/GraphicsPage";
import ControlsPage from "./pages/ControlsPage";
import SavesPage from "./pages/SavesPage";
import DoctorPage from "./pages/DoctorPage";
import SdkPage from "./pages/SdkPage";

const THEMES: readonly { id: string; labelKey: UiKey }[] = [
  { id: "auto", labelKey: "theme.auto" },
  { id: "graphite", labelKey: "theme.graphite" },
  { id: "daylight", labelKey: "theme.daylight" },
  { id: "high-contrast", labelKey: "theme.highContrast" },
];

const FONTS = [
  { id: "jakarta", label: "Jakarta" },
  { id: "geist", label: "Geist" },
] as const;

const SCALE_OPTIONS = [75, 85, 90, 100, 110, 125, 150, 175] as const;

function nearestScalePct(pct: number): number {
  return SCALE_OPTIONS.reduce(
    (best, opt) => (Math.abs(opt - pct) < Math.abs(best - pct) ? opt : best),
    100
  );
}

const NAV: { id: PageId; labelKey: UiKey; icon: typeof Play; groupKey: UiKey }[] = [
  { id: "play", labelKey: "nav.play", icon: Play, groupKey: "nav.groupPlay" },
  { id: "graphics", labelKey: "nav.graphics", icon: Settings2, groupKey: "nav.groupPlay" },
  { id: "controls", labelKey: "nav.controls", icon: Gamepad2, groupKey: "nav.groupPlay" },
  { id: "saves", labelKey: "nav.saves", icon: History, groupKey: "nav.groupData" },
  { id: "doctor", labelKey: "nav.doctor", icon: HeartPulse, groupKey: "nav.groupTools" },
  { id: "sdk", labelKey: "nav.sdk", icon: Puzzle, groupKey: "nav.groupTools" },
];

const DEAD_START_KEYS = new Set(["panel_shown", "graphics_preset"]);

const PRESET_TITLE_KEYS: Record<PresetId, UiKey> = {
  recommended: "preset.recommended",
  low: "preset.low",
  medium: "preset.medium",
  high: "preset.high",
  ultra: "preset.ultra",
};

const CONTROLS_START_KEYS = new Set([
  "sensitivity",
  "invert_y",
  "wheel_invert",
  "vehicle_auto_center",
  "controls",
  "prompts",
  "ds_triggers",
  "ds_trigger_strength",
  "ds_lightbar",
  "ds_haptics",
  "haptics_gain",
]);

function normalizeTheme(theme: string | undefined): string {
  const raw = (theme ?? "").trim().toLowerCase();
  if (raw === "graphite" || raw === "daylight" || raw === "high-contrast" || raw === "auto") {
    return raw;
  }
  if (raw === "colorblind") return "high-contrast";
  return "auto";
}

function normalizeFont(font: string | undefined): string {
  return (font ?? "").trim().toLowerCase() === "geist" ? "geist" : "jakarta";
}

interface ResolvedThemeMeta {
  dataTheme: string;
  gpuName: string | null;
  dark: boolean;
  captionRgb: [number, number, number];
}

function resolveEffectiveTheme(themePref: string, vendor: GpuVendor | undefined): ResolvedThemeMeta {
  if (themePref === "daylight") {
    return { dataTheme: "daylight", gpuName: null, dark: false, captionRgb: [0xf8, 0xfa, 0xfc] };
  }
  if (themePref === "high-contrast") {
    return { dataTheme: "high-contrast", gpuName: null, dark: true, captionRgb: [0x00, 0x00, 0x00] };
  }
  if (themePref === "graphite") {
    return { dataTheme: "graphite", gpuName: null, dark: true, captionRgb: [0x0b, 0x0d, 0x10] };
  }
  if (vendor === "intel") {
    return { dataTheme: "gpu-intel", gpuName: "Arc Cobalt", dark: true, captionRgb: [0x08, 0x0c, 0x14] };
  }
  if (vendor === "nvidia") {
    return { dataTheme: "gpu-nvidia", gpuName: "GeForce Emerald", dark: true, captionRgb: [0x0a, 0x0e, 0x14] };
  }
  if (vendor === "amd") {
    return { dataTheme: "gpu-amd", gpuName: "Radeon Crimson", dark: true, captionRgb: [0x0e, 0x0a, 0x0c] };
  }
  return {
    dataTheme: "graphite",
    gpuName: vendor ? "Graphite" : null,
    dark: true,
    captionRgb: [0x0b, 0x0d, 0x10],
  };
}

function scaleFractionToPct(v: number | undefined): number {
  if (!v || !Number.isFinite(v)) return 100;
  const pct = v > 10 ? v : v * 100;
  return nearestScalePct(Math.min(175, Math.max(75, Math.round(pct))));
}

async function applyZoom(pct: number) {
  try {
    await getCurrentWebview().setZoom(pct / 100);
  } catch {
    document.documentElement.style.fontSize = `${(16 * pct) / 100}px`;
  }
}

export default function App() {
  const [page, setPage] = useState<PageId>("play");
  const [bootstrap, setBootstrap] = useState<BootstrapPayload | null>(null);
  const [snap, setSnap] = useState<AllSettingsSnapshot | null>(null);
  const [gameStatus, setGameStatus] = useState<GameStatusPayload>({
    running: false,
    pid: null,
    mode: null,
    startedEpoch: null,
    message: "",
  });
  const [warmProgress, setWarmProgress] = useState<WarmProgressPayload | null>(null);
  const warmDismissTimer = useRef<number | null>(null);
  const [loading, setLoading] = useState(true);
  const [extrasStatus, setExtrasStatus] = useState<ExtrasStatus>(INITIAL_EXTRAS_STATUS);
  const [fatalError, setFatalError] = useState<string | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<number | null>(null);
  const [logs, setLogs] = useState<string[]>([]);
  const [splash, setSplash] = useState<string | null>(null);
  const [logo, setLogo] = useState<string | null>(null);
  const [theme, setThemeState] = useState("auto");
  const [font, setFontState] = useState("jakarta");
  const [uiScale, setUiScaleState] = useState(100);
  const [locale, setLocaleState] = useState("auto");
  const [presetModal, setPresetModal] = useState<PresetModalState | null>(null);
  const [closeModalOpen, setCloseModalOpen] = useState(false);
  const [slots, setSlots] = useState<SaveSlotInfo[]>([]);
  const [profiles, setProfiles] = useState<PlayerProfileInfo[]>([]);
  const [snapshots, setSnapshots] = useState<SnapshotInfo[]>([]);
  const [savesErrors, setSavesErrors] = useState<Partial<Record<SavesSection, string>>>({});
  const prevDataDirRef = useRef<string | null>(null);
  const [cacheInfo, setCacheInfo] = useState<CacheInfo | null>(null);
  const [sdkScan, setSdkScan] = useState<SdkScanResult | null>(null);
  const [hardware, setHardware] = useState<HardwareInfo | null>(null);
  const [recommendedRows, setRecommendedRows] = useState<PresetDiffRow[]>([]);
  const [highlightKey, setHighlightKey] = useState<string | null>(null);
  const [jumpRequest, setJumpRequest] = useState<JumpRequest | null>(null);
  const jumpSeqRef = useRef(0);
  const patchGenRef = useRef(0);
  const uiPrefsRef = useRef<UiPrefs | undefined>(undefined);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [appearanceOpen, setAppearanceOpen] = useState(false);
  const appearanceRef = useRef<HTMLDivElement>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchOpen, setSearchOpen] = useState(false);
  const searchRef = useRef<HTMLInputElement>(null);
  const [starting, setStarting] = useState(false);
  const startingRef = useRef(false);

  const running = gameStatus.running;
  const warming = Boolean(warmProgress?.running);
  const disabled = running || warming || starting;

  const notify = useCallback((msg: string) => {
    setToast(msg);
    if (toastTimer.current) window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => setToast(null), 6000);
  }, []);

  const state = bootstrap?.state ?? null;
  const resolved = bootstrap?.resolvedPaths ?? null;
  const schema = bootstrap?.schema ?? null;

  const resolvedLocale = useMemo(() => resolveUiLocale(locale), [locale]);
  const uiT = useMemo(() => createUiTranslator(resolvedLocale), [resolvedLocale]);
  const uiTRef = useRef(uiT);
  uiTRef.current = uiT;

  useEffect(() => {
    document.documentElement.lang = resolvedLocale;
  }, [resolvedLocale]);

  const t = useCallback(
    (key: string): string => {
      if (!schema) return key;
      const want = resolvedLocale;
      const catalog =
        schema.locales.find((l) => l.tag === want) ??
        schema.locales.find((l) => l.aliases.includes(want)) ??
        schema.locales.find((l) => l.tag === "en");
      const hit = catalog?.messages[key];
      if (hit) return hit;
      const en = schema.locales.find((l) => l.tag === "en");
      return en?.messages[key] ?? key;
    },
    [schema, resolvedLocale]
  );

  const applyBootstrap = useCallback((b: BootstrapPayload) => {
    const nextDataDir = b.resolvedPaths?.dataDir ?? null;
    if (prevDataDirRef.current !== null && prevDataDirRef.current !== nextDataDir) {
      setSlots([]);
      setProfiles([]);
      setSnapshots([]);
      setSavesErrors({});
    }
    prevDataDirRef.current = nextDataDir;
    setBootstrap(b);
    setGameStatus(b.gameStatus);
    const th = normalizeTheme(b.state.ui.theme);
    setThemeState(th);
    const fn = normalizeFont(b.state.ui.font);
    setFontState(fn);
    document.documentElement.setAttribute("data-font", fn);
    const pct = scaleFractionToPct(b.state.ui.uiScale);
    setUiScaleState(pct);
    void applyZoom(pct);
  }, []);

  const hydratorRef = useRef<BootstrapHydrator | null>(null);
  if (!hydratorRef.current) {
    hydratorRef.current = createBootstrapHydrator(
      {
        bootstrap: () => ipc.bootstrap(),
        loadAllSettings: () => ipc.loadAllSettings(),
        presetPreviewRecommended: () => ipc.presetPreview("recommended"),
        listSaveSlots: () => ipc.listSaveSlots(),
        listProfiles: () => ipc.listProfiles(),
        listSnapshots: () => ipc.listSnapshots(),
        cacheInfo: () => ipc.cacheInfo(),
        sdkScan: () => ipc.sdkScan(),
        hardwareInfo: () => ipc.hardwareInfo(),
        readSplash: (kind) => ipc.readSplash(kind),
      },
      {
        onBootstrap: applyBootstrap,
        onSettings: setSnap,
        onShellUnlocked: () => {
          setFatalError(null);
          setLoading(false);
        },
        onRecommended: setRecommendedRows,
        onSaves: (partial) => {
          if (partial.slots !== undefined) setSlots(partial.slots);
          if (partial.profiles !== undefined) setProfiles(partial.profiles);
          if (partial.snapshots !== undefined) setSnapshots(partial.snapshots);
          setSavesErrors(partial.errors ?? {});
          if (partial.errors && Object.keys(partial.errors).length > 0) {
            const sections = Object.keys(partial.errors).join(", ");
            notify(uiTRef.current("saves.partialLoadError", { sections }));
          }
        },
        onCache: setCacheInfo,
        onSdk: setSdkScan,
        onHardware: setHardware,
        onSplash: setSplash,
        onLogo: setLogo,
        onProbeState: (key, probeState) => {
          setExtrasStatus((prev) => (prev[key] === probeState ? prev : { ...prev, [key]: probeState }));
        },
      }
    );
  }
  const hydrator = hydratorRef.current;

  const refreshRecommended = useCallback(() => hydrator.refreshRecommended(), [hydrator]);
  const refreshSaves = useCallback(() => hydrator.refreshSaves(), [hydrator]);
  const refreshCache = useCallback(() => hydrator.refreshCache(), [hydrator]);
  const refreshSdk = useCallback(() => hydrator.refreshSdk(), [hydrator]);
  const refreshBackground = useCallback(() => hydrator.refreshBackground(), [hydrator]);

  const resolvedTheme = useMemo(
    () => resolveEffectiveTheme(theme, hardware?.vendor),
    [theme, hardware?.vendor]
  );

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", resolvedTheme.dataTheme);
    void ipc.setWindowChrome(resolvedTheme.dark, resolvedTheme.captionRgb).catch(() => {});
  }, [resolvedTheme]);

  useEffect(() => {
    document.documentElement.setAttribute("data-font", font);
  }, [font]);

  useEffect(() => {
    if (!appearanceOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (appearanceRef.current && !appearanceRef.current.contains(e.target as Node)) {
        setAppearanceOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setAppearanceOpen(false);
    };
    window.addEventListener("pointerdown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [appearanceOpen]);

  useEffect(() => {
    if (!snap) return;
    const lang = (snap.settings?.language ?? "").trim();
    if (!lang || lang === "default" || lang === "auto") {
      setLocaleState("auto");
      return;
    }
    const matched =
      schema?.locales.find((l) => l.tag === lang || l.aliases.includes(lang))?.tag ?? lang;
    setLocaleState(matched);
  }, [snap, schema]);

  const refreshBootstrap = useCallback(() => hydrator.hydrateShell(), [hydrator]);

  // Initial load: unlock shell immediately once bootstrap + settings finish,
  // while hardware/SDK/cache/save/preset probes stream asynchronously in the background.
  useEffect(() => {
    hydrator.activate();
    void hydrator.hydrateShell().catch((e) => {
      if (!hydrator.isDisposed()) {
        setFatalError(errText(e));
        setLoading(false);
      }
    });
    return () => {
      hydrator.dispose();
    };
  }, [hydrator]);

  // Events
  useEffect(() => {
    const unlistens: Array<() => void> = [];
    let disposed = false;
    const track = (p: Promise<() => void>) =>
      p.then((u) => {
        if (disposed) u();
        else unlistens.push(u);
      });

    track(
      onLauncherEvent(IPC_EVENTS.STATUS, (payload) => {
        setGameStatus(payload);
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.LOG, (payload) => {
        setLogs((prev) => [...prev, `${payload.stream}: ${payload.text}`].slice(-500));
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.SESSION_ENDED, (payload) => {
        setGameStatus((g) => ({ ...g, running: false, pid: null, mode: null }));
        setBootstrap((b) =>
          b ? { ...b, state: { ...b.state, telemetry: payload.telemetry } } : b
        );
        if (payload.settings) setSnap(payload.settings);
        if (payload.error) {
          notify(uiTRef.current("toast.sessionError", { error: payload.error }));
        } else if (payload.lastSessionFps != null) {
          notify(
            uiTRef.current("toast.sessionEndedFps", {
              code: payload.exitCode ?? "?",
              secs: payload.durationSecs,
              fps: payload.lastSessionFps.toFixed(0),
            })
          );
        } else {
          notify(
            uiTRef.current("toast.sessionEnded", {
              code: payload.exitCode ?? "?",
              secs: payload.durationSecs,
            })
          );
        }
        void refreshRecommended();
        void refreshSaves();
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.CLOSE_REQUESTED, (payload) => {
        if (payload.running || payload.pid != null) {
          setCloseModalOpen(true);
        }
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.SAVE_SNAPSHOT, () => {
        void refreshSaves();
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.WARM_PROGRESS, (payload) => {
        if (warmDismissTimer.current) {
          window.clearTimeout(warmDismissTimer.current);
          warmDismissTimer.current = null;
        }
        setWarmProgress(payload);
        if (!payload.running && payload.stage !== "idle") {
          void refreshCache();
          if (payload.stage === "done") {
            const cleanMsg = payload.message.replace(new RegExp("\\u001b\\[[0-9;?]*[ -/]*[@-~]", "g"), "");
            if (cleanMsg.toLowerCase().includes("no shader catalog")) {
              notify(cleanMsg);
            } else if (payload.elapsedMs != null) {
              notify(uiTRef.current("toast.warmDoneElapsed", { secs: (payload.elapsedMs / 1000).toFixed(1) }));
            } else {
              notify(cleanMsg || uiTRef.current("toast.warmDone"));
            }
            warmDismissTimer.current = window.setTimeout(() => {
              setWarmProgress((cur) => (cur && !cur.running ? null : cur));
            }, 12000);
          } else if (payload.stage === "cancelled") {
            notify(uiTRef.current("toast.warmCancelled"));
          } else if (payload.stage === "error") {
            const cleanErr = payload.message.replace(new RegExp("\\u001b\\[[0-9;?]*[ -/]*[@-~]", "g"), "");
            notify(uiTRef.current("toast.warmFailed", { error: cleanErr }));
          }
        }
      })
    );

    return () => {
      disposed = true;
      if (warmDismissTimer.current) {
        window.clearTimeout(warmDismissTimer.current);
        warmDismissTimer.current = null;
      }
      unlistens.forEach((u) => u());
    };
  }, [notify, refreshCache, refreshRecommended, refreshSaves]);

  useEffect(() => {
    if (state?.ui) {
      uiPrefsRef.current = state.ui;
    }
  }, [state?.ui]);

  const persistUi = useCallback(
    async (overrides: Partial<UiPrefs>) => {
      const current: UiPrefs = uiPrefsRef.current ??
        state?.ui ?? {
          theme: "auto",
          font: "jakarta",
          uiScale: 1,
          locale: "auto",
        };
      const next: UiPrefs = { ...current, ...overrides };
      uiPrefsRef.current = next;
      try {
        const s = await ipc.saveUiPrefs(next);
        uiPrefsRef.current = s.ui;
        setBootstrap((b) => (b ? { ...b, state: s } : b));
        return s;
      } catch (e) {
        uiPrefsRef.current = state?.ui;
        notify(uiTRef.current("toast.savePrefsFailed", { error: errText(e) }));
        return current;
      }
    },
    [state?.ui, notify]
  );

  const setTheme = useCallback(
    (th: string) => {
      const n = normalizeTheme(th);
      setThemeState(n);
      void persistUi({ theme: n });
    },
    [persistUi]
  );

  const setFont = useCallback(
    (f: string) => {
      const n = normalizeFont(f);
      setFontState(n);
      document.documentElement.setAttribute("data-font", n);
      void persistUi({ font: n });
    },
    [persistUi]
  );

  const setUiScale = useCallback(
    (pct: number) => {
      const snapped = nearestScalePct(Math.min(175, Math.max(75, Math.round(pct))));
      setUiScaleState(snapped);
      void applyZoom(snapped);
      void persistUi({ uiScale: snapped / 100 });
    },
    [persistUi]
  );

  const currentValue = useCallback(
    (key: string): string | undefined => {
      if (!snap) return undefined;
      return snap.settings[key] ?? snap.layer[key] ?? snap.menu[key] ?? snap.controls[key];
    },
    [snap]
  );

  // M1: Always write wire value "default" when resetting/reverting a SETTINGS key.
  // `s.defaultValue` is a human-readable display description only, never an INI wire value.
  const settingDefault = useCallback((_s: SettingDto): string => {
    return "default";
  }, []);

  const isModified = useCallback(
    (key: string, def: string | undefined): boolean => {
      if (!snap) return false;
      const cur =
        snap.settings[key] ?? snap.layer[key] ?? snap.menu[key] ?? snap.controls[key];
      if (cur === undefined) return false;
      if (cur === "default") return false;
      if (def !== undefined && def !== "default") return cur !== def;
      return true;
    },
    [snap]
  );

  const patch = useCallback(
    async (p: SettingsPatch) => {
      if (disabled) {
        notify(uiTRef.current("toast.settingsLocked"));
        throw new Error("locked");
      }
      const gen = ++patchGenRef.current;
      const next = await ipc.saveSettingsPatch(p);
      if (gen !== patchGenRef.current) return;
      setSnap(next);
      void refreshRecommended();
    },
    [disabled, notify, refreshRecommended]
  );

  const setLocale = useCallback(
    (loc: string) => {
      if (disabled) {
        notify(uiTRef.current("toast.settingsLocked"));
        return;
      }
      const wire = loc === "auto" ? "default" : loc;
      void patch({ settings: { language: wire } })
        .then(() => {
          setLocaleState(loc);
        })
        .catch((e) => {
          const msg = errText(e);
          if (msg !== "locked") notify(uiTRef.current("toast.saveLanguageFailed", { error: msg }));
        });
    },
    [disabled, notify, patch]
  );

  const setSettingValue = useCallback(
    async (setting: SettingDto, value: string) => {
      try {
        if (schema && schema.layerKeys.includes(setting.key)) {
          await patch({ layer: { [setting.key]: value } });
        } else {
          await patch({ settings: { [setting.key]: value } });
        }
      } catch (e) {
        if (errText(e) !== "locked") {
          notify(uiTRef.current("toast.saveKeyFailed", { key: setting.key, error: errText(e) }));
        }
      }
    },
    [patch, schema, notify]
  );

  const setStartValue = useCallback(
    async (start: StartDto, value: string) => {
      try {
        if (start.store === "menu") await patch({ menu: { [start.key]: value } });
        else await patch({ controls: { [start.key]: value } });
      } catch (e) {
        if (errText(e) !== "locked") {
          notify(uiTRef.current("toast.saveKeyFailed", { key: start.key, error: errText(e) }));
        }
      }
    },
    [patch, notify]
  );

  const setControlValue = useCallback(
    async (key: string, value: string) => {
      await patch({ controls: { [key]: value } });
    },
    [patch]
  );

  const applyControlsProfile = useCallback(
    async (profile: "classic" | "modern" | "custom") => {
      if (disabled) {
        notify(uiTRef.current("toast.settingsLocked"));
        throw new Error("locked");
      }
      try {
        const next = await ipc.applyControlsProfile(profile);
        setSnap(next);
        const label =
          profile === "classic"
            ? uiTRef.current("controls.profileClassic")
            : profile === "modern"
              ? uiTRef.current("controls.profileModern")
              : uiTRef.current("controls.profileCustom");
        notify(uiTRef.current("toast.profileSwitched", { label }));
      } catch (e) {
        notify(uiTRef.current("toast.profileSwitchFailed", { error: errText(e) }));
      }
    },
    [disabled, notify]
  );

  const recommendedMap = useMemo(() => {
    const m: Record<string, string> = {};
    recommendedRows.forEach((r) => {
      m[r.key] = r.target;
    });
    return m;
  }, [recommendedRows]);

  const applyRecommendedKey = useCallback(
    async (key: string) => {
      const row =
        recommendedRows.find((r) => r.key === key && r.file !== "menu_style.ini") ??
        recommendedRows.find((r) => r.key === key);
      if (!row) return;
      try {
        if (row.file === "menu_style.ini") {
          await patch({ menu: { [key]: row.target } });
        } else if (schema && schema.layerKeys.includes(key)) {
          await patch({ layer: { [key]: row.target } });
        } else {
          await patch({ settings: { [key]: row.target } });
        }
        notify(uiTRef.current("toast.recommendedApplied", { key }));
      } catch (e) {
        if (errText(e) !== "locked") {
          notify(uiTRef.current("toast.recommendedFailed", { key, error: errText(e) }));
        }
      }
    },
    [recommendedRows, patch, schema, notify]
  );

  const openPreset = useCallback(
    async (id: PresetId) => {
      try {
        const rows = await ipc.presetPreview(id);
        setPresetModal({ id, rows });
      } catch (e) {
        notify(uiTRef.current("toast.presetPreviewFailed", { error: errText(e) }));
      }
    },
    [notify]
  );

  const closePreset = useCallback(() => setPresetModal(null), []);

  const confirmPreset = useCallback(async () => {
    if (!presetModal) return;
    const activeModal = presetModal;
    const id = activeModal.id;
    try {
      const next = await ipc.applyPreset(id);
      setSnap(next);
      setPresetModal((cur) => (cur === activeModal ? null : cur));
      notify(uiTRef.current("toast.presetApplied", { name: uiTRef.current(PRESET_TITLE_KEYS[id]) }));
      void refreshRecommended();
      void refreshBootstrap();
    } catch (e) {
      notify(uiTRef.current("toast.presetApplyFailed", { error: errText(e) }));
    }
  }, [presetModal, notify, refreshRecommended, refreshBootstrap]);

  const startGame = useCallback(
    async (mode: LaunchMode): Promise<boolean> => {
      if (startingRef.current || running || warming) return false;
      startingRef.current = true;
      setStarting(true);
      try {
        const s = await ipc.startGame(mode);
        setGameStatus(s);
        notify(s.message || uiTRef.current("toast.gameStarting"));
        return true;
      } catch (e) {
        notify(uiTRef.current("toast.launchFailed", { error: errText(e) }));
        return false;
      } finally {
        startingRef.current = false;
        setStarting(false);
      }
    },
    [running, warming, notify]
  );

  const stopGame = useCallback(async () => {
    try {
      await ipc.stopGame();
      try {
        setGameStatus(await ipc.gameStatus());
      } catch {
        setGameStatus((g) => ({ ...g, running: false, pid: null }));
      }
      notify(uiTRef.current("toast.stopRequested"));
    } catch (e) {
      notify(uiTRef.current("toast.stopFailed", { error: errText(e) }));
    }
  }, [notify]);

  const startWarm = useCallback(
    async (shadersOnly?: boolean, jobs?: number) => {
      if (startingRef.current || running || warming) return;
      startingRef.current = true;
      setStarting(true);
      if (warmDismissTimer.current) {
        window.clearTimeout(warmDismissTimer.current);
        warmDismissTimer.current = null;
      }
      try {
        const initial = await ipc.startWarm(shadersOnly ?? null, jobs ?? null);
        setWarmProgress(initial);
      } catch (e) {
        notify(uiTRef.current("toast.warmStartFailed", { error: errText(e) }));
      } finally {
        startingRef.current = false;
        setStarting(false);
      }
    },
    [running, warming, notify]
  );

  const stopWarm = useCallback(async () => {
    try {
      await ipc.stopWarm();
      notify(uiTRef.current("toast.warmCancelling"));
    } catch (e) {
      notify(uiTRef.current("toast.warmCancelFailed", { error: errText(e) }));
    }
  }, [notify]);

  const dismissWarm = useCallback(() => {
    if (warmDismissTimer.current) {
      window.clearTimeout(warmDismissTimer.current);
      warmDismissTimer.current = null;
    }
    setWarmProgress((cur) => (cur?.running ? cur : null));
  }, []);

  const applySavePaths = useCallback(
    (r: { state: BootstrapPayload["state"]; resolvedPaths: BootstrapPayload["resolvedPaths"] }) => {
      const nextDataDir = r.resolvedPaths?.dataDir ?? null;
      if (prevDataDirRef.current !== nextDataDir) {
        setSlots([]);
        setProfiles([]);
        setSnapshots([]);
        setSavesErrors({});
      }
      prevDataDirRef.current = nextDataDir;
      setBootstrap((b) => (b ? { ...b, state: r.state, resolvedPaths: r.resolvedPaths } : b));
      void (async () => {
        try {
          const nextSnap = await ipc.loadAllSettings();
          if (!hydrator.isDisposed()) setSnap(nextSnap);
        } catch {
          /* ignore */
        }
        void refreshBackground();
      })();
    },
    [hydrator, refreshBackground]
  );

  const savePathsNow = useCallback(
    async (paths: Parameters<typeof ipc.savePaths>[0]) => {
      const r = await ipc.savePaths(paths);
      applySavePaths(r);
    },
    [applySavePaths]
  );

  const clearJumpRequest = useCallback(() => setJumpRequest(null), []);

  const jumpTo = useCallback(
    (key: string, targetPage: PageId, kind: "setting" | "start" | "control") => {
      setHighlightKey(key);
      setJumpRequest({ key, page: targetPage, kind, seq: ++jumpSeqRef.current });
      setPage(targetPage);
      setSearchOpen(false);
      setSearchQuery("");
    },
    []
  );

  useEffect(() => {
    if (!jumpRequest || jumpRequest.page === "graphics" || page !== jumpRequest.page) return;
    const { key, kind } = jumpRequest;
    const raf = window.requestAnimationFrame(() => {
      const prefix = kind === "setting" ? "setting-" : kind === "start" ? "start-" : "control-";
      const el =
        document.getElementById(`${prefix}${key}`) ??
        document.getElementById(`setting-${key}`) ??
        document.getElementById(`start-${key}`) ??
        document.getElementById(`control-${key}`);
      el?.scrollIntoView({ block: "center", behavior: "auto" });
      el?.classList.add("l-flash");
      window.setTimeout(() => {
        el?.classList.remove("l-flash");
        setHighlightKey((cur) => (cur === key ? null : cur));
      }, 1800);
      setJumpRequest((cur) => (cur?.seq === jumpRequest.seq ? null : cur));
    });
    return () => window.cancelAnimationFrame(raf);
  }, [jumpRequest, page]);

  // Search index: 115 settings + 26 starts
  const searchResults = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (q.length < 2 || !schema) return [];
    const out: { key: string; label: string; page: PageId; kind: "setting" | "start" }[] = [];
    schema.settings.forEach((s) => {
      if (s.noReader) return;
      const tLabelKey = `setting.${s.key}.label`;
      const tLabel = t(tLabelKey);
      const displayLabel = tLabel !== tLabelKey ? tLabel : s.label || humanizeKey(s.key, t, uiT);
      const tAboutKey = `setting.${s.key}.about`;
      const tAbout = t(tAboutKey);
      const displayAbout = tAbout !== tAboutKey ? tAbout : s.about;
      if (
        s.key.toLowerCase().includes(q) ||
        s.label.toLowerCase().includes(q) ||
        s.about.toLowerCase().includes(q) ||
        displayLabel.toLowerCase().includes(q) ||
        displayAbout.toLowerCase().includes(q)
      ) {
        out.push({ key: s.key, label: displayLabel, page: "graphics", kind: "setting" });
      }
    });
    schema.starts.forEach((s) => {
      if (DEAD_START_KEYS.has(s.key)) return;
      const displayLabel = humanizeKey(s.key, t, uiT);
      if (
        s.key.toLowerCase().includes(q) ||
        humanizeKey(s.key).toLowerCase().includes(q) ||
        displayLabel.toLowerCase().includes(q)
      ) {
        out.push({
          key: s.key,
          label: displayLabel,
          page: CONTROLS_START_KEYS.has(s.key) ? "controls" : "graphics",
          kind: "start",
        });
      }
    });
    return out.slice(0, 10);
  }, [searchQuery, schema, t, uiT]);

  const closeTopModal = useCallback(() => {
    if (presetModal) setPresetModal(null);
    else if (closeModalOpen) setCloseModalOpen(false);
    else (document.activeElement as HTMLElement | null)?.blur?.();
  }, [presetModal, closeModalOpen]);

  const pageIndex = PAGE_ORDER.indexOf(page);
  const prevPage = useCallback(() => {
    const i = PAGE_ORDER.indexOf(page);
    setPage(PAGE_ORDER[(i - 1 + PAGE_ORDER.length) % PAGE_ORDER.length]);
  }, [page]);
  const nextPage = useCallback(() => {
    const i = PAGE_ORDER.indexOf(page);
    setPage(PAGE_ORDER[(i + 1) % PAGE_ORDER.length]);
  }, [page]);
  void pageIndex;

  useGamepadNav({
    gameRunning: running,
    onPrevPage: prevPage,
    onNextPage: nextPage,
    onBack: closeTopModal,
  });

  // Keyboard shortcuts
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (presetModal || closeModalOpen) closeTopModal();
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key >= "1" && e.key <= "6") {
        e.preventDefault();
        setPage(PAGE_ORDER[Number(e.key) - 1]);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        searchRef.current?.focus();
        searchRef.current?.select();
        return;
      }
      const target = e.target as HTMLElement | null;
      const typing =
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "SELECT" ||
          target.tagName === "TEXTAREA" ||
          target.isContentEditable);
      if (e.key === "/" && !typing) {
        e.preventDefault();
        searchRef.current?.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [presetModal, closeModalOpen, closeTopModal]);

  const extrasLoading = useMemo(() => isAnyExtrasLoading(extrasStatus), [extrasStatus]);
  const extrasStatusMessage = useMemo(
    () => formatExtrasStatusMessage(extrasStatus, uiT),
    [extrasStatus, uiT]
  );

  const ctxValue: LauncherContextValue = {
    page,
    setPage,
    bootstrap,
    state,
    resolved,
    schema,
    snap,
    gameStatus,
    running,
    warmProgress,
    warming,
    starting,
    loading,
    extrasStatus,
    extrasLoading,
    fatalError,
    toast,
    notify,
    logs,
    clearLogs: () => setLogs([]),
    splash,
    logo,
    theme,
    effectiveTheme: resolvedTheme.dataTheme,
    setTheme,
    font,
    setFont,
    uiScale,
    setUiScale,
    locale,
    resolvedLocale,
    setLocale,
    t,
    uiT,
    hardware,
    activeEnv: bootstrap?.activeEnv ?? {},
    disabled,
    patch,
    setSettingValue,
    setStartValue,
    setControlValue,
    applyControlsProfile,
    currentValue,
    settingDefault,
    isModified,
    recommendedRows,
    recommendedMap,
    refreshRecommended,
    applyRecommendedKey,
    presetModal,
    openPreset,
    closePreset,
    confirmPreset,
    slots,
    profiles,
    snapshots,
    savesErrors,
    refreshSaves,
    setSlots,
    setProfiles,
    setSnapshots,
    cacheInfo,
    refreshCache,
    sdkScan,
    refreshSdk,
    highlightKey,
    jumpRequest,
    clearJumpRequest,
    jumpTo,
    startGame,
    stopGame,
    startWarm,
    stopWarm,
    dismissWarm,
    applyBootstrap,
    applySavePaths,
    refreshBootstrap,
    savePathsNow,
  };

  if (loading) {
    return (
      <div className="h-full flex items-center justify-center" style={{ background: "var(--bg-canvas)" }}>
        <p style={{ color: "var(--text-muted)" }}>{uiT("shell.loading")}</p>
      </div>
    );
  }

  if (fatalError) {
    return (
      <div className="h-full flex items-center justify-center p-6" style={{ background: "var(--bg-canvas)" }}>
        <Card title={uiT("shell.fatalTitle")} className="max-w-xl w-full">
          <p className="text-sm break-all" style={{ color: "var(--danger)" }}>{fatalError}</p>
          <p className="text-sm mt-2" style={{ color: "var(--text-muted)" }}>
            {uiT("shell.fatalBody")}
          </p>
          <button
            type="button"
            className="l-btn l-btn-primary mt-4"
            onClick={() => {
              setLoading(true);
              setFatalError(null);
              void refreshBootstrap().catch((e) => {
                if (!hydrator.isDisposed()) {
                  setFatalError(errText(e));
                  setLoading(false);
                }
              });
            }}
          >
            {uiT("common.retry")}
          </button>
        </Card>
      </div>
    );
  }

  const runtimeReady = Boolean(resolved?.larpExe);
  const appVersion = bootstrap?.appVersion ?? "0.4.0";

  return (
    <LauncherContext.Provider value={ctxValue}>
      <div className="flex h-full min-h-0" style={{ background: "var(--bg-canvas)", color: "var(--text)" }}>
        {/* Sidebar */}
        <aside
          className={`flex flex-col flex-none ${sidebarCollapsed ? "w-[64px]" : "w-[224px]"}`}
          style={{ background: "var(--bg-sidebar)", borderRight: "var(--border-width) solid var(--border)" }}
        >
          <div className="flex items-center gap-2 px-3 py-3" style={{ borderBottom: "var(--border-width) solid var(--border)" }}>
            <img
              src={brandIcon}
              alt="Battlemage Unified"
              className="w-8 h-8 object-contain flex-none"
            />
            {!sidebarCollapsed && (
              <div className="min-w-0 flex-1">
                <div className="font-black leading-tight truncate">Battlemage</div>
                <div className="text-[10px] uppercase tracking-widest" style={{ color: "var(--text-faint)" }}>
                  UNIFIED
                </div>
              </div>
            )}
            <button
              type="button"
              className="l-btn l-btn-ghost !px-1.5 !min-h-[28px]"
              onClick={() => setSidebarCollapsed((c) => !c)}
              aria-label={sidebarCollapsed ? uiT("shell.expandSidebar") : uiT("shell.collapseSidebar")}
              title={sidebarCollapsed ? uiT("shell.expandSidebar") : uiT("shell.collapseSidebar")}
            >
              <PanelLeft size={16} />
            </button>
          </div>

          <nav className="flex flex-col gap-1 p-2 flex-1" aria-label={uiT("nav.pagesAria")}>
            {NAV.map((n, i) => {
              const Icon = n.icon;
              const active = page === n.id;
              const label = uiT(n.labelKey);
              const showGroupHeader = !sidebarCollapsed && (i === 0 || NAV[i - 1].groupKey !== n.groupKey);
              return (
                <div key={n.id} className="flex flex-col">
                  {showGroupHeader && (
                    <div
                      className={`px-2.5 pb-1 text-[10px] font-bold uppercase tracking-widest ${i === 0 ? "pt-1" : "pt-2.5"}`}
                      style={{ color: "var(--text-faint)" }}
                    >
                      {uiT(n.groupKey)}
                    </div>
                  )}
                  <button
                    type="button"
                    className={`flex items-center gap-2.5 px-2.5 py-2 rounded text-left text-[13px] font-semibold ${active ? "" : ""}`}
                    style={
                      active
                        ? { background: "var(--accent)", color: "var(--accent-text)" }
                        : { color: "var(--text-muted)", border: "var(--border-width) solid transparent" }
                    }
                    onClick={() => setPage(n.id)}
                    title={uiT("nav.shortcutTitle", { label, num: i + 1 })}
                  >
                    <Icon size={17} className="flex-none" />
                    {!sidebarCollapsed && <span className="truncate flex-1">{label}</span>}
                    {!sidebarCollapsed && (
                      <span className="tnum text-[10px] opacity-70">Ctrl+{i + 1}</span>
                    )}
                  </button>
                </div>
              );
            })}
          </nav>

          {/* STATUS widget */}
          <div className="p-3" style={{ borderTop: "var(--border-width) solid var(--border)" }}>
            {!sidebarCollapsed && (
              <div className="text-[10px] font-bold uppercase tracking-widest mb-2" style={{ color: "var(--text-faint)" }}>
                {uiT("shell.statusHeading")}
              </div>
            )}
            <ul className="flex flex-col gap-1.5 text-xs">
              <li className="flex items-center gap-2">
                <span className={`l-dot ${runtimeReady ? "l-dot-ok" : "l-dot-bad"}`} />
                {!sidebarCollapsed && (
                  <span className="truncate">
                    {uiT("shell.runtime")}{" "}
                    <span style={{ color: runtimeReady ? "var(--ok)" : "var(--danger)" }}>
                      {runtimeReady ? uiT("common.ready") : uiT("common.missing")}
                    </span>
                  </span>
                )}
              </li>
              <li className="flex items-center gap-2">
                <span className="l-dot l-dot-ok" />
                {!sidebarCollapsed && <span className="truncate">{uiT("shell.launcherVersion", { version: appVersion })}</span>}
              </li>
              <li className="flex items-start gap-2">
                <span
                  className={`l-dot mt-1 ${
                    hardware
                      ? "l-dot-ok"
                      : extrasStatus.hardware === "loading"
                        ? "l-dot-warn l-pulse"
                        : "l-dot-warn"
                  }`}
                />
                {!sidebarCollapsed && (
                  <div className="min-w-0 leading-snug">
                    <div
                      className="truncate font-medium"
                      style={!hardware && extrasStatus.hardware === "loading" ? { color: "var(--text-muted)" } : undefined}
                      title={hardware?.gpuName ?? ""}
                    >
                      {hardware?.gpuName ?? (extrasStatus.hardware === "loading" ? uiT("shell.detectingGpu") : uiT("shell.gpuNone"))}
                    </div>
                    {hardware?.driverVersion && (
                      <div className="text-[11px] tnum truncate" style={{ color: "var(--text-faint)" }}>
                        {uiT("shell.driverVersion", { version: hardware.driverVersion })}
                      </div>
                    )}
                  </div>
                )}
              </li>
              <li className="flex items-center gap-2">
                <span className={`l-dot ${running ? "l-dot-ok" : warming ? "l-dot-warn" : "l-dot-off"}`} />
                {!sidebarCollapsed && (
                  <span>
                    {running
                      ? gameStatus.pid
                        ? uiT("shell.runningPid", { pid: gameStatus.pid })
                        : uiT("shell.running")
                      : warming
                        ? uiT("shell.precompiling")
                        : uiT("shell.idle")}
                  </span>
                )}
              </li>
            </ul>
          </div>
        </aside>

        {/* Main column */}
        <div className="flex-1 flex flex-col min-w-0 min-h-0">
          {/* Top bar: single non-wrapping row at 1160px */}
          <header
            className="flex items-center gap-2 px-3 py-2 flex-none flex-nowrap relative z-30"
            style={{ background: "var(--bg-sidebar)", borderBottom: "var(--border-width) solid var(--border)" }}
          >
            <div className="relative flex-1 min-w-[155px] max-w-[300px]">
              <Search
                size={14}
                className="absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none"
                style={{ color: "var(--text-faint)" }}
              />
              <input
                ref={searchRef}
                className="l-input w-full !pl-8 !py-1 !min-h-[30px] text-xs"
                placeholder={uiT("shell.searchPlaceholder")}
                value={searchQuery}
                aria-label={uiT("shell.searchAria")}
                onChange={(e) => {
                  setSearchQuery(e.target.value);
                  setSearchOpen(true);
                }}
                onFocus={() => setSearchOpen(true)}
                onBlur={() => window.setTimeout(() => setSearchOpen(false), 150)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && searchResults[0]) {
                    jumpTo(searchResults[0].key, searchResults[0].page, searchResults[0].kind);
                  }
                  if (e.key === "Escape") setSearchOpen(false);
                }}
              />
              {searchOpen && searchResults.length > 0 && (
                <ul
                  className="absolute left-0 right-0 top-full mt-1 z-40 l-card p-1 max-h-72 overflow-y-auto"
                  style={{ background: "var(--bg-card)", boxShadow: "var(--shadow)" }}
                >
                  {searchResults.map((r) => (
                    <li key={`${r.kind}:${r.key}`}>
                      <button
                        type="button"
                        className="w-full text-left px-2.5 py-1.5 rounded text-sm hover:bg-[var(--bg-hover)]"
                        onMouseDown={(e) => {
                          e.preventDefault();
                          jumpTo(r.key, r.page, r.kind);
                        }}
                      >
                        <span className="font-semibold">{r.label}</span>{" "}
                        <span className="tnum text-xs" style={{ color: "var(--text-faint)" }}>
                          {r.key}
                        </span>
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>

            <div className="flex items-center gap-2 flex-nowrap overflow-x-auto min-w-0 ml-auto">
              <label className="flex items-center gap-1.5 text-xs flex-none whitespace-nowrap" style={{ color: "var(--text-muted)" }}>
                <span className="hidden xl:inline">{uiT("shell.themeLabel")}</span>
                <select
                  className="l-select !py-1 !min-h-[30px] text-xs w-[156px]"
                  value={theme}
                  aria-label={uiT("shell.themeLabel")}
                  title={theme === "auto" && resolvedTheme.gpuName ? uiT("shell.themeAutoTitle", { gpu: resolvedTheme.gpuName }) : uiT("shell.themeLabel")}
                  onChange={(e) => setTheme(e.target.value)}
                >
                  {THEMES.map((th) => (
                    <option key={th.id} value={th.id}>
                      {th.id === "auto"
                        ? resolvedTheme.gpuName
                          ? uiT("theme.autoWithGpu", { gpu: resolvedTheme.gpuName })
                          : uiT(th.labelKey)
                        : uiT(th.labelKey)}
                    </option>
                  ))}
                </select>
              </label>

              <label className="flex items-center gap-1.5 text-xs flex-none whitespace-nowrap" style={{ color: "var(--text-muted)" }}>
                <span className="hidden xl:inline">{uiT("shell.langLabel")}</span>
                <select
                  className="l-select !py-1 !min-h-[30px] text-xs w-[116px]"
                  value={locale}
                  aria-label={uiT("shell.langAria")}
                  title={uiT("shell.langTitle")}
                  onChange={(e) => setLocale(e.target.value)}
                >
                  <option value="auto">{uiT("common.auto")}</option>
                  {(schema?.locales ?? []).map((l) => (
                    <option key={l.tag} value={l.tag}>
                      {l.name} ({l.tag})
                    </option>
                  ))}
                </select>
              </label>
            </div>

            <div ref={appearanceRef} className="relative flex-none">
              <button
                type="button"
                className={`l-btn !py-1 !px-2.5 !min-h-[30px] text-xs ${appearanceOpen ? "l-btn-primary" : ""}`}
                aria-expanded={appearanceOpen}
                aria-haspopup="dialog"
                aria-label={uiT("shell.appearanceAria")}
                title={uiT("shell.appearanceAria")}
                onClick={() => setAppearanceOpen((o) => !o)}
              >
                <SlidersHorizontal size={13} />
                <span className="hidden sm:inline">{uiT("shell.appearanceBtn")}</span>
              </button>
              {appearanceOpen && (
                <div
                  role="dialog"
                  aria-label={uiT("shell.appearanceAria")}
                  className="absolute right-0 top-full mt-1.5 z-40 l-card p-3 w-64 flex flex-col gap-3"
                  style={{ background: "var(--bg-card)", boxShadow: "var(--shadow)" }}
                >
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-xs font-semibold" style={{ color: "var(--text-muted)" }}>
                      {uiT("shell.fontLabel")}
                    </span>
                    <div className="l-seg flex-none" role="group" aria-label={uiT("shell.fontAria")} title={uiT("shell.fontTitle")}>
                      {FONTS.map((f) => (
                        <button
                          key={f.id}
                          type="button"
                          className={`l-seg-btn !px-2 !py-0.5 !min-h-[24px] text-[11px] ${font === f.id ? "l-seg-btn-active" : ""}`}
                          aria-pressed={font === f.id}
                          onClick={() => setFont(f.id)}
                        >
                          {f.label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <label className="flex items-center justify-between gap-2 text-xs" style={{ color: "var(--text-muted)" }}>
                    <span className="font-semibold">{uiT("shell.scaleLabel")}</span>
                    <select
                      className="l-select !py-1 !min-h-[30px] text-xs w-[84px] tnum"
                      value={uiScale}
                      aria-label={uiT("shell.scaleAria")}
                      title={uiT("shell.scaleTitle")}
                      onChange={(e) => setUiScale(Number(e.target.value))}
                    >
                      {SCALE_OPTIONS.map((pct) => (
                        <option key={pct} value={pct}>
                          {pct}%
                        </option>
                      ))}
                    </select>
                  </label>
                </div>
              )}
            </div>
          </header>

          {/* D4 read-only lock banner */}
          {(running || warming) && (
            <div
              className="flex items-center gap-2 px-4 py-2 text-sm font-semibold flex-none"
              style={{ background: "var(--warn)", color: "#1c1005" }}
              role="alert"
            >
              <Lock size={16} />
              {uiT("shell.lockBanner")}
              {running && gameStatus.pid != null && (
                <span className="tnum font-normal">PID {gameStatus.pid}</span>
              )}
            </div>
          )}

          {extrasStatusMessage && (
            <div
              className="flex items-center gap-2 px-4 py-1.5 text-xs flex-none"
              style={{
                background: "var(--bg-card-2)",
                borderBottom: "var(--border-width) solid var(--border)",
                color: "var(--text-muted)",
              }}
              role="status"
              aria-live="polite"
            >
              <span className="l-dot l-dot-warn l-pulse" />
              <span>{extrasStatusMessage}</span>
            </div>
          )}

          {bootstrap?.notice && (
            <div
              className="px-4 py-2 text-sm flex-none"
              style={{ background: "var(--bg-card-2)", borderBottom: "var(--border-width) solid var(--border)", color: "var(--text-muted)" }}
              role="status"
            >
              {bootstrap.notice}
            </div>
          )}

          {/* Page */}
          <main className="flex-1 overflow-y-auto min-h-0 p-4">
            {page === "play" && <PlayPage />}
            {page === "graphics" && <GraphicsPage />}
            {page === "controls" && <ControlsPage />}
            {page === "saves" && <SavesPage />}
            {page === "doctor" && <DoctorPage />}
            {page === "sdk" && <SdkPage />}
          </main>
        </div>
      </div>

      {/* Toast */}
      {toast && (
        <div
          className="fixed bottom-4 right-4 z-50 l-card px-4 py-3 max-w-md text-sm"
          style={{ background: "var(--bg-card)", boxShadow: "var(--shadow)", borderColor: "var(--border-strong)" }}
          role="status"
        >
          {toast}
        </div>
      )}

      {/* CloseRequested confirmation */}
      {closeModalOpen && (
        <Modal
          title={warming && !running ? uiT("modal.quitWarmTitle") : uiT("modal.quitGameTitle")}
          onClose={() => setCloseModalOpen(false)}
        >
          <p className="text-sm leading-relaxed">
            {warming && !running
              ? uiT("modal.quitWarmBody")
              : gameStatus.pid
                ? uiT("modal.quitGameBodyPid", { pid: gameStatus.pid })
                : uiT("modal.quitGameBody")}
          </p>
          <div className="flex gap-2 justify-end mt-5 flex-wrap">
            <button type="button" className="l-btn" onClick={() => setCloseModalOpen(false)}>
              {warming && !running ? uiT("modal.keepRunning") : uiT("modal.keepPlaying")}
            </button>
            <button
              type="button"
              className="l-btn l-btn-danger"
              onClick={() => {
                setCloseModalOpen(false);
                void ipc
                  .forceQuitApp(true)
                  .catch((e) => notify(uiTRef.current("toast.forceQuitFailed", { error: errText(e) })));
              }}
            >
              {warming && !running ? uiT("modal.stopWarmQuit") : uiT("modal.stopGameQuit")}
            </button>
          </div>
        </Modal>
      )}

      {/* Preset diff modal */}
      {presetModal && (
        <Modal title={uiT("modal.presetTitle", { name: uiT(PRESET_TITLE_KEYS[presetModal.id]) })} onClose={closePreset} wide>
          <p className="text-sm mb-3" style={{ color: "var(--text-muted)" }}>
            {uiT("modal.presetLead")}
          </p>
          {presetModal.rows.length === 0 ? (
            <p className="text-sm">{uiT("modal.presetNoChanges")}</p>
          ) : (
            <div className="overflow-x-auto">
              <table className="w-full text-sm">
                <thead>
                  <tr className="text-left text-xs uppercase" style={{ color: "var(--text-faint)" }}>
                    <th className="py-1.5 pr-3">{uiT("modal.colFile")}</th>
                    <th className="py-1.5 pr-3">{uiT("modal.colKey")}</th>
                    <th className="py-1.5 pr-3">{uiT("modal.colCurrent")}</th>
                    <th className="py-1.5 pr-3">{uiT("modal.colTarget")}</th>
                    <th className="py-1.5">{uiT("modal.colWhen")}</th>
                  </tr>
                </thead>
                <tbody>
                  {presetModal.rows.map((r, i) => (
                    <tr key={`${r.file}:${r.key}:${i}`} className="border-t" style={{ borderColor: "var(--border)" }}>
                      <td className="py-1.5 pr-3 tnum text-xs">{r.file}</td>
                      <td className="py-1.5 pr-3 tnum font-semibold">{r.key}</td>
                      <td className="py-1.5 pr-3 tnum">{r.current || uiT("common.defaultParen")}</td>
                      <td className="py-1.5 pr-3 tnum" style={{ color: "var(--accent-2)" }}>
                        {r.target || uiT("common.defaultParen")}
                      </td>
                      <td className="py-1.5">
                        <span
                          className={`l-badge ${
                            r.when === "now"
                              ? "l-pill-now"
                              : r.when === "reset"
                                ? "l-pill-reset"
                                : "l-pill-start"
                          }`}
                        >
                          {r.when === "now" ? uiT("common.whenNow") : r.when === "reset" ? uiT("common.whenReset") : uiT("common.whenStart")}
                        </span>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          <div className="flex gap-2 justify-end mt-5">
            <button type="button" className="l-btn" onClick={closePreset}>
              {uiT("common.cancel")}
            </button>
            <button
              type="button"
              className="l-btn l-btn-primary"
              disabled={ctxValue.disabled || presetModal.rows.length === 0}
              onClick={() => void confirmPreset()}
            >
              {uiT("modal.applyPreset")}
            </button>
          </div>
        </Modal>
      )}

    </LauncherContext.Provider>
  );
}
