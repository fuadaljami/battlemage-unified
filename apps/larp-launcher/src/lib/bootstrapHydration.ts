export type ProbeKey = "hardware" | "sdk" | "cache" | "saves" | "recommended" | "assets";
export type ProbeState = "idle" | "loading" | "ready" | "error";
export type ExtrasStatus = Record<ProbeKey, ProbeState>;

export const INITIAL_EXTRAS_STATUS: ExtrasStatus = {
  hardware: "idle",
  sdk: "idle",
  cache: "idle",
  saves: "idle",
  recommended: "idle",
  assets: "idle",
};

export type ExtrasStatusKey =
  | "hydration.probe.hardware"
  | "hydration.probe.sdk"
  | "hydration.probe.cache"
  | "hydration.probe.saves"
  | "hydration.checkingRecommended"
  | "hydration.loadingArtwork"
  | "hydration.checkingOne"
  | "hydration.checkingTwo"
  | "hydration.checkingMany"
  | "hydration.listSep";

export type ExtrasStatusTranslator = (
  key: ExtrasStatusKey,
  vars?: Record<string, string | number>
) => string;

const PROBE_STATUS_LABELS: ReadonlyArray<{
  key: ProbeKey;
  i18nKey: Extract<ExtrasStatusKey, `hydration.probe.${string}`>;
  label: string;
}> = [
  { key: "hardware", i18nKey: "hydration.probe.hardware", label: "hardware" },
  { key: "sdk", i18nKey: "hydration.probe.sdk", label: "SDKs" },
  { key: "cache", i18nKey: "hydration.probe.cache", label: "cache" },
  { key: "saves", i18nKey: "hydration.probe.saves", label: "saves" },
];

export function isAnyExtrasLoading(status: ExtrasStatus): boolean {
  return (
    status.hardware === "loading" ||
    status.sdk === "loading" ||
    status.cache === "loading" ||
    status.saves === "loading" ||
    status.recommended === "loading" ||
    status.assets === "loading"
  );
}

export function formatExtrasStatusMessage(
  status: ExtrasStatus,
  translate?: ExtrasStatusTranslator
): string | null {
  const active = PROBE_STATUS_LABELS.filter((p) => status[p.key] === "loading").map((p) =>
    translate ? translate(p.i18nKey) : p.label
  );
  if (active.length === 0) {
    if (status.recommended === "loading") {
      return translate ? translate("hydration.checkingRecommended") : "Checking recommended preset…";
    }
    if (status.assets === "loading") {
      return translate ? translate("hydration.loadingArtwork") : "Loading artwork…";
    }
    return null;
  }
  if (active.length === 1) {
    return translate ? translate("hydration.checkingOne", { a: active[0] }) : `Checking ${active[0]}…`;
  }
  if (active.length === 2) {
    return translate
      ? translate("hydration.checkingTwo", { a: active[0], b: active[1] })
      : `Checking ${active[0]} & ${active[1]}…`;
  }
  const sep = translate ? translate("hydration.listSep") : ", ";
  const head = active.slice(0, -1).join(sep);
  const last = active[active.length - 1];
  return translate ? translate("hydration.checkingMany", { head, last }) : `Checking ${head} & ${last}…`;
}

export type SavesSection = "slots" | "profiles" | "snapshots";

export interface SavesPartial<TSlots, TProfiles, TSnaps> {
  slots?: TSlots;
  profiles?: TProfiles;
  snapshots?: TSnaps;
  errors?: Partial<Record<SavesSection, string>>;
}

export interface HydrationDeps<
  TBoot,
  TSnap,
  TRows,
  TSlots,
  TProfiles,
  TSnaps,
  TCache,
  TSdk,
  THw,
> {
  bootstrap: () => Promise<TBoot>;
  loadAllSettings: () => Promise<TSnap>;
  presetPreviewRecommended: () => Promise<TRows>;
  listSaveSlots: () => Promise<TSlots>;
  listProfiles: () => Promise<TProfiles>;
  listSnapshots: () => Promise<TSnaps>;
  cacheInfo: () => Promise<TCache>;
  sdkScan: () => Promise<TSdk>;
  hardwareInfo: () => Promise<THw>;
  readSplash: (kind: "splash" | "logo") => Promise<string | null>;
}

export interface HydrationCallbacks<
  TBoot,
  TSnap,
  TRows,
  TSlots,
  TProfiles,
  TSnaps,
  TCache,
  TSdk,
  THw,
> {
  onBootstrap: (b: TBoot) => void;
  onSettings: (s: TSnap) => void;
  onShellUnlocked: () => void;
  onRecommended: (rows: TRows) => void;
  onSaves: (partial: SavesPartial<TSlots, TProfiles, TSnaps>) => void;
  onCache: (info: TCache) => void;
  onSdk: (scan: TSdk) => void;
  onHardware: (hw: THw) => void;
  onSplash: (src: string | null) => void;
  onLogo: (src: string | null) => void;
  onProbeState: (key: ProbeKey, state: ProbeState) => void;
}

export interface BootstrapHydrator {
  activate: () => void;
  dispose: () => void;
  isDisposed: () => boolean;
  hydrateShell: () => Promise<void>;
  refreshBackground: () => Promise<void>;
  refreshExtras: () => Promise<void>;
  refreshRecommended: () => Promise<void>;
  refreshSaves: () => Promise<void>;
  refreshCache: () => Promise<void>;
  refreshSdk: () => Promise<boolean>;
  refreshHardware: () => Promise<void>;
  refreshAssets: () => Promise<void>;
  waitForBackground: () => Promise<void>;
}

export function createBootstrapHydrator<
  TBoot,
  TSnap,
  TRows,
  TSlots,
  TProfiles,
  TSnaps,
  TCache,
  TSdk,
  THw,
>(
  deps: HydrationDeps<TBoot, TSnap, TRows, TSlots, TProfiles, TSnaps, TCache, TSdk, THw>,
  callbacks: HydrationCallbacks<TBoot, TSnap, TRows, TSlots, TProfiles, TSnaps, TCache, TSdk, THw>
): BootstrapHydrator {
  let disposed = false;
  let shellGen = 0;
  const probeGen: Record<ProbeKey, number> = {
    hardware: 0,
    sdk: 0,
    cache: 0,
    saves: 0,
    recommended: 0,
    assets: 0,
  };
  let lastBackgroundPromise: Promise<void> = Promise.resolve();

  const isProbeCurrent = (key: ProbeKey, gen: number): boolean => !disposed && probeGen[key] === gen;

  const refreshRecommended = async (): Promise<void> => {
    if (disposed) return;
    const gen = ++probeGen.recommended;
    callbacks.onProbeState("recommended", "loading");
    try {
      const rows = await deps.presetPreviewRecommended();
      if (!isProbeCurrent("recommended", gen)) return;
      callbacks.onRecommended(rows);
      callbacks.onProbeState("recommended", "ready");
    } catch {
      if (isProbeCurrent("recommended", gen)) {
        callbacks.onProbeState("recommended", "error");
      }
    }
  };

  const refreshSaves = async (): Promise<void> => {
    if (disposed) return;
    const gen = ++probeGen.saves;
    callbacks.onProbeState("saves", "loading");
    const [s, p, sn] = await Promise.allSettled([
      deps.listSaveSlots(),
      deps.listProfiles(),
      deps.listSnapshots(),
    ]);
    if (!isProbeCurrent("saves", gen)) return;
    const partial: SavesPartial<TSlots, TProfiles, TSnaps> = {};
    const errors: Partial<Record<SavesSection, string>> = {};
    let allOk = true;
    const reasonText = (r: unknown): string =>
      r instanceof Error ? r.message : typeof r === "string" ? r : String(r);
    if (s.status === "fulfilled") {
      partial.slots = s.value;
    } else {
      allOk = false;
      errors.slots = reasonText(s.reason);
    }
    if (p.status === "fulfilled") {
      partial.profiles = p.value;
    } else {
      allOk = false;
      errors.profiles = reasonText(p.reason);
    }
    if (sn.status === "fulfilled") {
      partial.snapshots = sn.value;
    } else {
      allOk = false;
      errors.snapshots = reasonText(sn.reason);
    }
    if (!allOk) partial.errors = errors;
    callbacks.onSaves(partial);
    callbacks.onProbeState("saves", allOk ? "ready" : "error");
  };

  const refreshCache = async (): Promise<void> => {
    if (disposed) return;
    const gen = ++probeGen.cache;
    callbacks.onProbeState("cache", "loading");
    try {
      const info = await deps.cacheInfo();
      if (!isProbeCurrent("cache", gen)) return;
      callbacks.onCache(info);
      callbacks.onProbeState("cache", "ready");
    } catch {
      if (isProbeCurrent("cache", gen)) {
        callbacks.onProbeState("cache", "error");
      }
    }
  };

  const refreshSdk = async (): Promise<boolean> => {
    if (disposed) return false;
    const gen = ++probeGen.sdk;
    callbacks.onProbeState("sdk", "loading");
    try {
      const scan = await deps.sdkScan();
      if (!isProbeCurrent("sdk", gen)) return false;
      callbacks.onSdk(scan);
      callbacks.onProbeState("sdk", "ready");
      return true;
    } catch {
      if (isProbeCurrent("sdk", gen)) {
        callbacks.onProbeState("sdk", "error");
      }
      return false;
    }
  };

  const refreshHardware = async (): Promise<void> => {
    if (disposed) return;
    const gen = ++probeGen.hardware;
    callbacks.onProbeState("hardware", "loading");
    try {
      const hw = await deps.hardwareInfo();
      if (!isProbeCurrent("hardware", gen)) return;
      callbacks.onHardware(hw);
      callbacks.onProbeState("hardware", "ready");
    } catch {
      if (isProbeCurrent("hardware", gen)) {
        callbacks.onProbeState("hardware", "error");
      }
    }
  };

  const refreshAssets = async (): Promise<void> => {
    if (disposed) return;
    const gen = ++probeGen.assets;
    callbacks.onProbeState("assets", "loading");
    const [sp, lg] = await Promise.allSettled([
      deps.readSplash("splash"),
      deps.readSplash("logo"),
    ]);
    if (!isProbeCurrent("assets", gen)) return;
    callbacks.onSplash(sp.status === "fulfilled" ? sp.value : null);
    callbacks.onLogo(lg.status === "fulfilled" ? lg.value : null);
    const anyOk = sp.status === "fulfilled" || lg.status === "fulfilled";
    callbacks.onProbeState("assets", anyOk ? "ready" : "error");
  };

  const refreshExtras = (): Promise<void> => {
    if (disposed) return Promise.resolve();
    return Promise.allSettled([
      refreshSaves(),
      refreshCache(),
      refreshSdk(),
      refreshHardware(),
      refreshAssets(),
    ]).then(() => {});
  };

  const refreshBackground = (): Promise<void> => {
    if (disposed) return Promise.resolve();
    const p = Promise.allSettled([refreshRecommended(), refreshExtras()]).then(() => {});
    lastBackgroundPromise = p;
    return p;
  };

  const hydrateShell = async (): Promise<void> => {
    if (disposed) return;
    const myShellGen = ++shellGen;
    const [bootRes, snapRes] = await Promise.allSettled([
      deps.bootstrap(),
      deps.loadAllSettings(),
    ]);
    if (disposed || myShellGen !== shellGen) return;
    if (bootRes.status === "rejected") {
      throw bootRes.reason;
    }
    callbacks.onBootstrap(bootRes.value);
    if (snapRes.status === "fulfilled") {
      callbacks.onSettings(snapRes.value);
    }
    callbacks.onShellUnlocked();
    void refreshBackground();
  };

  const activate = (): void => {
    disposed = false;
  };

  const dispose = (): void => {
    disposed = true;
    shellGen += 1;
    probeGen.hardware += 1;
    probeGen.sdk += 1;
    probeGen.cache += 1;
    probeGen.saves += 1;
    probeGen.recommended += 1;
    probeGen.assets += 1;
  };

  return {
    activate,
    dispose,
    isDisposed: () => disposed,
    hydrateShell,
    refreshBackground,
    refreshExtras,
    refreshRecommended,
    refreshSaves,
    refreshCache,
    refreshSdk,
    refreshHardware,
    refreshAssets,
    waitForBackground: () => lastBackgroundPromise,
  };
}
