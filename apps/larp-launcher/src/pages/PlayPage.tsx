import { useEffect, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import {
  Activity,
  ArrowRight,
  ChevronDown,
  ChevronRight,
  Flame,
  FolderOpen,
  History,
  Play,
  Square,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type ConfiguredPaths, type LaunchMode, type PathValidationKind } from "../ipc-contract";
import { errText, fmtBytes, fmtEpoch, fmtPlaytime } from "../lib/format";
import type { UiKey } from "../lib/i18n";
import { Card, SegmentedControl, StreamBudgetControl } from "../components/ui";
import { WarmProgressCard } from "../components/WarmProgressCard";
import { WarmSpeedSelect, resolveWarmJobs, type WarmSpeedId } from "../components/WarmSpeedSelect";

const LAUNCH_MODES: { id: LaunchMode; labelKey: UiKey }[] = [
  { id: "normal", labelKey: "play.modeNormal" },
  { id: "cardTimes", labelKey: "play.modeCardTimes" },
  { id: "debugDred30s", labelKey: "play.modeDebugDred" },
];

interface PathField {
  key: keyof ConfiguredPaths;
  labelKey: UiKey;
  kind: PathValidationKind;
  pickDir: boolean;
  hintKey: UiKey;
}

const PATH_FIELDS: PathField[] = [
  {
    key: "gameDir",
    labelKey: "play.pathGameDir",
    kind: "gameDir",
    pickDir: true,
    hintKey: "play.pathGameDirHint",
  },
  { key: "larpExe", labelKey: "play.pathLarpExe", kind: "larpExe", pickDir: false, hintKey: "play.pathLarpExeHint" },
  { key: "dataDir", labelKey: "play.pathDataDir", kind: "dataDir", pickDir: true, hintKey: "play.pathDataDirHint" },
  { key: "cacheDir", labelKey: "play.pathCacheDir", kind: "cacheDir", pickDir: true, hintKey: "play.pathCacheDirHint" },
  { key: "presentmonExe", labelKey: "play.pathPresentmonExe", kind: "presentmonExe", pickDir: false, hintKey: "play.pathPresentmonExeHint" },
];

export default function PlayPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [mode, setMode] = useState<LaunchMode>("normal");
  const [warmSpeed, setWarmSpeed] = useState<WarmSpeedId>("auto");
  const [bannerDismissed, setBannerDismissed] = useState(false);
  const pathsReady = Boolean(ctx.resolved?.larpExe && ctx.resolved?.gameDir && ctx.resolved?.gameExe);
  const [pathsOpen, setPathsOpen] = useState<boolean>(!pathsReady);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [logOpen, setLogOpen] = useState(false);
  const [autoScroll, setAutoScroll] = useState(true);
  const logRef = useRef<HTMLDivElement>(null);
  const prevPathsReadyRef = useRef<boolean>(pathsReady);

  useEffect(() => {
    if (prevPathsReadyRef.current !== pathsReady) {
      prevPathsReadyRef.current = pathsReady;
      setPathsOpen(!pathsReady);
    }
  }, [pathsReady]);

  const activeModeOption = LAUNCH_MODES.find((m) => m.id === mode);

  // Local editable copy populated from configured overrides OR active auto-resolved paths.
  const [paths, setPaths] = useState<ConfiguredPaths>({
    gameDir: "",
    larpExe: "",
    dataDir: "",
    cacheDir: "",
    presentmonExe: "",
  });
  const [validations, setValidations] = useState<Partial<Record<PathValidationKind, string>>>({});
  const dirtyPathsRef = useRef<Partial<Record<keyof ConfiguredPaths, boolean>>>({});

  useEffect(() => {
    const p = ctx.state?.paths;
    const r = ctx.resolved;
    const dirty = dirtyPathsRef.current;
    setPaths((prev) => ({
      gameDir: dirty.gameDir ? prev.gameDir : (p?.gameDir ?? r?.gameDir ?? ""),
      larpExe: dirty.larpExe ? prev.larpExe : (p?.larpExe ?? r?.larpExe ?? ""),
      dataDir: dirty.dataDir ? prev.dataDir : (p?.dataDir ?? r?.dataDir ?? ""),
      cacheDir: dirty.cacheDir ? prev.cacheDir : (p?.cacheDir ?? r?.cacheDir ?? ""),
      presentmonExe: dirty.presentmonExe ? prev.presentmonExe : (r?.presentmonExe ?? p?.presentmonExe ?? ""),
    }));
  }, [ctx.state, ctx.resolved]);

  useEffect(() => {
    if (autoScroll && logRef.current) {
      logRef.current.scrollTop = logRef.current.scrollHeight;
    }
  }, [ctx.logs, autoScroll, logOpen]);

  const running = ctx.running;
  const warming = ctx.warming;
  const canWarm = !running && !warming && !ctx.starting && Boolean(ctx.resolved?.larpExe);
  const telemetry = ctx.state?.telemetry;
  const manifest = ctx.resolved?.manifest;
  const title = manifest?.displayName ?? "Battlemage Unified";
  const consoleOverride = ctx.state?.launch.consoleOverride ?? null;
  const menuConsole = (ctx.snap?.menu["console"] ?? "").trim();
  const consoleLabel = consoleOverride ?? (menuConsole || "series-x");
  const consoleIsSeriesS = consoleLabel.toLowerCase().includes("series-s");

  const recommendedDiffers = ctx.recommendedRows.some((r) => r.current !== r.target);
  const lowFps = telemetry?.lastSessionFps != null && telemetry.lastSessionFps < 25;
  const showOptimize = !bannerDismissed && (lowFps || recommendedDiffers);

  const isFieldAuto = (key: keyof ConfiguredPaths): boolean => {
    const configured = ctx.state?.paths[key];
    const resolvedVal = ctx.resolved?.[key];
    const cur = (paths[key] ?? "").trim();
    return (!configured || configured !== resolvedVal) && !!resolvedVal && cur === resolvedVal;
  };

  const validate = async (field: PathField, value: string) => {
    if (!value.trim()) {
      setValidations((v) => ({ ...v, [field.kind]: "" }));
      return;
    }
    try {
      const r = await ipc.validatePathInput(field.kind, value);
      setValidations((v) => ({
        ...v,
        [field.kind]: r.ok ? uiT("play.pathOk") : `✗ ${r.error ?? uiT("play.pathInvalid")}`,
      }));
    } catch (e) {
      setValidations((v) => ({ ...v, [field.kind]: `✗ ${errText(e)}` }));
    }
  };

  const pick = async (field: PathField) => {
    try {
      const picked = field.pickDir
        ? await open({ directory: true, multiple: false })
        : await open({
            multiple: false,
            filters: [{ name: uiT("play.dialogExecutable"), extensions: ["exe"] }],
          });
      if (!picked || Array.isArray(picked)) return;
      dirtyPathsRef.current[field.key] = true;
      setPaths((p) => ({ ...p, [field.key]: picked }));
      void validate(field, picked);
    } catch (e) {
      ctx.notify(uiT("play.folderPickerFailed", { error: errText(e) }));
    }
  };

  const savePaths = async () => {
    const normalizeForSave = (key: keyof ConfiguredPaths): string | null => {
      const trimmed = (paths[key] ?? "").trim();
      if (!trimmed) return null;
      // Keep auto-detection active if the field was never manually overridden (or stale override was replaced) and matches resolved.
      if (
        (!ctx.state?.paths[key] || ctx.state.paths[key] !== ctx.resolved?.[key]) &&
        ctx.resolved?.[key] &&
        trimmed === ctx.resolved[key]
      ) {
        return null;
      }
      return trimmed;
    };
    const clean: ConfiguredPaths = {
      gameDir: normalizeForSave("gameDir"),
      larpExe: normalizeForSave("larpExe"),
      dataDir: normalizeForSave("dataDir"),
      cacheDir: normalizeForSave("cacheDir"),
      presentmonExe: normalizeForSave("presentmonExe"),
    };
    try {
      await ctx.savePathsNow(clean);
      dirtyPathsRef.current = {};
      ctx.notify(uiT("play.pathsSaved"));
    } catch (e) {
      ctx.notify(uiT("play.savePathsFailed", { error: errText(e) }));
    }
  };

  const launchPrefsRef = useRef(ctx.state?.launch);
  useEffect(() => {
    if (ctx.state?.launch) {
      launchPrefsRef.current = ctx.state.launch;
    }
  }, [ctx.state?.launch]);

  const setLaunch = async (patch: Partial<NonNullable<typeof ctx.state>["launch"]>) => {
    const current = launchPrefsRef.current ?? ctx.state?.launch;
    if (!current) return;
    const next = { ...current, ...patch };
    launchPrefsRef.current = next;
    try {
      await ipc.saveLaunchPrefs(next);
      await ctx.refreshBootstrap();
    } catch (e) {
      launchPrefsRef.current = ctx.state?.launch;
      ctx.notify(uiT("play.launchOptionFailed", { error: errText(e) }));
    }
  };

  const measure = async () => {
    try {
      const r = await ipc.startPresentmonCapture();
      ctx.notify(uiT("play.presentmonStarted", { pid: r.pid, csv: r.outputCsv }));
    } catch (e) {
      ctx.notify(uiT("play.presentmonFailed", { error: errText(e) }));
    }
  };

  const latestSlot = ctx.slots[0] ?? null;
  const latestSnapshot = ctx.snapshots[0] ?? null;
  const totalSnapshotBytes = ctx.snapshots.reduce((acc, s) => acc + (s.totalBytes || 0), 0);

  return (
    <div className="flex flex-col gap-4">
      {/* Hero banner */}
      <section
        className="l-card relative overflow-hidden"
        style={{
          background:
            "linear-gradient(125deg, var(--hero-1) 0%, var(--hero-2) 52%, var(--hero-3) 100%)",
          borderColor: "var(--border-strong)",
        }}
      >
        {ctx.splash && (
          <img
            src={ctx.splash}
            alt=""
            className="absolute inset-0 w-full h-full object-cover"
          />
        )}
        {/* Dark readability scrim */}
        <div
          className="absolute inset-0"
          style={{
            background:
              "linear-gradient(95deg, rgba(5,8,14,0.92) 0%, rgba(5,8,14,0.70) 52%, rgba(5,8,14,0.28) 100%)",
          }}
        />
        {/* GPU-accent ambient vignette */}
        <div
          className="absolute inset-0 pointer-events-none"
          style={{
            background:
              "radial-gradient(ellipse 70% 95% at 88% 18%, var(--hero-glow) 0%, transparent 66%), radial-gradient(ellipse 45% 65% at 12% 100%, var(--hero-glow) 0%, transparent 72%)",
          }}
        />
        <div className="relative p-5 flex flex-col gap-3.5">
          <div className="flex items-center gap-3 flex-wrap">
            <span
              className="l-badge"
              style={{ color: "var(--accent-2)", borderColor: "var(--accent)", background: "rgba(5,8,14,0.58)" }}
            >
              <span className="l-dot l-dot-ok" /> {uiT("play.shadersReady")}
              {ctx.cacheInfo && ctx.cacheInfo.totalBytes > 0 ? (
                <span className="tnum">{uiT("play.cacheSize", { size: fmtBytes(ctx.cacheInfo.totalBytes) })}</span>
              ) : ctx.extrasStatus.cache === "loading" && !ctx.cacheInfo ? (
                <span className="tnum opacity-75">{uiT("play.checkingCache")}</span>
              ) : null}
            </span>
            {running && (
              <span className="l-badge tnum" style={{ color: "#fff", background: "var(--danger)", borderColor: "var(--danger)" }}>
                {ctx.gameStatus.pid
                  ? uiT("play.runningBadgePid", { pid: ctx.gameStatus.pid })
                  : uiT("play.runningBadge")}
              </span>
            )}
          </div>

          <div className="flex items-center gap-4">
            {ctx.logo && (
              <div
                className="w-16 h-16 rounded-xl flex items-center justify-center flex-none overflow-hidden shadow-lg"
                style={{
                  background: "rgba(6, 10, 18, 0.55)",
                  border: "1px solid rgba(255, 255, 255, 0.16)",
                  backdropFilter: "blur(6px)",
                }}
              >
                <img src={ctx.logo} alt={uiT("play.logoAlt", { title })} className="w-full h-full object-contain p-1" />
              </div>
            )}
            <div className="min-w-0">
              <h1 className="text-3xl font-black tracking-tight text-white drop-shadow leading-tight">
                {title}
              </h1>
              <p className="text-sm text-slate-200 tnum break-all mt-0.5">
                {ctx.resolved?.gameExe ?? ctx.resolved?.gameDir ?? uiT("play.gameFolderUnconfigured")}
              </p>
              {manifest?.publisher && (
                <p className="text-xs text-slate-300 mt-0.5">{manifest.publisher}</p>
              )}
            </div>
          </div>

          <div className="flex items-center gap-2 flex-wrap">
            <button
              type="button"
              className="l-btn !text-base !px-8 !py-2.5 font-black shadow-md"
              disabled={(!running && warming) || ctx.starting}
              style={
                running
                  ? { background: "var(--danger)", borderColor: "var(--danger)", color: "#fff" }
                  : {
                      background:
                        "linear-gradient(100deg, var(--play-grad-a), var(--play-grad-b) 55%, var(--play-grad-c))",
                      borderColor: "transparent",
                      color: "var(--play-btn-text)",
                    }
              }
              onClick={() => void (running ? ctx.stopGame() : ctx.startGame(mode))}
            >
              {running ? <Square size={18} /> : <Play size={18} />}
              {running ? uiT("play.stopBtn") : uiT("play.playBtn", { profile: consoleIsSeriesS ? "Series S" : "Series X" })}
            </button>
            {mode !== "normal" && activeModeOption && (
              <span
                className="l-badge text-xs"
                title={mode === "cardTimes" ? uiT("play.cardTimesOverheadWarn") : undefined}
                style={{ color: "var(--warn)", borderColor: "var(--warn)", background: "rgba(5,8,14,0.58)" }}
              >
                {uiT(activeModeOption.labelKey)}
              </span>
            )}
            <button
              type="button"
              className="l-btn"
              disabled={!canWarm}
              title={
                !ctx.resolved?.larpExe
                  ? uiT("warm.tipConfigureExe")
                  : warming
                    ? uiT("warm.tipInProgress")
                    : uiT("warm.tipAction")
              }
              onClick={() => void ctx.startWarm(undefined, resolveWarmJobs(warmSpeed, ctx.hardware))}
            >
              <Flame size={15} /> {uiT("warm.btnLabel")}
            </button>
          </div>
          <p className="text-xs text-slate-300">
            {running
              ? uiT("play.hintRunning")
              : warming
                ? uiT("play.hintWarming")
                : uiT("play.hintIdle")}
          </p>
        </div>
      </section>

      {/* Live Shader Pre-compilation Progress Card */}
      <WarmProgressCard />

      {/* Smart optimization banner */}
      {showOptimize && (
        <div
          className="l-card px-4 py-3 flex items-center gap-3 flex-wrap"
          style={{ background: "var(--bg-card)", borderColor: "var(--warn)" }}
          role="alert"
        >
          <Zap size={18} style={{ color: "var(--warn)" }} className="flex-none" />
          <p className="flex-1 min-w-[220px] text-sm">
            <strong style={{ color: "var(--warn)" }}>{uiT("play.perfCheckHeading")}</strong>{" "}
            {lowFps
              ? uiT("play.perfCheckLowFps", { fps: telemetry?.lastSessionFps?.toFixed(0) ?? "0" })
              : uiT("play.perfCheckDiffers")}{" "}
            {uiT("play.perfCheckReview")}
          </p>
          <button
            type="button"
            className="l-btn l-btn-primary"
            disabled={ctx.disabled}
            onClick={() => void ctx.openPreset("recommended")}
          >
            {uiT("play.optimizeBtn")}
          </button>
          <button
            type="button"
            className="l-btn l-btn-ghost !px-2"
            aria-label={uiT("play.dismissOptimizeAria")}
            onClick={() => setBannerDismissed(true)}
          >
            <X size={16} />
          </button>
        </div>
      )}

      {/* Compact 1-card Saves & Backups summary */}
      <Card
        title={
          <span className="flex items-center gap-2">
            <History size={16} /> {uiT("play.savesCardTitle")}
          </span>
        }
        subtitle={uiT("play.savesCardSub")}
        right={
          <button
            type="button"
            className="l-btn l-btn-primary !min-h-[30px]"
            onClick={() => ctx.setPage("saves")}
          >
            {uiT("play.openSavesBtn")} <ArrowRight size={14} />
          </button>
        }
      >
        <div className="grid grid-cols-3 gap-3">
          <div className="l-card-2 p-3">
            <div className="text-[11px] uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>
              {uiT("play.activeProfile")}
            </div>
            <div className="font-bold text-sm mt-1 truncate">
              {ctx.state?.activeProfile ?? "default"}
            </div>
            <div className="text-xs tnum mt-0.5" style={{ color: "var(--text-muted)" }}>
              {ctx.extrasStatus.saves === "loading" && ctx.profiles.length === 0
                ? uiT("play.scanningProfiles")
                : (ctx.profiles.length || 1) === 1
                  ? uiT("play.profileCountOne")
                  : uiT("play.profileCount", { count: ctx.profiles.length || 1 })}
            </div>
          </div>
          <div className="l-card-2 p-3">
            <div className="text-[11px] uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>
              {uiT("play.saveSlots")}
            </div>
            {ctx.extrasStatus.saves === "loading" && ctx.slots.length === 0 ? (
              <>
                <span className="l-skeleton h-4 w-10 mt-1.5" aria-hidden="true" />
                <div className="text-xs truncate mt-1" style={{ color: "var(--text-muted)" }}>
                  {uiT("play.scanningSaves")}
                </div>
              </>
            ) : (
              <>
                <div className="font-bold text-sm tnum mt-1">{ctx.slots.length}</div>
                <div className="text-xs truncate mt-0.5" style={{ color: "var(--text-muted)" }} title={latestSlot?.displayName ?? ""}>
                  {latestSlot ? fmtEpoch(latestSlot.modifiedEpoch, ctx.resolvedLocale) : uiT("play.noSavesFound")}
                </div>
              </>
            )}
          </div>
          <div className="l-card-2 p-3">
            <div className="text-[11px] uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>
              {uiT("play.snapshots")}
            </div>
            {ctx.extrasStatus.saves === "loading" && ctx.snapshots.length === 0 ? (
              <>
                <span className="l-skeleton h-4 w-16 mt-1.5" aria-hidden="true" />
                <div className="text-xs truncate mt-1" style={{ color: "var(--text-muted)" }}>
                  {uiT("play.scanningBackups")}
                </div>
              </>
            ) : (
              <>
                <div className="font-bold text-sm tnum mt-1">
                  {ctx.snapshots.length}
                  {totalSnapshotBytes > 0 ? ` · ${fmtBytes(totalSnapshotBytes)}` : ""}
                </div>
                <div className="text-xs tnum truncate mt-0.5" style={{ color: "var(--text-muted)" }}>
                  {latestSnapshot ? fmtEpoch(latestSnapshot.createdEpoch, ctx.resolvedLocale) : uiT("play.noBackupsYet")}
                </div>
              </>
            )}
          </div>
        </div>
      </Card>

      {/* A. Folders & Paths (auto-collapsed when ready, auto-expanded when setup needed) */}
      <section className="l-card">
        <button
          type="button"
          className="w-full flex items-center justify-between gap-3 px-4 py-3 text-left"
          onClick={() => setPathsOpen((o) => !o)}
          aria-expanded={pathsOpen}
        >
          <span className="flex items-center gap-2 font-bold text-sm min-w-0">
            {pathsOpen ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
            <span>{uiT("play.pathsTitle")}</span>
            <span className="flex items-center gap-1.5 font-normal text-xs truncate" style={{ color: "var(--text-muted)" }}>
              <span className={`l-dot ${pathsReady ? "l-dot-ok" : "l-dot-warn"}`} />
              {uiT(pathsReady ? "play.pathsReadySummary" : "play.pathsIncompleteSummary")}
            </span>
          </span>
        </button>
        {pathsOpen && (
          <div className="px-4 pb-4 pt-1 flex flex-col gap-3 border-t" style={{ borderColor: "var(--border)" }}>
            <div className="flex items-center justify-between gap-3 flex-wrap pt-2">
              <p className="text-xs" style={{ color: "var(--text-muted)" }}>
                {uiT("play.pathsSub")}
              </p>
              <button type="button" className="l-btn l-btn-primary" onClick={() => void savePaths()}>
                {uiT("play.savePathsBtn")}
              </button>
            </div>
            <div className="flex flex-col gap-2.5">
              {PATH_FIELDS.map((f) => {
                const isAuto = isFieldAuto(f.key);
                const fieldLabel = uiT(f.labelKey);
                return (
                  <div key={f.key}>
                    <label className="text-xs font-semibold flex items-center gap-1.5 flex-wrap mb-1" htmlFor={`path-${f.key}`}>
                      <span>{fieldLabel}</span>
                      {isAuto && (
                        <span
                          className="l-badge !py-0 !px-1.5 text-[10px]"
                          style={{ color: "var(--accent-2)", borderColor: "var(--border-strong)", background: "var(--accent-soft)" }}
                          title={uiT("play.pathAutoTip")}
                        >
                          {uiT("common.auto")}
                        </span>
                      )}
                      <span className="font-normal" style={{ color: "var(--text-faint)" }}>
                        {uiT(f.hintKey)}
                      </span>
                    </label>
                    <div className="flex gap-2">
                      <input
                        id={`path-${f.key}`}
                        className="l-input flex-1 min-w-0 tnum"
                        value={paths[f.key] ?? ""}
                        placeholder={ctx.resolved?.[f.key] ?? (f.key === "presentmonExe" ? uiT("play.pathPresentmonPlaceholder") : uiT("play.pathNotDetected"))}
                        onChange={(e) => {
                          dirtyPathsRef.current[f.key] = true;
                          setPaths((p) => ({ ...p, [f.key]: e.target.value }));
                        }}
                        onBlur={(e) => void validate(f, e.target.value)}
                      />
                      <button
                        type="button"
                        className="l-btn flex-none"
                        onClick={() => void pick(f)}
                        aria-label={uiT("play.browseAria", { label: fieldLabel })}
                      >
                        <FolderOpen size={15} />
                      </button>
                    </div>
                    {validations[f.kind] ? (
                      <p
                        className="text-xs mt-1"
                        style={{ color: validations[f.kind]?.startsWith("✓") ? "var(--ok)" : "var(--danger)" }}
                      >
                        {validations[f.kind]}
                      </p>
                    ) : f.key === "gameDir" && ctx.resolved?.gameDir && !ctx.resolved?.gameExe && !dirtyPathsRef.current.gameDir ? (
                      <p className="text-xs mt-1" style={{ color: "var(--danger)" }}>
                        ✗ {uiT("play.gameExeMissingHint")}
                      </p>
                    ) : null}
                    {f.key === "gameDir" && ctx.resolved?.gameExe && (
                      <p className="text-xs mt-1 tnum break-all" style={{ color: "var(--text-muted)" }}>
                        {uiT("play.executableLabel", { path: ctx.resolved.gameExe })}
                      </p>
                    )}
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </section>

      {/* B. Launch Options & Stats (collapsed by default) */}
      <section className="l-card">
        <button
          type="button"
          className="w-full flex items-center justify-between gap-3 px-4 py-3 text-left"
          onClick={() => setAdvancedOpen((o) => !o)}
          aria-expanded={advancedOpen}
        >
          <span className="flex items-center gap-2 font-bold text-sm min-w-0">
            {advancedOpen ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
            <span>{uiT("play.advancedTitle")}</span>
            <span className="font-normal text-xs truncate tnum" style={{ color: "var(--text-muted)" }}>
              {consoleIsSeriesS ? "Series S" : "Series X"}
              {mode !== "normal" && activeModeOption ? ` · ${uiT(activeModeOption.labelKey)}` : ""}
              {` · ${uiT("play.statLaunches", { count: telemetry?.launches ?? 0 })}`}
            </span>
          </span>
        </button>
        {advancedOpen && (
          <div className="px-4 pb-4 pt-3 flex flex-col gap-4 border-t" style={{ borderColor: "var(--border)" }}>
            <div className="flex items-center gap-3 flex-wrap">
              <div className="flex items-center gap-2">
                <span className="text-xs font-medium" style={{ color: "var(--text-muted)" }}>
                  {uiT("play.launchModeLabel")}
                </span>
                <select
                  className="l-select"
                  value={mode}
                  disabled={running || warming || ctx.starting}
                  aria-label={uiT("play.launchModeAria")}
                  onChange={(e) => setMode(e.target.value as LaunchMode)}
                >
                  {LAUNCH_MODES.map((m) => (
                    <option key={m.id} value={m.id}>
                      {uiT(m.labelKey)}
                    </option>
                  ))}
                </select>
              </div>
              <div className="flex items-center gap-2">
                <span className="text-xs font-medium" style={{ color: "var(--text-muted)" }}>
                  {uiT("play.warmSpeedLabel")}
                </span>
                <WarmSpeedSelect
                  value={warmSpeed}
                  onChange={setWarmSpeed}
                  disabled={!canWarm}
                  hardware={ctx.hardware}
                />
              </div>
              <button type="button" className="l-btn" onClick={() => void measure()}>
                <Activity size={15} /> {uiT("play.measureBtn")}
              </button>
            </div>
            {mode === "cardTimes" && (
              <div
                className="text-xs px-2.5 py-1.5 rounded border"
                style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
              >
                {uiT("play.cardTimesOverheadWarn")}
              </div>
            )}

            <div className="flex flex-col gap-3">
              <div className="flex items-start justify-between gap-3 text-sm">
                <div className="min-w-0">
                  <span className="font-medium block">{uiT("play.consoleLabel")}</span>
                  <span className="text-xs block" style={{ color: "var(--text-faint)" }}>
                    {consoleOverride
                      ? uiT("play.consoleCliOverride", { value: consoleOverride })
                      : menuConsole
                        ? uiT("play.consoleMenuDefault", { value: menuConsole })
                        : uiT("play.consoleEngineDefault")}
                  </span>
                </div>
                <SegmentedControl
                  options={[
                    { value: "", label: uiT("common.auto") },
                    { value: "series-x", label: "Series X" },
                    { value: "series-s", label: "Series S" },
                  ]}
                  value={consoleOverride ?? ""}
                  disabled={ctx.disabled}
                  ariaLabel={uiT("play.consoleAria")}
                  onChange={(c) => void setLaunch({ consoleOverride: c === "" ? null : c })}
                />
              </div>
              <p
                className="l-card-2 px-3 py-2 text-xs leading-snug"
                style={{ color: "var(--text-muted)" }}
              >
                {uiT("play.consoleGuide")}
              </p>
              <div className="flex items-start justify-between gap-3 text-sm">
                <div className="min-w-0">
                  <span className="font-medium flex items-center gap-2 flex-wrap">
                    {uiT("play.streamBudgetLabel")}
                    {ctx.state?.launch.streamBudgetOverride != null && (
                      <span
                        className="l-badge !py-0 !px-1.5 text-[10px]"
                        style={{ color: "var(--warn)", borderColor: "var(--warn)" }}
                      >
                        {uiT("play.streamBudgetOverrideBadge")}
                      </span>
                    )}
                  </span>
                  <span className="text-xs block" style={{ color: "var(--text-faint)" }}>
                    {ctx.state?.launch.streamBudgetOverride != null
                      ? uiT("play.streamBudgetCli", { value: ctx.state.launch.streamBudgetOverride })
                      : ctx.snap?.menu["stream_budget"]
                        ? uiT("play.streamBudgetMenu", { value: ctx.snap.menu["stream_budget"] })
                        : uiT("play.streamBudgetEngine")}
                  </span>
                </div>
                <StreamBudgetControl
                  value={
                    ctx.state?.launch.streamBudgetOverride == null
                      ? ""
                      : String(ctx.state.launch.streamBudgetOverride)
                  }
                  disabled={ctx.disabled}
                  ariaLabel={uiT("play.streamBudgetAria")}
                  onCommit={(next) =>
                    void setLaunch({
                      streamBudgetOverride: next === "" ? null : Number(next),
                    })
                  }
                  onError={(msg) => ctx.notify(msg)}
                />
              </div>
              {ctx.state?.launch.streamBudgetOverride != null && (() => {
                const ov = ctx.state.launch.streamBudgetOverride;
                const isLowDiscrete =
                  !!ctx.hardware &&
                  !ctx.hardware.isUma &&
                  ctx.hardware.vramMb >= 10240 &&
                  ov <= 34 * 100;
                const menuVal = (ctx.snap?.menu["stream_budget"] ?? "").trim();
                const differsFromMenu = menuVal !== "" && menuVal !== String(ov);
                return (
                  <div
                    className="l-card-2 px-3 py-2 text-xs leading-snug flex items-center justify-between gap-3 flex-wrap"
                    style={{
                      borderColor: isLowDiscrete ? "var(--danger)" : "var(--warn)",
                      color: "var(--text-muted)",
                    }}
                    role="alert"
                  >
                    <span className="flex-1 min-w-[200px]">
                      {isLowDiscrete ? (
                        <strong style={{ color: "var(--danger)" }}>
                          {uiT("play.streamBudgetLowDiscreteWarn", { value: ov })}
                        </strong>
                      ) : (
                        <>
                          {uiT("play.streamBudgetOverrideNote", { value: ov })}
                          {differsFromMenu && ` ${uiT("play.streamBudgetDiffersNote", { menuValue: menuVal })}`}
                        </>
                      )}
                    </span>
                    <button
                      type="button"
                      className="l-btn !min-h-[26px] !py-1 flex-none"
                      disabled={ctx.disabled}
                      onClick={() => void setLaunch({ streamBudgetOverride: null })}
                    >
                      {uiT("play.resetToAutoBtn")}
                    </button>
                  </div>
                );
              })()}
              <div className="flex items-center justify-between gap-3 text-sm">
                <div className="min-w-0">
                  <span className="font-medium block">{uiT("play.skipIntroLabel")}</span>
                  <span className="text-xs block" style={{ color: "var(--text-faint)" }}>
                    {uiT("play.skipIntroSub")}
                  </span>
                </div>
                <SegmentedControl
                  options={[
                    { value: "0", label: uiT("common.off") },
                    { value: "1", label: uiT("common.on") },
                  ]}
                  value={ctx.state?.launch.skipToIis ? "1" : "0"}
                  disabled={ctx.disabled}
                  ariaLabel={uiT("play.skipIntroLabel")}
                  onChange={(v) => void setLaunch({ skipToIis: v === "1" })}
                />
              </div>
            </div>

            {/* Session telemetry stat tiles */}
            <div className="grid grid-cols-2 xl:grid-cols-4 gap-3">
              <div className="l-card-2 p-3">
                <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("play.statPlayTime")}</div>
                <div className="text-xl font-bold tnum mt-1">{fmtPlaytime(telemetry?.totalPlaySecs ?? 0)}</div>
                <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>{uiT("play.statLaunches", { count: telemetry?.launches ?? 0 })}</div>
              </div>
              <div className="l-card-2 p-3">
                <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("play.statLastPlayed")}</div>
                <div className="text-[15px] font-bold tnum mt-1">{fmtEpoch(telemetry?.lastPlayedEpoch, ctx.resolvedLocale)}</div>
                <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>
                  {telemetry?.lastSessionFps != null
                    ? uiT("play.statLastSessionFps", { fps: telemetry.lastSessionFps.toFixed(0) })
                    : uiT("play.statNoFps")}
                </div>
              </div>
              <div className="l-card-2 p-3">
                <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("play.statConsoleProfile")}</div>
                <div className="text-xl font-bold mt-1">{consoleIsSeriesS ? "Series S" : "Series X"}</div>
                <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>{consoleLabel}</div>
              </div>
              <div className="l-card-2 p-3">
                <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("play.statCacheShaders")}</div>
                {!ctx.cacheInfo && ctx.extrasStatus.cache === "loading" ? (
                  <>
                    <span className="l-skeleton h-6 w-24 mt-1.5" aria-hidden="true" />
                    <div className="text-xs mt-1" style={{ color: "var(--text-muted)" }}>
                      {uiT("play.scanningCache")}
                    </div>
                  </>
                ) : (
                  <>
                    <div className="text-xl font-bold tnum mt-1">
                      {ctx.cacheInfo ? fmtBytes(ctx.cacheInfo.totalBytes) : "—"}
                    </div>
                    <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>
                      {ctx.cacheInfo?.pipelineCache?.exists
                        ? uiT("play.pipelineSummary", {
                            size: fmtBytes(ctx.cacheInfo.pipelineCache.totalBytes),
                            count: ctx.cacheInfo.pipelineCache.fileCount,
                          })
                        : uiT("play.noPipelineCache")}
                    </div>
                  </>
                )}
              </div>
            </div>
          </div>
        )}
      </section>

      {/* C. Live log drawer */}
      <section className="l-card">
        <div className="flex items-center justify-between gap-3 px-4 py-3">
          <button
            type="button"
            className="flex items-center gap-2 font-bold text-sm text-left"
            onClick={() => setLogOpen((o) => !o)}
            aria-expanded={logOpen}
          >
            {logOpen ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
            {uiT("play.liveLog")}
            <span className="tnum font-normal text-xs" style={{ color: "var(--text-muted)" }}>
              {uiT("play.logLines", { count: ctx.logs.length })}
            </span>
          </button>
          {logOpen && (
            <div className="flex items-center gap-3">
              <label className="flex items-center gap-1.5 text-xs font-normal cursor-pointer">
                <input
                  type="checkbox"
                  checked={autoScroll}
                  onChange={(e) => setAutoScroll(e.target.checked)}
                />
                {uiT("play.autoScroll")}
              </label>
              <button
                type="button"
                className="l-btn !min-h-[26px] !py-1"
                onClick={() => ctx.clearLogs()}
              >
                <Trash2 size={13} /> {uiT("common.clear")}
              </button>
            </div>
          )}
        </div>
        {logOpen && (
          <div
            ref={logRef}
            className="px-4 pb-3 h-56 overflow-y-auto tnum text-xs leading-relaxed whitespace-pre-wrap break-all"
            style={{ color: "var(--text-muted)" }}
          >
            {ctx.logs.length ? ctx.logs.join("\n") : uiT("play.noLogLines")}
          </div>
        )}
      </section>
    </div>
  );
}
