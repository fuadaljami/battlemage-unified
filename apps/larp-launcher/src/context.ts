import { createContext, useContext } from "react";
import type { ExtrasStatus, SavesSection } from "./lib/bootstrapHydration";
import type { WarmSpeedId } from "./components/WarmSpeedSelect";
import type { UiLocaleTag, UiTranslateFn } from "./lib/i18n";
import type { VramEstimate } from "./lib/vram";
import type {
  AllSettingsSnapshot,
  BenchProgressPayload,
  BenchReportDto,
  BootstrapPayload,
  CacheInfo,
  ConfiguredPaths,
  CrashDiagnosis,
  DoctorReport,
  GameStatusPayload,
  HardwareInfo,
  LauncherState,
  LaunchMode,
  PlayerProfileInfo,
  PresetDiffRow,
  PresetId,
  ResolvedPaths,
  SaveSlotInfo,
  SchemaBundle,
  SdkScanResult,
  SettingDto,
  SettingsPatch,
  SnapshotInfo,
  StartDto,
  VirageProgressPayload,
  VirageSessionSummary,
  WarmProgressPayload,
} from "./ipc-contract";

export type PageId = "play" | "graphics" | "controls" | "saves" | "doctor" | "sdk" | "benchmark";

export const PAGE_ORDER: PageId[] = [
  "play",
  "graphics",
  "controls",
  "saves",
  "doctor",
  "sdk",
  "benchmark",
];

export interface PresetModalState {
  id: PresetId;
  rows: PresetDiffRow[];
}

export interface JumpRequest {
  key: string;
  page: PageId;
  kind: "setting" | "start" | "control";
  seq: number;
}

export interface LauncherContextValue {
  page: PageId;
  setPage: (p: PageId) => void;
  bootstrap: BootstrapPayload | null;
  state: LauncherState | null;
  resolved: ResolvedPaths | null;
  schema: SchemaBundle | null;
  snap: AllSettingsSnapshot | null;
  gameStatus: GameStatusPayload;
  running: boolean;
  warmProgress: WarmProgressPayload | null;
  warming: boolean;
  warmElapsedMs: number | null;
  warmEtaLabel: string | null;
  warmSpeed: WarmSpeedId;
  setWarmSpeed: (next: WarmSpeedId) => void;
  benchProgress: BenchProgressPayload | null;
  benching: boolean;
  benchReports: BenchReportDto[];
  refreshBenchReports: () => Promise<BenchReportDto[]>;
  virageProgress: VirageProgressPayload | null;
  viraging: boolean;
  virageSessions: VirageSessionSummary[];
  refreshVirageSessions: () => Promise<VirageSessionSummary[]>;
  starting: boolean;
  loading: boolean;
  extrasStatus: ExtrasStatus;
  extrasLoading: boolean;
  fatalError: string | null;
  toast: string | null;
  notify: (msg: string) => void;
  logs: string[];
  clearLogs: () => void;
  splash: string | null;
  logo: string | null;
  customHeroBanner: string | null;
  setCustomHeroBannerPath: (path: string | null) => Promise<void>;
  wizardOpen: boolean;
  setWizardOpen: (open: boolean) => void;
  completeFirstRun: () => Promise<void>;
  dismissSetupChecklist: () => Promise<void>;
  commandPaletteOpen: boolean;
  setCommandPaletteOpen: (open: boolean) => void;
  lastInputDevice: "kbm" | "gamepad";
  setLastInputDevice: (dev: "kbm" | "gamepad") => void;
  theme: string;
  effectiveTheme: string;
  setTheme: (theme: string) => void;
  font: string;
  setFont: (font: string) => void;
  uiScale: number;
  setUiScale: (pct: number) => void;
  locale: string;
  resolvedLocale: UiLocaleTag;
  setLocale: (locale: string) => void;
  t: (key: string) => string;
  uiT: UiTranslateFn;
  hardware: HardwareInfo | null;
  doctor: DoctorReport | null;
  refreshDoctor: () => Promise<DoctorReport | null>;
  crashDiagnosis: CrashDiagnosis | null;
  dismissCrashDiagnosis: () => void;
  refreshCrashDiagnosis: (exitCode?: number | null) => Promise<CrashDiagnosis | null>;
  vramEstimate: VramEstimate;
  activeEnv: Record<string, string>;
  /** Hard lock: true only while shader pre-compilation, benchmark, or game startup is active. */
  hardLocked: boolean;
  /** Session lock for bulk/destructive actions, saves, and process launches: true while running or hard-locked. */
  disabled: boolean;

  patch: (p: SettingsPatch) => Promise<void>;
  setSettingValue: (setting: SettingDto, value: string) => Promise<void>;
  setStartValue: (start: StartDto, value: string) => Promise<void>;
  setControlValue: (key: string, value: string) => Promise<void>;
  applyControlsProfile: (profile: "classic" | "modern" | "custom") => Promise<void>;
  currentValue: (key: string) => string | undefined;
  settingDefault: (s: SettingDto) => string;
  isModified: (key: string, def: string | undefined) => boolean;

  recommendedRows: PresetDiffRow[];
  recommendedMap: Record<string, string>;
  refreshRecommended: () => Promise<void>;
  applyRecommendedKey: (key: string) => Promise<void>;

  presetModal: PresetModalState | null;
  openPreset: (id: PresetId) => Promise<void>;
  closePreset: () => void;
  confirmPreset: () => Promise<void>;

  slots: SaveSlotInfo[];
  profiles: PlayerProfileInfo[];
  snapshots: SnapshotInfo[];
  savesErrors: Partial<Record<SavesSection, string>>;
  refreshSaves: () => Promise<void>;
  setSlots: (s: SaveSlotInfo[]) => void;
  setProfiles: (p: PlayerProfileInfo[]) => void;
  setSnapshots: (s: SnapshotInfo[]) => void;

  cacheInfo: CacheInfo | null;
  refreshCache: () => Promise<void>;
  sdkScan: SdkScanResult | null;
  refreshSdk: () => Promise<boolean>;

  highlightKey: string | null;
  jumpRequest: JumpRequest | null;
  clearJumpRequest: () => void;
  jumpTo: (key: string, page: PageId, kind: "setting" | "start" | "control") => void;

  startGame: (mode: LaunchMode) => Promise<boolean>;
  stopGame: () => Promise<void>;
  startWarm: (shadersOnly?: boolean, jobs?: number, drawnOnly?: boolean) => Promise<void>;
  stopWarm: () => Promise<void>;
  dismissWarm: () => void;
  applyBootstrap: (b: BootstrapPayload) => void;
  applySavePaths: (r: { state: LauncherState; resolvedPaths: ResolvedPaths }) => void;
  refreshBootstrap: () => Promise<void>;
  savePathsNow: (paths: ConfiguredPaths) => Promise<void>;
}

export const LauncherContext = createContext<LauncherContextValue | null>(null);

export function useLauncher(): LauncherContextValue {
  const ctx = useContext(LauncherContext);
  if (!ctx) throw new Error("useLauncher must be used inside LauncherProvider");
  return ctx;
}
