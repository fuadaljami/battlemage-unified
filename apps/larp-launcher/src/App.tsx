import { IncidentDialog } from "./components/IncidentDialog";
import { ESCAPE_PRIORITY, escapeCoordinator } from "./lib/escapeLayer";
import { useEscapeLayer } from "./lib/useEscapeLayer";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import {
  Activity,
  AlertTriangle,
  Gamepad2,
  HeartPulse,
  History,
  Info,
  Lock,
  PanelLeft,
  Play,
  Puzzle,
  Settings2,
  SlidersHorizontal,
} from "lucide-react";
import {
  IPC_EVENTS,
  ipc,
  onLauncherEvent,
  type AllSettingsSnapshot,
  type BenchProgressPayload,
  type BenchReportDto,
  type BootstrapPayload,
  type CacheInfo,
  type CrashDiagnosis,
  type DoctorReport,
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
  type VirageProgressPayload,
  type VirageSessionSummary,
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
import { computeVramEstimate } from "./lib/vram";
import {
  computeWarmPercent,
  createWarmEtaState,
  formatWarmElapsed,
  isCurrentWarmRunEvent,
  mergeInitialWarmReply,
  updateWarmEta,
  type WarmEtaState,
} from "./lib/warm";
import type { WarmSpeedId } from "./components/WarmSpeedSelect";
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
import { Titlebar } from "./components/Titlebar";
import { CommandPalette } from "./components/CommandPalette";
import { SetupWizard } from "./components/SetupWizard";
import PlayPage from "./pages/PlayPage";
import GraphicsPage from "./pages/GraphicsPage";
import ControlsPage from "./pages/ControlsPage";
import SavesPage from "./pages/SavesPage";
import DoctorPage from "./pages/DoctorPage";
import SdkPage from "./pages/SdkPage";
import BenchmarkPage from "./pages/BenchmarkPage";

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

function shortGpuName(raw: string | null | undefined): string {
  if (!raw) return "";
  return raw
    .replace(/\(R\)/gi, "")
    .replace(/\(TM\)/gi, "")
    .replace(/\s+Graphics$/i, "")
    .replace(/\s+/g, " ")
    .trim();
}

const SCALE_OPTIONS = [75, 85, 90, 100, 110, 125, 150, 175] as const;

function nearestScalePct(pct: number): number {
  return SCALE_OPTIONS.reduce(
    (best, opt) => (Math.abs(opt - pct) < Math.abs(best - pct) ? opt : best),
    100
  );
}

const NAV: { id: PageId; labelKey: UiKey; fallbackLabel: string; icon: typeof Play; groupKey: UiKey }[] = [
  { id: "play", labelKey: "nav.play", fallbackLabel: "Play", icon: Play, groupKey: "nav.groupPlay" },
  { id: "graphics", labelKey: "nav.graphics", fallbackLabel: "Graphics", icon: Settings2, groupKey: "nav.groupPlay" },
  { id: "controls", labelKey: "nav.controls", fallbackLabel: "Controls", icon: Gamepad2, groupKey: "nav.groupPlay" },
  { id: "saves", labelKey: "nav.saves", fallbackLabel: "Saves & Backups", icon: History, groupKey: "nav.groupData" },
  { id: "doctor", labelKey: "nav.doctor", fallbackLabel: "System Check", icon: HeartPulse, groupKey: "nav.groupTools" },
  { id: "sdk", labelKey: "nav.sdk", fallbackLabel: "Graphics Tools", icon: Puzzle, groupKey: "nav.groupTools" },
  { id: "benchmark", labelKey: "nav.benchmark" as UiKey, fallbackLabel: "Benchmark", icon: Activity, groupKey: "nav.groupTools" },
];

const DEAD_START_KEYS = new Set(["panel_shown", "graphics_preset"]);

const PRESET_TITLE_KEYS: Partial<Record<PresetId, UiKey>> = {
  b580Smooth: "preset.b580Smooth" as UiKey,
  recommended: "preset.recommended",
  low: "preset.low",
  medium: "preset.medium",
  high: "preset.high",
  ultra: "preset.ultra",
};

function presetDisplayName(id: PresetId, t: (k: UiKey) => string): string {
  if (id === "b580Smooth") return "B580 12 GB Smooth";
  if (id === "seriesS") return "Series S";
  if (id === "seriesX") return "Series X / PS5";
  if (id === "ps5Pro") return "PS5 Pro";
  const key = PRESET_TITLE_KEYS[id];
  return key ? t(key) : id;
}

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
    return { dataTheme: "graphite", gpuName: null, dark: true, captionRgb: [0x0c, 0x0e, 0x16] };
  }
  if (vendor === "intel") {
    return { dataTheme: "gpu-intel", gpuName: "Arc Cobalt", dark: true, captionRgb: [0x0c, 0x0e, 0x16] };
  }
  if (vendor === "nvidia") {
    return { dataTheme: "gpu-nvidia", gpuName: "GeForce Emerald", dark: true, captionRgb: [0x0b, 0x0e, 0x14] };
  }
  if (vendor === "amd") {
    return { dataTheme: "gpu-amd", gpuName: "Radeon Crimson", dark: true, captionRgb: [0x10, 0x0c, 0x0e] };
  }
  return {
    dataTheme: "graphite",
    gpuName: vendor ? "Graphite" : null,
    dark: true,
    captionRgb: [0x0c, 0x0e, 0x16],
  };
}

function scaleFractionToPct(v: number | undefined): number {
  if (!v || !Number.isFinite(v)) return 100;
  const pct = v > 10 ? v : v * 100;
  return nearestScalePct(Math.min(175, Math.max(75, Math.round(pct))));
}

const WARM_SPEED_STORAGE_KEY = "larp.warmSpeed";
const VALID_WARM_SPEEDS: readonly WarmSpeedId[] = ["auto", "quiet", "fast", "max"];

function readStoredWarmSpeed(): WarmSpeedId {
  try {
    const raw = window.localStorage.getItem(WARM_SPEED_STORAGE_KEY);
    if (raw && (VALID_WARM_SPEEDS as readonly string[]).includes(raw)) {
      return raw as WarmSpeedId;
    }
  } catch {
    // ignore storage errors
  }
  return "auto";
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
  const warmRunIdRef = useRef<number>(0);
  const dismissedWarmRunIdRef = useRef<number>(0);
  const [warmNowMs, setWarmNowMs] = useState<number>(() => Date.now());
  const warmStartRef = useRef<number | null>(null);
  const warmEtaStateRef = useRef<WarmEtaState>(createWarmEtaState());
  const [warmSpeed, setWarmSpeedState] = useState<WarmSpeedId>(readStoredWarmSpeed);
  const setWarmSpeed = useCallback((next: WarmSpeedId) => {
    setWarmSpeedState(next);
    try {
      window.localStorage.setItem(WARM_SPEED_STORAGE_KEY, next);
    } catch {
      // ignore storage errors
    }
  }, []);
  const [benchProgress, setBenchProgress] = useState<BenchProgressPayload | null>(null);
  const [benchReports, setBenchReports] = useState<BenchReportDto[]>([]);
  const [virageProgress, setVirageProgress] = useState<VirageProgressPayload | null>(null);
  const [virageSessions, setVirageSessions] = useState<VirageSessionSummary[]>([]);
  const [customHeroBanner, setCustomHeroBanner] = useState<string | null>(null);
  const [wizardOpen, setWizardOpen] = useState(false);
  const wizardCheckedRef = useRef(false);
  const [commandPaletteOpen, setCommandPaletteOpen] = useState(false);
  const [lastInputDevice, setLastInputDevice] = useState<"kbm" | "gamepad">("kbm");
  const [ctrlHeld, setCtrlHeld] = useState(false);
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
  const [presetShowAll, setPresetShowAll] = useState(false);
  const [closeModalOpen, setCloseModalOpen] = useState(false);
  const [slots, setSlots] = useState<SaveSlotInfo[]>([]);
  const [profiles, setProfiles] = useState<PlayerProfileInfo[]>([]);
  const [snapshots, setSnapshots] = useState<SnapshotInfo[]>([]);
  const [savesErrors, setSavesErrors] = useState<Partial<Record<SavesSection, string>>>({});
  const prevDataDirRef = useRef<string | null>(null);
  const [cacheInfo, setCacheInfo] = useState<CacheInfo | null>(null);
  const [sdkScan, setSdkScan] = useState<SdkScanResult | null>(null);
  const [hardware, setHardware] = useState<HardwareInfo | null>(null);
  const [doctor, setDoctor] = useState<DoctorReport | null>(null);
  const [crashDiagnosis, setCrashDiagnosis] = useState<CrashDiagnosis | null>(null);
  const [recommendedRows, setRecommendedRows] = useState<PresetDiffRow[]>([]);
  const [highlightKey, setHighlightKey] = useState<string | null>(null);
  const [jumpRequest, setJumpRequest] = useState<JumpRequest | null>(null);
  const jumpSeqRef = useRef(0);
  const patchGenRef = useRef(0);
  const uiPrefsRef = useRef<UiPrefs | undefined>(undefined);
  const [sidebarCollapsed, setSidebarCollapsed] = useState<boolean>(
    () => typeof window !== "undefined" && window.innerWidth < 1360,
  );
  const sidebarManualRef = useRef(false);
  const [appearanceOpen, setAppearanceOpen] = useState(false);
  const appearanceRef = useRef<HTMLDivElement>(null);
  const [starting, setStarting] = useState(false);
  const startingRef = useRef(false);

  const running = gameStatus.running;
  const warming = Boolean(warmProgress?.running);
  const benching = Boolean(benchProgress?.running);
  const viraging = Boolean(virageProgress?.running);
  const hardLocked = warming || benching || viraging || starting;
  const disabled = running || hardLocked;

  useEffect(() => {
    if (!warming) {
      warmStartRef.current = null;
      warmEtaStateRef.current = createWarmEtaState();
      return;
    }
    if (warmStartRef.current == null) {
      warmStartRef.current = Date.now();
    }
    setWarmNowMs(Date.now());
    const id = window.setInterval(() => {
      setWarmNowMs(Date.now());
    }, 1000);
    return () => window.clearInterval(id);
  }, [warming]);

  const warmActive = Boolean(warmProgress && warmProgress.stage !== "idle");
  const warmIsNoCatalog = Boolean(
    warmProgress &&
      warmProgress.stage === "done" &&
      warmProgress.total === 0 &&
      warmProgress.message.toLowerCase().includes("no shader catalog"),
  );
  const warmPct = warmProgress
    ? computeWarmPercent(warmProgress.stage, warmProgress.done, warmProgress.total, warmIsNoCatalog)
    : 0;
  const warmCurrentNowMs = warming ? Math.max(warmNowMs, Date.now()) : warmNowMs;
  if (warming && warmStartRef.current == null) {
    warmStartRef.current = warmCurrentNowMs;
  }
  let warmEtaLabel: string | null = null;
  if (warmProgress && warmProgress.running && warmProgress.total > 0) {
    const updated = updateWarmEta(
      warmEtaStateRef.current,
      warmProgress.stage,
      warmProgress.done,
      warmProgress.total,
      warmCurrentNowMs,
      warmPct,
    );
    warmEtaStateRef.current = updated.state;
    warmEtaLabel = updated.label;
  }
  const warmElapsedMs: number | null = warmProgress
    ? warmProgress.running
      ? warmProgress.elapsedMs != null && warmProgress.elapsedMs > 0
        ? warmProgress.elapsedMs
        : Math.max(0, warmCurrentNowMs - (warmStartRef.current ?? warmCurrentNowMs))
      : warmProgress.elapsedMs ?? null
    : null;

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
    if (!wizardCheckedRef.current) {
      wizardCheckedRef.current = true;
      if (!b.state.firstRunCompleted) {
        setWizardOpen(true);
      }
    }
  }, []);

  const refreshBenchReports = useCallback(async (): Promise<BenchReportDto[]> => {
    try {
      const list = await ipc.listBenchReports();
      setBenchReports(list);
      return list;
    } catch {
      return [];
    }
  }, []);

  const setCustomHeroBannerPath = useCallback(async (path: string | null) => {
    const nextState = await ipc.setCustomHeroBanner(path);
    setBootstrap((b) => (b ? { ...b, state: nextState } : b));
    if (path) {
      const uri = await ipc.readCustomHeroBanner();
      setCustomHeroBanner(uri);
    } else {
      setCustomHeroBanner(null);
    }
  }, []);

  const completeFirstRun = useCallback(async () => {
    const nextState = await ipc.setOnboardingState(true, null);
    setBootstrap((b) => (b ? { ...b, state: nextState } : b));
  }, []);

  const dismissSetupChecklist = useCallback(async () => {
    const nextState = await ipc.setOnboardingState(null, true);
    setBootstrap((b) => (b ? { ...b, state: nextState } : b));
  }, []);

  // Auto-collapse sidebar below 1360px viewport width (unlocks 1280x720 cleanly!)
  useEffect(() => {
    const onResize = () => {
      if (sidebarManualRef.current) return;
      setSidebarCollapsed(window.innerWidth < 1360);
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  // Reveal Ctrl+1..7 hints when Ctrl is held; track KBM input device
  useEffect(() => {
    const onDown = (e: KeyboardEvent) => {
      if (e.key === "Control") setCtrlHeld(true);
      setLastInputDevice("kbm");
    };
    const onUp = (e: KeyboardEvent) => {
      if (e.key === "Control") setCtrlHeld(false);
    };
    const onBlur = () => setCtrlHeld(false);
    const onPtr = () => setLastInputDevice("kbm");
    const onGp = () => setLastInputDevice("gamepad");
    window.addEventListener("keydown", onDown);
    window.addEventListener("keyup", onUp);
    window.addEventListener("blur", onBlur);
    window.addEventListener("pointerdown", onPtr);
    window.addEventListener("gamepadconnected", onGp);
    return () => {
      window.removeEventListener("keydown", onDown);
      window.removeEventListener("keyup", onUp);
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("pointerdown", onPtr);
      window.removeEventListener("gamepadconnected", onGp);
    };
  }, []);

  const refreshDoctor = useCallback(async (): Promise<DoctorReport | null> => {
    try {
      const r = await ipc.doctorRun();
      setDoctor(r);
      return r;
    } catch {
      return null;
    }
  }, []);

  const refreshCrashDiagnosis = useCallback(async (exitCode?: number | null): Promise<CrashDiagnosis | null> => {
    try {
      const d = await ipc.diagnoseLastCrash(exitCode ?? null);
      setCrashDiagnosis(d);
      return d;
    } catch {
      return null;
    }
  }, []);

  const dismissCrashDiagnosis = useCallback(() => {
    setCrashDiagnosis(null);
  }, []);

  const refreshVirageSessions = useCallback(async (): Promise<VirageSessionSummary[]> => {
    try {
      const list = await ipc.listVirageSessions();
      setVirageSessions(list);
      return list;
    } catch {
      return [];
    }
  }, []);

  // Load initial bench reports + custom hero banner + doctor/crash diagnosis after bootstrap unlocks
  useEffect(() => {
    if (loading || !bootstrap) return;
    void refreshBenchReports();
    void refreshVirageSessions();
    void ipc.benchStatus().then(setBenchProgress).catch(() => {});
    void ipc.virageStatus().then(setVirageProgress).catch(() => {});
    void refreshDoctor();
    void refreshCrashDiagnosis(null);
    if (bootstrap.state.customHeroBannerPath) {
      void ipc.readCustomHeroBanner().then(setCustomHeroBanner).catch(() => setCustomHeroBanner(null));
    } else {
      setCustomHeroBanner(null);
    }
  }, [loading, bootstrap?.state.customHeroBannerPath, refreshBenchReports, refreshVirageSessions, refreshDoctor, refreshCrashDiagnosis]);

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

  useEscapeLayer(
    "app-appearance-popover",
    appearanceOpen,
    () => setAppearanceOpen(false),
    ESCAPE_PRIORITY.POPOVER,
  );

  useEffect(() => {
    if (!appearanceOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (appearanceRef.current && !appearanceRef.current.contains(e.target as Node)) {
        setAppearanceOpen(false);
      }
    };
    window.addEventListener("pointerdown", onPointerDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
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
        if (payload.exitCode != null && payload.exitCode !== 0) {
          void refreshCrashDiagnosis(payload.exitCode);
        } else if (payload.error) {
          void refreshCrashDiagnosis(payload.exitCode ?? -1);
        } else if (payload.exitCode === 0) {
          setCrashDiagnosis(null);
        }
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
      onLauncherEvent(IPC_EVENTS.BENCH_PROGRESS, (payload) => {
        setBenchProgress(payload);
        if (!payload.running && (payload.status === "done" || payload.reportPath)) {
          void refreshBenchReports();
        }
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.VIRAGE_PROGRESS, (payload) => {
        setVirageProgress(payload);
        if (!payload.running && payload.sessionDir) {
          void refreshVirageSessions();
        }
      })
    );
    track(
      onLauncherEvent(IPC_EVENTS.WARM_PROGRESS, (payload) => {
        if (!isCurrentWarmRunEvent(payload, warmRunIdRef.current)) {
          return;
        }
        if (payload.runId != null && payload.runId > warmRunIdRef.current) {
          warmRunIdRef.current = payload.runId;
        }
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
            const finishedRunId = payload.runId;
            warmDismissTimer.current = window.setTimeout(() => {
              setWarmProgress((cur) => {
                if (cur && !cur.running && cur.runId === finishedRunId) {
                  if (finishedRunId != null && finishedRunId > dismissedWarmRunIdRef.current) {
                    dismissedWarmRunIdRef.current = finishedRunId;
                  }
                  return null;
                }
                return cur;
              });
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
      if (hardLocked) {
        notify(uiTRef.current("toast.settingsLocked"));
        throw new Error("locked");
      }
      const gen = ++patchGenRef.current;
      const next = await ipc.saveSettingsPatch(p);
      if (gen !== patchGenRef.current) return;
      setSnap(next);
      void refreshRecommended();
      const touchesOverrideKey =
        p.menu?.console !== undefined ||
        p.menu?.stream_budget !== undefined ||
        p.menu?.card_budget !== undefined ||
        p.settings?.console !== undefined ||
        p.settings?.stream_budget !== undefined ||
        p.settings?.card_budget !== undefined;
      if (touchesOverrideKey) {
        void refreshBootstrap();
      }
    },
    [hardLocked, notify, refreshRecommended, refreshBootstrap]
  );

  const setLocale = useCallback(
    (loc: string) => {
      if (hardLocked) {
        notify(uiTRef.current("toast.settingsLocked"));
        return;
      }
      const wire = loc === "auto" ? "default" : loc;
      void patch({ settings: { language: wire } })
        .then(() => {
          setLocaleState(loc);
          if (running) {
            notify(uiTRef.current("toast.languageUpdatedRestart"));
          }
        })
        .catch((e) => {
          const msg = errText(e);
          if (msg !== "locked") notify(uiTRef.current("toast.saveLanguageFailed", { error: msg }));
        });
    },
    [hardLocked, running, notify, patch]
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
        setPresetShowAll(false);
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
      notify(uiTRef.current("toast.presetApplied", { name: presetDisplayName(id, uiTRef.current) }));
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
        setCrashDiagnosis(null);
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
    async (shadersOnly?: boolean, jobs?: number, drawnOnly?: boolean) => {
      if (startingRef.current || running || warming) return;
      startingRef.current = true;
      setStarting(true);
      if (warmDismissTimer.current) {
        window.clearTimeout(warmDismissTimer.current);
        warmDismissTimer.current = null;
      }
      // Clear any leftover terminal banner from a prior run before starting a new one
      // so the merge guard below only compares events belonging to this run.
      setWarmProgress(null);
      try {
        const initial = await ipc.startWarm(shadersOnly ?? null, jobs ?? null, drawnOnly ?? null);
        if (initial.runId != null && initial.runId > warmRunIdRef.current) {
          warmRunIdRef.current = initial.runId;
        }
        setWarmProgress((cur) =>
          mergeInitialWarmReply(cur, initial, dismissedWarmRunIdRef.current),
        );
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
    setWarmProgress((cur) => {
      if (cur?.running) return cur;
      if (cur?.runId != null && cur.runId > dismissedWarmRunIdRef.current) {
        dismissedWarmRunIdRef.current = cur.runId;
      }
      return null;
    });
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

  useEscapeLayer(
    "app-preset-modal",
    Boolean(presetModal),
    () => setPresetModal(null),
    ESCAPE_PRIORITY.DIALOG,
  );
  useEscapeLayer(
    "app-close-modal",
    closeModalOpen,
    () => setCloseModalOpen(false),
    ESCAPE_PRIORITY.DIALOG,
  );

  const closeTopModal = useCallback(() => {
    if (escapeCoordinator.dismissTop()) return;
    if (commandPaletteOpen) setCommandPaletteOpen(false);
    else if (presetModal) setPresetModal(null);
    else if (closeModalOpen) setCloseModalOpen(false);
    else if (wizardOpen) setWizardOpen(false);
    else (document.activeElement as HTMLElement | null)?.blur?.();
  }, [commandPaletteOpen, presetModal, closeModalOpen, wizardOpen]);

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

  // Keyboard shortcuts (Escape dismissal is handled centrally by escapeCoordinator)
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.key === "Escape") {
        return;
      }
      const modalOpen = Boolean(
        presetModal ||
          closeModalOpen ||
          wizardOpen ||
          document.querySelector('[role="dialog"]'),
      );
      if (modalOpen) {
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key >= "1" && e.key <= "7") {
        e.preventDefault();
        setPage(PAGE_ORDER[Number(e.key) - 1]);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setCommandPaletteOpen((open) => !open);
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
        setCommandPaletteOpen(true);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [commandPaletteOpen, presetModal, closeModalOpen, wizardOpen, appearanceOpen, closeTopModal]);

  const vramEstimate = useMemo(
    () =>
      computeVramEstimate(
        hardware,
        snap?.settings ?? {},
        snap?.layer ?? {},
        snap?.menu ?? {},
      ),
    [hardware, snap],
  );

  const extrasLoading = useMemo(() => isAnyExtrasLoading(extrasStatus), [extrasStatus]);
  const extrasStatusMessage = useMemo(() => {
    const effective =
      cacheInfo !== null && extrasStatus.cache === "loading"
        ? { ...extrasStatus, cache: "ready" as const }
        : extrasStatus;
    return formatExtrasStatusMessage(effective, uiT);
  }, [cacheInfo, extrasStatus, uiT]);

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
    warmElapsedMs,
    warmEtaLabel,
    warmSpeed,
    setWarmSpeed,
    benchProgress,
    benching,
    benchReports,
    refreshBenchReports,
    virageProgress,
    viraging,
    virageSessions,
    refreshVirageSessions,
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
    customHeroBanner,
    setCustomHeroBannerPath,
    wizardOpen,
    setWizardOpen,
    completeFirstRun,
    dismissSetupChecklist,
    commandPaletteOpen,
    setCommandPaletteOpen,
    lastInputDevice,
    setLastInputDevice,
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
    doctor,
    refreshDoctor,
    crashDiagnosis,
    dismissCrashDiagnosis,
    refreshCrashDiagnosis,
    vramEstimate,
    activeEnv: bootstrap?.activeEnv ?? {},
    hardLocked,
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
  const appVersion = bootstrap?.appVersion ?? "0.6.0-test";

  return (
    <LauncherContext.Provider value={ctxValue}>
      <div
        className={`h-screen w-screen overflow-hidden flex flex-col ${ctrlHeld ? "l-show-shortcuts" : ""}`}
        style={{ background: "var(--bg-base)", color: "var(--text-primary)" }}
      >
        {/* Native Windows 11 36px Custom Titlebar */}
        <Titlebar
          version={appVersion}
          onOpenPalette={() => setCommandPaletteOpen(true)}
        />

        {/* Workspace Row */}
        <div className="flex-1 flex min-h-0 overflow-hidden">
          {/* Collapsible Left Sidebar (224px expanded / 60px icon rail) */}
          <aside
            className={`flex flex-col flex-none min-h-0 ${sidebarCollapsed ? "w-[60px]" : "w-[224px]"}`}
            style={{
              background: "var(--bg-lowest)",
              borderRight: "var(--border-width) solid var(--border-subtle)",
            }}
          >
            <div className={`flex items-center ${sidebarCollapsed ? "justify-center" : "justify-between"} px-2.5 h-10 flex-none`}>
              {!sidebarCollapsed && (
                <span
                  className="text-[10.5px] font-semibold uppercase tracking-[0.08em] px-1"
                  style={{ color: "var(--text-faint)" }}
                >
                  Launcher
                </span>
              )}
              <button
                type="button"
                className="l-btn l-btn-ghost !px-1.5 !min-h-[26px]"
                aria-expanded={!sidebarCollapsed}
                onClick={() => {
                  sidebarManualRef.current = true;
                  setSidebarCollapsed((c) => !c);
                }}
                aria-label={sidebarCollapsed ? uiT("shell.expandSidebar") : uiT("shell.collapseSidebar")}
                title={sidebarCollapsed ? uiT("shell.expandSidebar") : uiT("shell.collapseSidebar")}
              >
                <PanelLeft size={15} />
              </button>
            </div>

            <nav className="flex flex-col gap-0.5 px-2 flex-1 min-h-0 overflow-y-auto" aria-label={uiT("nav.pagesAria")}>
              {NAV.map((n, i) => {
                const Icon = n.icon;
                const active = page === n.id;
                const rawLabel = uiT(n.labelKey);
                const label = rawLabel === n.labelKey ? n.fallbackLabel : rawLabel;
                const showGroupHeader = !sidebarCollapsed && (i === 0 || NAV[i - 1].groupKey !== n.groupKey);
                return (
                  <div key={n.id} className="flex flex-col">
                    {showGroupHeader && (
                      <div
                        className={`px-2.5 pb-1 text-[10px] font-semibold uppercase tracking-[0.08em] ${i === 0 ? "pt-0.5" : "pt-3"}`}
                        style={{ color: "var(--text-faint)" }}
                      >
                        {uiT(n.groupKey)}
                      </div>
                    )}
                    <button
                      type="button"
                      aria-current={active ? "page" : undefined}
                      className={`l-nav-item flex items-center ${sidebarCollapsed ? "justify-center px-0" : "gap-2.5 px-2.5"} h-[34px] rounded-md text-left text-[13px] font-medium cursor-pointer transition-colors duration-100`}
                      style={
                        active
                          ? {
                              background: "var(--bg-high)",
                              color: "var(--accent-2)",
                              border: "1px solid var(--accent-line)",
                            }
                          : {
                              color: "var(--text-muted)",
                              border: "1px solid transparent",
                              background: "transparent",
                            }
                      }
                      onClick={() => setPage(n.id)}
                      title={`${label} (Ctrl+${i + 1})`}
                    >
                      <Icon size={16} className="flex-none" />
                      {!sidebarCollapsed && <span className="truncate flex-1">{label}</span>}
                      {!sidebarCollapsed && (
                        <span className="l-kbd-hint mono-sm text-[10px] flex-none" style={{ color: "var(--text-faint)" }}>
                          Ctrl+{i + 1}
                        </span>
                      )}
                    </button>
                  </div>
                );
              })}
            </nav>

            {/* Sidebar Footer: Appearance Popover + Single-Source Hardware Pill */}
            <div
              className="p-2 flex flex-col gap-2 flex-none"
              style={{ borderTop: "var(--border-width) solid var(--border-subtle)" }}
            >
              <div ref={appearanceRef} className="relative">
                <button
                  type="button"
                  className={`l-btn l-btn-ghost w-full !min-h-[30px] text-[12px] ${sidebarCollapsed ? "!px-0 justify-center" : "justify-start px-2"}`}
                  aria-expanded={appearanceOpen}
                  aria-haspopup="dialog"
                  aria-label={uiT("shell.appearanceAria")}
                  title={uiT("shell.appearanceAria")}
                  onClick={() => setAppearanceOpen((o) => !o)}
                >
                  <SlidersHorizontal size={14} className="flex-none" />
                  {!sidebarCollapsed && <span className="truncate">{uiT("shell.appearanceBtn")}</span>}
                </button>
                {appearanceOpen && (
                  <div
                    role="dialog"
                    aria-label={uiT("shell.appearanceAria")}
                    className="fixed bottom-12 left-3 z-50 w-72 rounded-xl p-3.5 flex flex-col gap-3"
                    style={{
                      background: "var(--bg-panel)",
                      border: "var(--border-width) solid var(--border-default)",
                      boxShadow: "var(--shadow)",
                    }}
                  >
                    <label className="flex flex-col gap-1 text-xs" style={{ color: "var(--text-muted)" }}>
                      <span className="font-semibold">{uiT("shell.themeLabel")}</span>
                      <select
                        className="l-select w-full text-xs"
                        value={theme}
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
                    <label className="flex flex-col gap-1 text-xs" style={{ color: "var(--text-muted)" }}>
                      <span className="font-semibold">{uiT("shell.langLabel")}</span>
                      <select
                        className="l-select w-full text-xs"
                        value={locale}
                        disabled={hardLocked}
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
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-xs font-semibold" style={{ color: "var(--text-muted)" }}>
                        {uiT("shell.fontLabel")}
                      </span>
                      <div className="l-seg flex-none" role="group" aria-label={uiT("shell.fontAria")}>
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

              {/* Single Source of Truth Hardware Pill */}
              <div
                className={`rounded-lg ${sidebarCollapsed ? "p-2 flex justify-center" : "p-2.5 flex flex-col gap-0.5"}`}
                style={{
                  background: "var(--bg-low)",
                  border: "var(--border-width) solid var(--border-subtle)",
                }}
                title={
                  hardware
                    ? `${hardware.gpuName ?? "GPU"} · ${hardware.driverVersion} · GPU Upload Heap ${hardware.rebarStatus}`
                    : "Detecting adapter"
                }
              >
                {sidebarCollapsed ? (
                  <span
                    className={`l-dot ${
                      fatalError || extrasStatus.hardware === "error"
                        ? "l-dot-bad"
                        : !runtimeReady
                          ? "l-dot-warn"
                          : "l-dot-ok"
                    }`}
                  />
                ) : (
                  <>
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-[10px] font-semibold uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>
                        Primary Adapter
                      </span>
                      <span
                        className={`l-dot ${
                          hardware
                            ? hardware.rebarStatus === "Enabled"
                              ? "l-dot-ok"
                              : "l-dot-warn"
                            : "l-dot-off"
                        }`}
                      />
                    </div>
                    <div className="mono-sm text-[11px] font-semibold truncate" style={{ color: "var(--text-primary)" }}>
                      {shortGpuName(hardware?.gpuName) || (extrasStatus.hardware === "loading" ? "Detecting GPU…" : "No GPU reported")}
                    </div>
                    <div className="mono-sm text-[10.5px] truncate" style={{ color: "var(--text-muted)" }}>
                      {hardware
                        ? `${hardware.driverVersion} · GPU Upload Heap ${hardware.rebarStatus === "Enabled" ? "ON" : hardware.rebarStatus}`
                        : runtimeReady
                          ? "Runtime ready"
                          : "larp.exe missing"}
                    </div>
                  </>
                )}
              </div>
            </div>
          </aside>

          {/* Main Content Column */}
          <div className="flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden">
            {/* Status banner: hard lock during warm/bench, calm restart notice while game is running */}
            {(benching || viraging || warming) && (
              <div
                className="flex items-center gap-2 px-4 py-1.5 text-[12px] font-semibold flex-none"
                style={{
                  background: "var(--warn-soft)",
                  borderBottom: "1px solid var(--warn-line)",
                  color: "var(--warn)",
                }}
                role="alert"
              >
                <Lock size={14} />
                <span>
                  {benching
                    ? benchProgress?.currentZoneName
                      ? uiT("shell.benchLockBannerZone", { zone: benchProgress.currentZoneName })
                      : uiT("shell.benchLockBanner")
                    : viraging
                      ? virageProgress?.status === "downloading" || virageProgress?.status === "verifying"
                        ? virageProgress.message || "Downloading PortWatch VIrage v1.1.2…"
                        : uiT("shell.benchLockBanner")
                      : uiT("shell.warmLockBanner")}
                </span>
              </div>
            )}
            {running && !benching && !viraging && !warming && (
              <div
                className="flex items-center gap-2 px-4 py-1.5 text-[12px] font-medium flex-none"
                style={{
                  background: "var(--accent-soft)",
                  borderBottom: "1px solid var(--accent-line)",
                  color: "var(--info)",
                }}
                role="status"
                aria-live="polite"
              >
                <Info size={14} />
                <span>
                  {uiT("shell.runningRestartNotice")}
                </span>
              </div>
            )}

            {extrasStatusMessage && (
              <div
                className="flex items-center gap-2 px-4 py-1 text-[11.5px] flex-none"
                style={{
                  background: "var(--bg-card-2)",
                  borderBottom: "var(--border-width) solid var(--border-subtle)",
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
                className="px-4 py-1.5 text-[12px] flex-none"
                style={{
                  background: "var(--bg-card-2)",
                  borderBottom: "var(--border-width) solid var(--border-subtle)",
                  color: "var(--text-muted)",
                }}
                role="status"
              >
                {bootstrap.notice}
              </div>
            )}

            {/* Page area — Graphics manages its own inner split scroll */}
            <main
              className={`flex-1 min-h-0 min-w-0 ${
                page === "graphics"
                  ? "overflow-hidden flex flex-col px-5 pt-4 pb-0"
                  : "overflow-y-auto px-6 py-5"
              }`}
            >
              {page === "play" && <PlayPage />}
              {page === "graphics" && <GraphicsPage />}
              {page === "controls" && <ControlsPage />}
              {page === "saves" && <SavesPage />}
              {page === "doctor" && <DoctorPage />}
              {page === "sdk" && <SdkPage />}
              {page === "benchmark" && <BenchmarkPage />}
            </main>
          </div>
        </div>

        {/* Persistent non-modal Shader Pre-Compile Progress Strip */}
        {warmActive && warmProgress && (
          <div
            className="flex items-center gap-2.5 px-4 h-9 flex-none min-w-0"
            style={{
              background: "var(--bg-panel)",
              borderTop: "var(--border-width) solid var(--border-default)",
            }}
            role="status"
            aria-live="polite"
          >
            <span className={`l-dot flex-none ${warmProgress.running ? "l-dot-accent l-pulse" : warmProgress.stage === "done" ? "l-dot-ok" : "l-dot-warn"}`} />
            <span className="mono-sm text-[11.5px] font-medium truncate min-w-0">
              {warmProgress.running
                ? uiT("shell.warmStripProgress", {
                    stage: warmProgress.stage,
                    done: warmProgress.done,
                    total: warmProgress.total || "?",
                  })
                : warmProgress.message || uiT("shell.warmStripFallback", { stage: warmProgress.stage })}
            </span>
            <div className="flex-1 min-w-[64px] max-w-[220px] h-1.5 rounded-full overflow-hidden" style={{ background: "var(--bg-high)" }}>
              <div
                className="h-full rounded-full transition-all duration-150"
                style={{
                  width: `${warmProgress.total > 0 ? warmPct : 40}%`,
                  background: warmProgress.stage === "error" ? "var(--danger)" : warmProgress.stage === "done" ? "var(--ok)" : "var(--accent)",
                }}
              />
            </div>
            <span className="mono-sm tnum text-[11px] flex-none whitespace-nowrap" style={{ color: "var(--text-muted)" }}>
              {[
                warmProgress.total > 0 ? `${warmPct}%` : null,
                warmElapsedMs != null ? formatWarmElapsed(warmElapsedMs) : null,
                warmProgress.running && warmEtaLabel ? warmEtaLabel : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            </span>
            {warmProgress.running ? (
              <button type="button" className="l-btn !min-h-[24px] !py-0 !px-2.5 text-[11.5px] ml-auto flex-none" onClick={() => void stopWarm()}>
                {uiT("shell.cancelWarm")}
              </button>
            ) : (
              <button type="button" className="l-btn l-btn-ghost !min-h-[24px] !py-0 !px-2 text-[11.5px] ml-auto flex-none" onClick={dismissWarm}>
                {uiT("shell.dismiss")}
              </button>
            )}
          </div>
        )}

        {/* Contextual Bottom Input-Prompt Status Bar (28px, never clips) */}
        <footer
          className="h-7 flex-none px-3.5 flex items-center justify-between gap-4 mono-sm text-[11px]"
          style={{
            background: "var(--bg-lowest)",
            borderTop: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          <div className="flex items-center gap-2 min-w-0 truncate">
            <span
              className={`l-dot ${
                running ? "l-dot-ok" : warming || benching || viraging ? "l-dot-accent" : runtimeReady ? "l-dot-ok" : "l-dot-warn"
              }`}
            />
            <span className="truncate">
              v{appVersion} ·{" "}
              {running
                ? uiT("shell.running")
                : benching || viraging
                  ? uiT("shell.benchmarking")
                  : warming
                    ? uiT("shell.precompiling")
                    : runtimeReady
                      ? uiT("common.ready")
                      : uiT("shell.setupRequired")}
            </span>
          </div>
          <div className="flex items-center gap-3 flex-none whitespace-nowrap" style={{ color: "var(--text-faint)" }}>
            {lastInputDevice === "gamepad" ? (
              <span>D-Pad · LB/RB Tabs · A Confirm · B Back</span>
            ) : (
              <span>↑↓ Navigate · ←→ Change · Ctrl+K Search · Ctrl+S Apply</span>
            )}
          </div>
        </footer>
      </div>

      {/* Modals & Overlays */}
      <CommandPalette />
      <IncidentDialog />
      <SetupWizard />

      {/* Toast */}
      {toast && (
        <div
          className="fixed bottom-10 right-4 z-50 rounded-lg px-4 py-2.5 max-w-md text-[12.5px]"
          style={{
            background: "var(--bg-panel)",
            border: "var(--border-width) solid var(--border-default)",
            boxShadow: "var(--shadow)",
          }}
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
      {presetModal && (() => {
        const settingTitleMap = new Map<string, string>();
        for (const s of schema?.settings ?? []) {
          if (s.label) settingTitleMap.set(s.key, s.label);
        }
        const changedRows = presetModal.rows.filter(
          (r) => (r.current ?? "").trim().toLowerCase() !== (r.target ?? "").trim().toLowerCase(),
        );
        const visiblePresetRows = presetShowAll ? presetModal.rows : changedRows;
        const effectiveVramMb = hardware
          ? hardware.isUma
            ? (hardware.localBudgetMb ?? 0) > 0
              ? (hardware.localBudgetMb ?? 0)
              : Math.floor((hardware.totalRamMb ?? 0) / 2)
            : (hardware.vramMb ?? 0)
          : 0;
        const showPs5ProVramWarn =
          presetModal.id === "ps5Pro" && effectiveVramMb > 0 && effectiveVramMb < 10_240;
        return (
          <Modal
            title={uiT("modal.presetTitle", {
              name: presetDisplayName(presetModal.id, uiT),
            })}
            onClose={closePreset}
            wide
            headerActions={
              <>
                <button type="button" className="l-btn !min-h-[32px]" onClick={closePreset}>
                  {uiT("common.cancel")}
                </button>
                <button
                  type="button"
                  className="l-btn l-btn-primary !min-h-[32px]"
                  disabled={ctxValue.disabled || changedRows.length === 0}
                  onClick={() => void confirmPreset()}
                >
                  {uiT("modal.applyPreset")}
                </button>
              </>
            }
          >
            {showPs5ProVramWarn && (
              <div
                className="rounded-lg px-3 py-2 mb-3 text-xs flex items-start gap-2"
                style={{
                  background: "var(--warn-soft)",
                  border: "var(--border-width) solid var(--warn-line)",
                  color: "var(--warn)",
                }}
              >
                <AlertTriangle size={14} className="flex-none mt-0.5" />
                <span>
                  PS5 Pro targets 12 GB+ VRAM (high RT, shadows, water &amp; textures). Your GPU reports{" "}
                  {(effectiveVramMb / 1024).toFixed(1)} GB — you can still apply this preset, or choose Series S / B580 Smooth for more VRAM headroom.
                </span>
              </div>
            )}
            <div className="flex items-center justify-between gap-3 mb-3 flex-wrap">
              <div className="l-seg" role="group" aria-label="Preset diff filter">
                <button
                  type="button"
                  className={`l-seg-btn ${!presetShowAll ? "l-seg-btn-active" : ""}`}
                  aria-pressed={!presetShowAll}
                  onClick={() => setPresetShowAll(false)}
                >
                  Changed only ({changedRows.length})
                </button>
                <button
                  type="button"
                  className={`l-seg-btn ${presetShowAll ? "l-seg-btn-active" : ""}`}
                  aria-pressed={presetShowAll}
                  onClick={() => setPresetShowAll(true)}
                >
                  All ({presetModal.rows.length})
                </button>
              </div>
              <p className="text-xs" style={{ color: "var(--text-muted)" }}>
                {changedRows.length === 0
                  ? "Already matches this preset."
                  : `${changedRows.length} setting(s) will change on apply.`}
              </p>
            </div>
            {visiblePresetRows.length === 0 ? (
              <div
                className="rounded-lg px-4 py-5 text-sm text-center"
                style={{
                  background: "var(--bg-card-2)",
                  border: "var(--border-width) solid var(--border-subtle)",
                  color: "var(--text-muted)",
                }}
              >
                Already matches this preset.
              </div>
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full text-sm">
                  <thead>
                    <tr className="text-left text-[11px] uppercase tracking-wider" style={{ color: "var(--text-faint)" }}>
                      <th className="py-1.5 pr-3">Setting</th>
                      <th className="py-1.5 pr-3">{uiT("modal.colCurrent")}</th>
                      <th className="py-1.5 pr-3">{uiT("modal.colTarget")}</th>
                      <th className="py-1.5">TAKES EFFECT</th>
                    </tr>
                  </thead>
                  <tbody>
                    {visiblePresetRows.map((r, i) => {
                      const isChanged =
                        (r.current ?? "").trim().toLowerCase() !== (r.target ?? "").trim().toLowerCase();
                      const title = settingTitleMap.get(r.key) ?? humanizeKey(r.key);
                      const showFileBadge = Boolean(r.file && r.file !== "settings.ini");
                      return (
                        <tr
                          key={`${r.file}:${r.key}:${i}`}
                          className="border-t"
                          style={{
                            borderColor: "var(--border-subtle)",
                            opacity: isChanged ? 1 : 0.62,
                          }}
                        >
                          <td className="py-2 pr-3">
                            <div className="flex items-center gap-1.5 flex-wrap">
                              <span className="font-semibold text-[13px]" style={{ color: "var(--text-primary)" }}>
                                {title}
                              </span>
                              {showFileBadge && (
                                <span className="l-badge mono-sm text-[10px]" style={{ color: "var(--text-muted)" }}>
                                  {r.file}
                                </span>
                              )}
                            </div>
                            <div className="mono-sm text-[10.5px]" style={{ color: "var(--text-faint)" }}>
                              {r.key}
                            </div>
                          </td>
                          <td className="py-2 pr-3 mono-sm text-[12px]" style={{ color: "var(--text-muted)" }}>
                            {r.current || uiT("common.defaultParen")}
                          </td>
                          <td
                            className="py-2 pr-3 mono-sm text-[12px] font-medium"
                            style={{ color: isChanged ? "var(--accent-2)" : "var(--text-muted)" }}
                          >
                            {r.target || uiT("common.defaultParen")}
                          </td>
                          <td className="py-2 whitespace-nowrap">
                            <span
                              className={`l-badge ${
                                r.when === "now"
                                  ? "l-pill-now"
                                  : r.when === "reset"
                                    ? "l-pill-reset"
                                    : "l-pill-start"
                              }`}
                            >
                              {r.when === "now" ? "Live" : r.when === "reset" ? "Renderer Reset" : "Next Launch"}
                            </span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </Modal>
        );
      })()}
    </LauncherContext.Provider>
  );
}
