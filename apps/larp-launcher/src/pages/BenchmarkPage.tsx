import { useEffect, useMemo, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  Camera,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  ClipboardCopy,
  Download,
  FolderOpen,
  Info,
  Play,
  RefreshCw,
  Route,
  ShieldCheck,
  Square,
} from "lucide-react";
import { useLauncher } from "../context";
import {
  ipc,
  type BenchRouteInfo,
  type BenchZoneDto,
  type VirageMode,
  type ViragePackageStatus,
  type VirageRunStatus,
  type VirageSessionSummary,
} from "../ipc-contract";
import {
  assignBenchRunNumbers,
  compareReportZones,
  computeEnvParity,
  computeKpiDeltas,
  fmtSigned,
  formatBenchRunLabel,
  formatDiscordMarkdown,
} from "../lib/bench";
import { errText } from "../lib/format";

function shortReportLabel(
  r: { commitSha: string; timestampUtc: string; routeName: string; total: { avgFps: number } | null },
  runNumber?: number,
) {
  return formatBenchRunLabel(r, runNumber);
}

export default function BenchmarkPage() {
  const ctx = useLauncher();
  const [benchTab, setBenchTab] = useState<"builtin" | "virage">("builtin");
  const [route, setRoute] = useState<BenchRouteInfo | null>(null);
  const [shotsEnabled, setShotsEnabled] = useState(false); // Strictly OFF by default!
  const [runAId, setRunAId] = useState<string>("");
  const [runBId, setRunBId] = useState<string>("");
  const [expandedZoneKey, setExpandedZoneKey] = useState<string | null>(null);
  const [shotPreviews, setShotPreviews] = useState<Record<string, string>>({});
  const [shotErrors, setShotErrors] = useState<Record<string, string>>({});
  const [starting, setStarting] = useState(false);

  useEffect(() => {
    void ipc.discoverBenchRoute().then((r) => {
      if (r) setRoute(r);
    }).catch(() => {});
    void ctx.refreshBenchReports();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (ctx.benchReports.length === 0) return;
    if (!runAId || !ctx.benchReports.some((r) => r.id === runAId)) {
      setRunAId(ctx.benchReports[0].id);
    }
    if (!runBId && ctx.benchReports.length > 1) {
      setRunBId(ctx.benchReports[1].id);
    }
  }, [ctx.benchReports, runAId, runBId]);

  const runNumbers = useMemo(
    () => assignBenchRunNumbers(ctx.benchReports),
    [ctx.benchReports],
  );

  const runA = useMemo(
    () => ctx.benchReports.find((r) => r.id === runAId) ?? ctx.benchReports[0] ?? null,
    [ctx.benchReports, runAId],
  );
  const runB = useMemo(
    () => (runBId ? ctx.benchReports.find((r) => r.id === runBId) ?? null : null),
    [ctx.benchReports, runBId],
  );
  const runANum = runA ? runNumbers.get(runA.id) : undefined;
  const runBNum = runB ? runNumbers.get(runB.id) : undefined;

  const parity = useMemo(() => computeEnvParity(runA, runB), [runA, runB]);
  const kpi = useMemo(() => computeKpiDeltas(runA, runB), [runA, runB]);
  const zoneRows = useMemo(() => compareReportZones(runA, runB), [runA, runB]);

  const browseRoute = async () => {
    try {
      const picked = await openDialog({
        multiple: false,
        filters: [{ name: "Benchmark Route JSON", extensions: ["json"] }],
      });
      if (!picked || Array.isArray(picked)) return;
      const info = await ipc.validateBenchRoute(picked);
      setRoute(info);
      ctx.notify(`Loaded route '${info.name}' (${info.zoneCount} zones).`);
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const runBenchmark = async () => {
    if (!route) {
      ctx.notify("Select a benchmark route JSON first.");
      return;
    }
    setStarting(true);
    try {
      await ipc.startBenchmark(route.path, shotsEnabled);
      ctx.notify(`Started benchmark '${route.name}'${shotsEnabled ? " (screenshots enabled)" : ""}.`);
    } catch (e) {
      ctx.notify(`Benchmark launch failed: ${errText(e)}`);
    } finally {
      setStarting(false);
    }
  };

  const cancelBenchmark = async () => {
    try {
      await ipc.stopBenchmark();
      ctx.notify("Stopping benchmark run…");
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const copyMarkdown = async () => {
    if (!runA) return;
    try {
      await navigator.clipboard.writeText(formatDiscordMarkdown(runA, runB, runNumbers));
      ctx.notify("Copied Discord Markdown comparison table.");
    } catch {
      ctx.notify("Clipboard unavailable.");
    }
  };

  const loadZoneShot = async (zone: BenchZoneDto) => {
    if (!runA?.shotsDir || !zone.shotFile) return;
    const key = `${runA.id}:${zone.shotFile}`;
    if (shotPreviews[key]) return;
    try {
      const uri = await ipc.readBenchScreenshot(runA.shotsDir, zone.shotFile);
      setShotPreviews((prev) => ({ ...prev, [key]: uri }));
    } catch (e) {
      setShotErrors((prev) => ({ ...prev, [key]: errText(e) }));
    }
  };

  const toggleZone = (key: string, zone: BenchZoneDto) => {
    const next = expandedZoneKey === key ? null : key;
    setExpandedZoneKey(next);
    if (next && zone.shotFile) {
      void loadZoneShot(zone);
    }
  };

  const maxFpsForBars = useMemo(() => {
    let m = 60;
    for (const r of zoneRows) {
      m = Math.max(m, r.a.avgFps, r.b?.avgFps ?? 0);
    }
    return m * 1.08;
  }, [zoneRows]);

  const activeRun = ctx.benching && ctx.benchProgress;

  return (
    <div className="flex flex-col gap-4 max-w-[1360px]">
      {/* Header Row */}
      <div className="flex items-center justify-between gap-3 flex-wrap">
        <div className="flex items-center gap-3 flex-wrap min-w-0">
          <h1 className="text-[22px] font-bold tracking-tight">Benchmark</h1>

          <div
            className="inline-flex items-center p-0.5 rounded-lg"
            role="tablist"
            aria-label="Benchmark runner mode"
            style={{
              background: "var(--bg-low)",
              border: "var(--border-width) solid var(--border-default)",
            }}
          >
            <button
              type="button"
              role="tab"
              aria-selected={benchTab === "builtin"}
              className="px-3 h-7 rounded-md text-[12px] font-medium transition-colors"
              style={
                benchTab === "builtin"
                  ? {
                      background: "var(--accent-soft)",
                      color: "var(--text-primary)",
                      border: "1px solid var(--accent-line)",
                    }
                  : { color: "var(--text-muted)", border: "1px solid transparent" }
              }
              onClick={() => setBenchTab("builtin")}
            >
              Built-In (virage-reference.json)
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={benchTab === "virage"}
              className="px-3 h-7 rounded-md text-[12px] font-medium transition-colors"
              style={
                benchTab === "virage"
                  ? {
                      background: "var(--accent-soft)",
                      color: "var(--text-primary)",
                      border: "1px solid var(--accent-line)",
                    }
                  : { color: "var(--text-muted)", border: "1px solid transparent" }
              }
              onClick={() => setBenchTab("virage")}
            >
              PortWatch (VIrage v1.1.2)
            </button>
          </div>

          {benchTab === "builtin" && (
            <button
              type="button"
              onClick={() => void browseRoute()}
              className="l-btn !min-h-[32px] mono-sm text-[11.5px]"
              title={route?.path ?? "Browse for virage-reference.json or custom route"}
            >
              <Route size={14} style={{ color: "var(--accent-2)" }} />
              <span className="truncate max-w-[260px]">
                {route ? `${route.name}.json · ${route.zoneCount} zones` : "Select route JSON…"}
              </span>
              <FolderOpen size={12} style={{ color: "var(--text-faint)" }} />
            </button>
          )}
        </div>

        {benchTab === "builtin" && (
          <div className="flex items-center gap-2.5 flex-wrap">
            {/* Opt-in Zone Screenshots Toggle (OFF by default) */}
            <label
              className="inline-flex items-center gap-2 px-3 h-8 rounded-md text-[12px] cursor-pointer select-none"
              style={{
                background: "var(--bg-low)",
                border: "var(--border-width) solid var(--border-default)",
                color: "var(--text-muted)",
              }}
              title="Sets LARP_BENCH_SHOTS=1 to capture one PNG per zone into logs/bench-shots/. OFF by default for clean FPS."
            >
              <input
                type="checkbox"
                checked={shotsEnabled}
                disabled={ctx.benching}
                onChange={(e) => setShotsEnabled(e.target.checked)}
              />
              <Camera size={13} />
              <span>Zone screenshots</span>
            </label>

            {ctx.benching ? (
              <button
                type="button"
                className="l-btn l-btn-danger h-9 px-4"
                onClick={() => void cancelBenchmark()}
              >
                <Square size={13} fill="currentColor" /> Cancel Run
              </button>
            ) : (
              <button
                type="button"
                className="l-btn l-btn-primary h-9 px-4"
                disabled={!route || !ctx.resolved?.larpExe || ctx.running || ctx.warming || ctx.viraging || starting}
                title="Runs larp.exe with LARP_BENCH_ROUTE and automatically unsets LARP_CARD_TIMES"
                onClick={() => void runBenchmark()}
              >
                <Play size={14} fill="currentColor" /> {starting ? "Starting…" : "Run Benchmark"}
              </button>
            )}
          </div>
        )}
      </div>

      {benchTab === "virage" ? (
        <PortWatchViragePanel />
      ) : (
        <>

      {/* Hygiene Banner <-> Live Active Run Progress Strip */}
      {activeRun ? (
        <div
          className="rounded-lg px-4 py-2.5 flex items-center justify-between gap-4 flex-wrap"
          style={{
            background: "var(--accent-soft)",
            border: "1px solid var(--accent-line)",
          }}
          role="status"
          aria-live="polite"
        >
          <div className="flex items-center gap-3 min-w-0">
            <span className="l-dot l-dot-accent l-pulse" />
            <span className="mono-sm font-semibold">
              Zone {activeRun.currentZoneIndex}/{Math.max(1, activeRun.totalZones)}
              {activeRun.currentZoneName ? `: ${activeRun.currentZoneName}` : ""}
            </span>
            <span className="mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>
              {(activeRun.elapsedMs / 1000).toFixed(1)}s elapsed
            </span>
          </div>
          <button
            type="button"
            className="l-btn l-btn-danger !min-h-[26px] !py-0 text-[12px]"
            onClick={() => void cancelBenchmark()}
          >
            Cancel Run
          </button>
        </div>
      ) : (
        <div
          className="rounded-lg px-4 py-2 flex items-center justify-between gap-3 text-[12px]"
          style={{
            background: "var(--bg-low)",
            border: "var(--border-width) solid var(--border-subtle)",
            color: "var(--text-muted)",
          }}
        >
          <span className="flex items-center gap-2">
            <Info size={14} style={{ color: "var(--accent-2)" }} className="flex-none" />
            <span>
              Close web browsers for clean apples-to-apples FPS (frame-time tracing is disabled automatically during benchmarks).
            </span>
          </span>
          <button
            type="button"
            className="l-btn l-btn-ghost !min-h-[26px] !px-2 text-[11.5px] flex-none"
            onClick={() => void ctx.refreshBenchReports()}
          >
            <RefreshCw size={12} /> Refresh
          </button>
        </div>
      )}

      {/* Interactive A/B Compare Bar */}
      <section className="l-card px-4 py-3 flex items-center justify-between gap-3 flex-wrap">
        <div className="flex items-center gap-2.5 flex-wrap min-w-0">
          <label className="flex items-center gap-2 text-[12px]" style={{ color: "var(--text-muted)" }}>
            <span className="font-semibold" style={{ color: "var(--text-primary)" }}>Run A</span>
            <select
              className="l-select mono-sm text-[11.5px] max-w-[330px]"
              value={runA?.id ?? ""}
              onChange={(e) => setRunAId(e.target.value)}
              disabled={ctx.benchReports.length === 0}
            >
              {ctx.benchReports.length === 0 ? (
                <option value="">No reports yet</option>
              ) : (
                ctx.benchReports.map((r) => (
                  <option key={r.id} value={r.id}>
                    {shortReportLabel(r, runNumbers.get(r.id))}
                  </option>
                ))
              )}
            </select>
          </label>

          <span className="text-[11.5px] font-semibold uppercase" style={{ color: "var(--text-faint)" }}>
            vs
          </span>

          <label className="flex items-center gap-2 text-[12px]" style={{ color: "var(--text-muted)" }}>
            <span className="font-semibold" style={{ color: "var(--text-primary)" }}>Baseline</span>
            <select
              className="l-select mono-sm text-[11.5px] max-w-[330px]"
              value={runBId}
              onChange={(e) => setRunBId(e.target.value)}
              disabled={ctx.benchReports.length === 0}
            >
              <option value="">None (single run)</option>
              {ctx.benchReports.map((r) => (
                <option key={r.id} value={r.id}>
                  {shortReportLabel(r, runNumbers.get(r.id))}
                </option>
              ))}
            </select>
          </label>

          {runA && runB && (
            <span
              className="l-badge text-[11px]"
              title={parity.match ? "Adapter, driver version, console profile, and route match." : parity.mismatches.join("\n")}
              style={
                parity.match
                  ? { color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" }
                  : { color: "var(--warn)", borderColor: "var(--warn-line)", background: "var(--warn-soft)" }
              }
            >
              {parity.match ? (
                <>
                  <CheckCircle2 size={12} /> Same GPU, driver &amp; console
                </>
              ) : (
                <>
                  <AlertTriangle size={12} /> Environment mismatch ({parity.mismatches.length})
                </>
              )}
            </span>
          )}
        </div>

        <button
          type="button"
          className="l-btn flex-none"
          disabled={!runA}
          onClick={() => void copyMarkdown()}
        >
          <ClipboardCopy size={13} /> Copy Discord Markdown
        </button>
      </section>

      {/* 4 Summary KPI Tiles (includes 1% Low WITH delta!) */}
      <section className="grid grid-cols-2 lg:grid-cols-4 gap-3">
        <KpiTile
          label="Avg FPS"
          value={kpi.avgFps != null ? kpi.avgFps.toFixed(2) : "—"}
          delta={kpi.avgDeltaPct != null ? fmtSigned(kpi.avgDeltaPct, 1, "%") : null}
          positive={kpi.avgDeltaPct != null ? kpi.avgDeltaPct >= 0 : undefined}
          sub={
            runB?.total
              ? `vs ${runBNum != null ? `#${runBNum} · ` : ""}${runB.total.avgFps.toFixed(2)}`
              : runA
                ? `${shortReportLabel(runA, runANum)} · ${runA.routeName}`
                : "No run selected"
          }
        />
        <KpiTile
          label="1% Low FPS"
          value={kpi.low1Fps != null ? kpi.low1Fps.toFixed(2) : "—"}
          delta={kpi.low1DeltaPct != null ? fmtSigned(kpi.low1DeltaPct, 1, "%") : null}
          positive={kpi.low1DeltaPct != null ? kpi.low1DeltaPct >= 0 : undefined}
          sub={
            runB?.total
              ? `vs ${runBNum != null ? `#${runBNum} · ` : ""}${runB.total.low1pctFps.toFixed(2)}`
              : "Frame pacing floor"
          }
        />
        <KpiTile
          label="Median Frame Time"
          value={kpi.medianMs != null ? `${kpi.medianMs.toFixed(2)} ms` : "—"}
          delta={kpi.medianDeltaMs != null ? fmtSigned(kpi.medianDeltaMs, 2, " ms") : null}
          positive={kpi.medianDeltaMs != null ? kpi.medianDeltaMs <= 0 : undefined}
          sub={
            runB?.total
              ? `vs ${runBNum != null ? `#${runBNum} · ` : ""}${runB.total.medianMs.toFixed(2)} ms`
              : "Lower is faster"
          }
        />
        <KpiTile
          label="P99 Frame Time"
          value={kpi.p99Ms != null ? `${kpi.p99Ms.toFixed(2)} ms` : "—"}
          delta={kpi.p99DeltaMs != null ? fmtSigned(kpi.p99DeltaMs, 2, " ms") : null}
          positive={kpi.p99DeltaMs != null ? kpi.p99DeltaMs <= 0 : undefined}
          sub={
            runB?.total
              ? `vs ${runBNum != null ? `#${runBNum} · ` : ""}${runB.total.p99Ms.toFixed(2)} ms`
              : "Tail stutter metric"
          }
        />
      </section>

      {/* Empty State vs Pure-SVG Frame-Time Chart + Comparative Zone Table */}
      {!runA ? (
        <section className="l-card px-6 py-12 flex flex-col items-center text-center gap-2">
          <Route size={28} style={{ color: "var(--text-faint)" }} />
          <div className="font-semibold text-[15px]">No benchmark reports found</div>
          <p className="text-[12.5px] max-w-md" style={{ color: "var(--text-muted)" }}>
            Run a benchmark above to generate a JSON report under <code className="mono-sm">logs/bench-results/</code>, or drop existing report JSONs there and click Refresh.
          </p>
        </section>
      ) : (
        <>
          {/* Pure-SVG Zone Frame-Time Chart (16.67ms & 33.33ms reference lines + baseline overlay) */}
          <section className="l-card p-4 flex flex-col gap-2">
            <div className="flex items-center justify-between gap-3 flex-wrap">
              <div>
                <h2 className="font-semibold text-[14px]">
                  Zone Frame-Time Profile (ms)
                  <span className="mono-sm font-normal text-[11.5px] ml-2" style={{ color: "var(--text-muted)" }}>
                    {shortReportLabel(runA, runANum)}
                    {runB ? ` vs ${shortReportLabel(runB, runBNum)}` : ""}
                  </span>
                </h2>
                <p className="text-[11.5px]" style={{ color: "var(--text-muted)" }}>
                  Lower is better · dashed horizontal guides mark 60 FPS (16.67 ms) and 30 FPS (33.33 ms)
                </p>
              </div>
              <div className="flex items-center gap-3 mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>
                <span className="inline-flex items-center gap-1.5">
                  <span className="w-2.5 h-2.5 rounded-sm" style={{ background: "var(--accent)" }} />{" "}
                  Run A {runANum != null ? `(#${runANum}) ` : ""}Median
                </span>
                <span className="inline-flex items-center gap-1.5">
                  <span className="w-2.5 h-0.5" style={{ background: "var(--danger)" }} />{" "}
                  Run A {runANum != null ? `(#${runANum}) ` : ""}P99
                </span>
                {runB && (
                  <span className="inline-flex items-center gap-1.5">
                    <span className="w-2.5 h-2.5 rounded-sm" style={{ background: "rgba(157,162,182,0.45)" }} />{" "}
                    Baseline {runBNum != null ? `(#${runBNum})` : ""}
                  </span>
                )}
              </div>
            </div>
            <ZoneFrameTimeSvg rows={zoneRows} hasBaseline={Boolean(runB)} />
          </section>

          {/* 6-Zone Pure Right-Aligned Tabular-Nums Table with Inline Micro-Bars */}
          <section className="l-card overflow-hidden">
            <div className="overflow-x-auto">
              <table className="w-full border-collapse text-[12.5px]">
                <thead>
                  <tr
                    className="mono-sm text-[10.5px] uppercase tracking-[0.06em]"
                    style={{
                      background: "var(--bg-card-2)",
                      borderBottom: "var(--border-width) solid var(--border-subtle)",
                      color: "var(--text-faint)",
                    }}
                  >
                    <th className="py-2.5 pl-4 pr-3 text-left font-semibold">Zone</th>
                    <th className="py-2.5 px-3 text-right font-semibold">Avg FPS</th>
                    <th className="py-2.5 px-3 text-right font-semibold">1% Low</th>
                    {runB && <th className="py-2.5 px-3 text-right font-semibold">Delta</th>}
                    <th className="py-2.5 px-3 text-right font-semibold">Median ms</th>
                    <th className="py-2.5 pl-3 pr-4 text-right font-semibold">P99 ms</th>
                  </tr>
                </thead>
                <tbody className="l-divide-y">
                  {zoneRows.map((row) => {
                    const expanded = expandedZoneKey === row.key;
                    const barA = Math.min(100, (row.a.avgFps / maxFpsForBars) * 100);
                    const barB = row.b ? Math.min(100, (row.b.avgFps / maxFpsForBars) * 100) : 0;
                    const tickLow = Math.min(100, (row.a.low1pctFps / maxFpsForBars) * 100);
                    const shotKey = row.a.shotFile ? `${runA.id}:${row.a.shotFile}` : "";
                    return (
                      <ZoneRowGroup
                        key={row.key}
                        row={row}
                        hasBaseline={Boolean(runB)}
                        expanded={expanded}
                        barA={barA}
                        barB={barB}
                        tickLow={tickLow}
                        shotUri={shotKey ? shotPreviews[shotKey] : undefined}
                        shotErr={shotKey ? shotErrors[shotKey] : undefined}
                        onToggle={() => toggleZone(row.key, row.a)}
                      />
                    );
                  })}
                </tbody>
              </table>
            </div>
          </section>
        </>
      )}
        </>
      )}
    </div>
  );
}

function virageStatusBadgeStyle(status: VirageRunStatus): {
  color: string;
  borderColor: string;
  background: string;
} {
  switch (status) {
    case "completed":
      return { color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" };
    case "running":
    case "downloading":
    case "verifying":
      return { color: "var(--accent-2)", borderColor: "var(--accent-line)", background: "var(--accent-soft)" };
    case "incomplete":
      return { color: "var(--warn)", borderColor: "var(--warn-line)", background: "var(--warn-soft)" };
    case "error":
      return { color: "var(--danger)", borderColor: "var(--danger-line)", background: "var(--danger-soft)" };
    default:
      return { color: "var(--text-muted)", borderColor: "var(--border-default)", background: "var(--bg-low)" };
  }
}

function PortWatchViragePanel() {
  const ctx = useLauncher();
  const [pkg, setPkg] = useState<ViragePackageStatus | null>(null);
  const [loadingPkg, setLoadingPkg] = useState(false);
  const [mode, setMode] = useState<VirageMode>("quick");
  const [starting, setStarting] = useState(false);

  const activeConsole = (
    ctx.state?.launch.consoleOverride ??
    ctx.snap?.menu.console ??
    "series-s"
  ).toLowerCase() === "series-x"
    ? "series-x"
    : "series-s";
  const refPreset = activeConsole === "series-x" ? "portwatch-series-x" : "portwatch-series-s";

  const refreshPkg = async () => {
    setLoadingPkg(true);
    try {
      const s = await ipc.viragePackageStatus();
      setPkg(s);
    } catch (e) {
      ctx.notify(`Failed checking VIrage package: ${errText(e)}`);
    } finally {
      setLoadingPkg(false);
    }
  };

  useEffect(() => {
    void refreshPkg();
    void ctx.refreshVirageSessions();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const vp = ctx.virageProgress;
  const downloading = Boolean(vp?.running && (vp.status === "downloading" || vp.status === "verifying"));
  const virageActiveRun = Boolean(vp?.running && vp.status === "running");

  const startDownload = async () => {
    try {
      const res = await ipc.virageDownloadPackage();
      setPkg(res);
      ctx.notify(`PortWatch VIrage ${res.version} installed and SHA-256 verified.`);
    } catch (e) {
      ctx.notify(`VIrage download failed: ${errText(e)}`);
      void refreshPkg();
    }
  };

  const cancelRunOrDownload = async () => {
    try {
      if (downloading) {
        await ipc.virageCancelDownload();
        ctx.notify("Cancelling VIrage download…");
      } else {
        await ipc.stopVirageBenchmark();
        ctx.notify("Stopping VIrage benchmark run…");
      }
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const startRun = async () => {
    setStarting(true);
    try {
      await ipc.startVirageBenchmark(mode);
      ctx.notify(
        mode === "quick"
          ? "Started PortWatch VIrage Quick run (routes/city_60s.flight)."
          : `Started PortWatch Reference 7-pass run (${refPreset}).`,
      );
      void ctx.refreshVirageSessions();
    } catch (e) {
      ctx.notify(`VIrage launch failed: ${errText(e)}`);
      void refreshPkg();
    } finally {
      setStarting(false);
    }
  };

  const openSessions = async () => {
    try {
      await ipc.openVirageSessionsFolder();
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const dlPct =
    vp && vp.totalBytes > 0
      ? Math.min(100, Math.round((vp.downloadedBytes / vp.totalBytes) * 100))
      : 0;

  return (
    <div className="flex flex-col gap-4">
      {/* Package status & explicit on-demand HTTPS download */}
      <section className="l-card p-4 flex flex-col gap-3">
        <div className="flex items-start justify-between gap-3 flex-wrap">
          <div className="flex flex-col gap-1 min-w-0">
            <div className="flex items-center gap-2 flex-wrap">
              <ShieldCheck size={16} style={{ color: pkg?.installed ? "var(--ok)" : "var(--warn)" }} />
              <h2 className="font-semibold text-[14.5px]">PortWatch / VIrage v1.1.2 Headless Package</h2>
              <span
                className="l-badge text-[11px]"
                style={
                  pkg?.installed
                    ? { color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" }
                    : { color: "var(--warn)", borderColor: "var(--warn-line)", background: "var(--warn-soft)" }
                }
              >
                {pkg?.installed ? "Installed & SHA-256 Verified" : "Not Installed"}
              </span>
              {pkg?.installed && (
                <span className="l-badge text-[11px]" style={{ color: "var(--text-muted)", borderColor: "var(--border-default)", background: "var(--bg-low)" }}>
                  {pkg.hasValidatorApp ? "VIrage-App.exe present" : "VIrage-App.exe missing"}
                </span>
              )}
            </div>
            <p className="text-[12px]" style={{ color: "var(--text-muted)" }}>
              External GPL-3.0-or-later bundle from <code className="mono-sm">VIrage-bench/VIrage</code> (5.0 MiB pinned zip, HTTPS-only). Never auto-downloaded on startup; <code className="mono-sm">mods\VIrage.asi</code> SHA-256 is re-verified before every launch.
            </p>
            {pkg && (
              <div className="flex items-center gap-4 flex-wrap mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>
                <span title={pkg.packageDir}>Dir: {pkg.packageDir}</span>
                <span title={pkg.moduleSha256 ?? pkg.expectedModuleSha256}>
                  SHA-256: {(pkg.moduleSha256 ?? pkg.expectedModuleSha256).slice(0, 16)}…
                </span>
              </div>
            )}
            {pkg?.error && (
              <div className="text-[12px] mt-0.5" style={{ color: pkg.installed ? "var(--text-muted)" : "var(--warn)" }}>
                {pkg.error}
              </div>
            )}
          </div>

          <div className="flex items-center gap-2 flex-wrap">
            <button
              type="button"
              className="l-btn !min-h-[32px] text-[12px]"
              disabled={downloading || loadingPkg || virageActiveRun}
              onClick={() => void refreshPkg()}
            >
              <RefreshCw size={13} /> Verify
            </button>
            {downloading ? (
              <button
                type="button"
                className="l-btn l-btn-danger !min-h-[32px] text-[12px]"
                onClick={() => void cancelRunOrDownload()}
              >
                <Square size={12} fill="currentColor" /> Cancel Download
              </button>
            ) : (
              <button
                type="button"
                className={`l-btn ${pkg?.installed ? "" : "l-btn-primary"} !min-h-[32px] text-[12px]`}
                disabled={virageActiveRun || ctx.benching}
                onClick={() => void startDownload()}
              >
                <Download size={13} /> {pkg?.installed ? "Reinstall v1.1.2" : "Download & Verify v1.1.2"}
              </button>
            )}
          </div>
        </div>

        {downloading && vp && (
          <div className="flex flex-col gap-1.5 pt-1">
            <div className="flex items-center justify-between mono-sm text-[11.5px]" style={{ color: "var(--text-muted)" }}>
              <span>{vp.message}</span>
              <span>{dlPct}%</span>
            </div>
            <div className="w-full h-1.5 rounded-full overflow-hidden" style={{ background: "var(--bg-low)" }}>
              <div
                className="h-full transition-all"
                style={{ width: `${dlPct}%`, background: "var(--accent)" }}
              />
            </div>
          </div>
        )}
      </section>

      {/* Mode selector & run trigger */}
      <section className="l-card p-4 flex flex-col gap-3">
        <div className="flex items-center justify-between gap-3 flex-wrap">
          <h2 className="font-semibold text-[14.5px]">Run Configuration</h2>
          {virageActiveRun ? (
            <button
              type="button"
              className="l-btn l-btn-danger h-9 px-4"
              onClick={() => void cancelRunOrDownload()}
            >
              <Square size={13} fill="currentColor" /> Cancel Run
            </button>
          ) : (
            <button
              type="button"
              className="l-btn l-btn-primary h-9 px-4"
              disabled={
                !pkg?.installed ||
                downloading ||
                !ctx.resolved?.larpExe ||
                ctx.running ||
                ctx.warming ||
                ctx.benching ||
                ctx.viraging ||
                starting
              }
              title="Re-verifies VIrage.asi SHA-256 and launches with LARP_NO_MODS=1"
              onClick={() => void startRun()}
            >
              <Play size={14} fill="currentColor" /> {starting ? "Starting…" : "Start PortWatch Run"}
            </button>
          )}
        </div>

        <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
          <button
            type="button"
            disabled={virageActiveRun}
            onClick={() => setMode("quick")}
            className="text-left rounded-lg p-3.5 transition-colors flex flex-col gap-1"
            style={
              mode === "quick"
                ? {
                    background: "var(--accent-soft)",
                    border: "1px solid var(--accent-line)",
                  }
                : {
                    background: "var(--bg-low)",
                    border: "var(--border-width) solid var(--border-default)",
                  }
            }
          >
            <div className="flex items-center justify-between gap-2">
              <span className="font-semibold text-[13.5px]">Quick (~90s)</span>
              <span className="mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>preset=custom · 1 pass · 1 warmup</span>
            </div>
            <span className="mono-sm text-[11.5px]" style={{ color: "var(--text-faint)" }}>routes/city_60s.flight</span>
          </button>

          <button
            type="button"
            disabled={virageActiveRun}
            onClick={() => setMode("portWatchReference")}
            className="text-left rounded-lg p-3.5 transition-colors flex flex-col gap-1"
            style={
              mode === "portWatchReference"
                ? {
                    background: "var(--accent-soft)",
                    border: "1px solid var(--accent-line)",
                  }
                : {
                    background: "var(--bg-low)",
                    border: "var(--border-width) solid var(--border-default)",
                  }
            }
          >
            <div className="flex items-center justify-between gap-2">
              <span className="font-semibold text-[13.5px]">PortWatch Reference (7-pass)</span>
              <span className="mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>preset={refPreset} · 7 passes · 1 warmup</span>
            </div>
            <span className="mono-sm text-[11.5px]" style={{ color: "var(--text-faint)" }}>tracks/virage-reference.toml</span>
          </button>
        </div>

        <div className="text-[11.5px] flex items-center gap-2" style={{ color: "var(--text-muted)" }}>
          <Info size={13} style={{ color: "var(--accent-2)" }} className="flex-none" />
          <span>
            Sets <code className="mono-sm">LARP_NO_MODS=1</code>, pins <code className="mono-sm">LARP_BENCH_SHA256</code>, and strips <code className="mono-sm">LARP_BENCH_ROUTE</code>, <code className="mono-sm">LARP_BENCH_SHOTS</code>, <code className="mono-sm">LARP_CARD_TIMES</code>, <code className="mono-sm">LARP_MFG_UNLOCKER*</code>, and <code className="mono-sm">LARP_HOST_NAME</code>.
          </span>
        </div>
      </section>

      {/* Live status strip */}
      {vp && vp.status !== "idle" && !downloading && (
        <div
          className="rounded-lg px-4 py-2.5 flex items-center justify-between gap-4 flex-wrap"
          style={virageStatusBadgeStyle(vp.status)}
          role="status"
          aria-live="polite"
        >
          <div className="flex items-center gap-2.5 flex-wrap min-w-0">
            {vp.running && <span className="l-dot l-dot-accent l-pulse" />}
            <span className="mono-sm font-semibold uppercase text-[11px]">{vp.status}</span>
            {vp.preset && <span className="mono-sm text-[11.5px]">{vp.preset}</span>}
            <span className="text-[12.5px]">{vp.message}</span>
          </div>
          {vp.elapsedMs > 0 && (
            <span className="mono-sm text-[11px]">{(vp.elapsedMs / 1000).toFixed(1)}s</span>
          )}
        </div>
      )}

      {/* Session history */}
      <section className="l-card overflow-hidden">
        <div
          className="px-4 py-3 flex items-center justify-between gap-3 flex-wrap"
          style={{ borderBottom: "var(--border-width) solid var(--border-subtle)" }}
        >
          <h2 className="font-semibold text-[14.5px]">PortWatch Sessions</h2>
          <div className="flex items-center gap-2">
            <button
              type="button"
              className="l-btn !min-h-[30px] text-[12px]"
              onClick={() => void ctx.refreshVirageSessions()}
            >
              <RefreshCw size={12} /> Refresh
            </button>
            <button
              type="button"
              className="l-btn !min-h-[30px] text-[12px]"
              onClick={() => void openSessions()}
            >
              <FolderOpen size={12} /> Open Sessions Folder
            </button>
          </div>
        </div>

        {ctx.virageSessions.length === 0 ? (
          <div className="px-6 py-10 flex flex-col items-center text-center gap-2">
            <Route size={24} style={{ color: "var(--text-faint)" }} />
            <div className="font-semibold text-[14px]">No PortWatch VIrage sessions yet</div>
            <p className="text-[12px] max-w-md" style={{ color: "var(--text-muted)" }}>
              Download and verify VIrage v1.1.2 above, then start a Quick or 7-pass PortWatch Reference run. Sessions are stored under <code className="mono-sm">virage\sessions\</code>.
            </p>
          </div>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-left text-[12.5px]">
              <thead>
                <tr
                  className="text-[11px] uppercase tracking-wider"
                  style={{
                    color: "var(--text-faint)",
                    borderBottom: "var(--border-width) solid var(--border-subtle)",
                  }}
                >
                  <th className="py-2.5 pl-4 pr-3 font-semibold">Session</th>
                  <th className="py-2.5 px-3 font-semibold">Preset / Route</th>
                  <th className="py-2.5 px-3 font-semibold">Passes</th>
                  <th className="py-2.5 px-3 font-semibold">Status</th>
                  <th className="py-2.5 pl-3 pr-4 font-semibold">Validation</th>
                </tr>
              </thead>
              <tbody>
                {ctx.virageSessions.map((s: VirageSessionSummary) => (
                  <tr
                    key={s.id}
                    style={{ borderBottom: "var(--border-width) solid var(--border-subtle)" }}
                  >
                    <td className="py-2.5 pl-4 pr-3 mono-sm">
                      <div>{s.id}</div>
                      {s.hasPortManifest && (
                        <div className="text-[10.5px]" style={{ color: "var(--text-faint)" }}>port.json captured</div>
                      )}
                    </td>
                    <td className="py-2.5 px-3">
                      <div className="font-medium">{s.preset}</div>
                      <div className="mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>{s.route}</div>
                    </td>
                    <td className="py-2.5 px-3 mono-sm">
                      {s.observedPasses}/{s.expectedRuns}
                      <span className="ml-1.5 text-[11px]" style={{ color: "var(--text-faint)" }}>
                        (+{s.warmupRuns} warmup)
                      </span>
                    </td>
                    <td className="py-2.5 px-3">
                      <span className="l-badge text-[11px] uppercase" style={virageStatusBadgeStyle(s.status)}>
                        {s.status}
                      </span>
                      {s.error && (
                        <div className="text-[11px] mt-1 max-w-[280px]" style={{ color: "var(--text-muted)" }}>
                          {s.error}
                        </div>
                      )}
                    </td>
                    <td className="py-2.5 pl-3 pr-4">
                      {s.validated ? (
                        <span
                          className="l-badge text-[11px]"
                          style={{ color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" }}
                        >
                          <CheckCircle2 size={11} /> Validated
                        </span>
                      ) : s.completed ? (
                        <span
                          className="l-badge text-[11px]"
                          style={{ color: "var(--warn)", borderColor: "var(--warn-line)", background: "var(--warn-soft)" }}
                        >
                          Unverified
                        </span>
                      ) : (
                        <span className="mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>—</span>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}

function KpiTile({
  label,
  value,
  delta,
  positive,
  sub,
}: {
  label: string;
  value: string;
  delta: string | null;
  positive?: boolean;
  sub: string;
}) {
  return (
    <div className="l-card px-4 py-3 flex flex-col gap-0.5 min-w-0">
      <div className="text-[11px] font-medium uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>
        {label}
      </div>
      <div className="flex items-baseline gap-2 min-w-0">
        <span className="mono-lg truncate">{value}</span>
        {delta && (
          <span
            className="mono-sm text-[11.5px] font-semibold flex-none"
            style={{ color: positive ? "var(--ok)" : "var(--danger)" }}
          >
            {delta}
          </span>
        )}
      </div>
      <div className="text-[11.5px] truncate" style={{ color: "var(--text-muted)" }}>
        {sub}
      </div>
    </div>
  );
}

function ZoneFrameTimeSvg({
  rows,
  hasBaseline,
}: {
  rows: ReturnType<typeof compareReportZones>;
  hasBaseline: boolean;
}) {
  const width = 920;
  const height = 220;
  const padL = 46;
  const padR = 16;
  const padT = 18;
  const padB = 34;
  const innerW = width - padL - padR;
  const innerH = height - padT - padB;

  const maxMs = Math.max(
    45,
    ...rows.map((r) => Math.max(r.a.p99Ms, r.b?.p99Ms ?? 0)),
  ) * 1.08;
  const yOf = (ms: number) => padT + innerH - Math.min(1, Math.max(0, ms / maxMs)) * innerH;
  const slotW = rows.length > 0 ? innerW / rows.length : innerW;

  const ticks = [0, 16.67, 33.33, Math.round(maxMs / 10) * 10];
  const uniqueTicks = [...new Set(ticks.filter((t) => t <= maxMs))];

  return (
    <svg
      viewBox={`0 0 ${width} ${height}`}
      className="w-full h-[210px] block"
      role="img"
      aria-label="Zone frame-time comparison chart in milliseconds"
    >
      {/* Horizontal grid & reference lines (16.67ms & 33.33ms) */}
      {uniqueTicks.map((t) => {
        const y = yOf(t);
        const is60 = Math.abs(t - 16.67) < 0.1;
        const is30 = Math.abs(t - 33.33) < 0.1;
        return (
          <g key={t}>
            <line
              x1={padL}
              y1={y}
              x2={width - padR}
              y2={y}
              stroke={
                is60
                  ? "rgba(52, 211, 153, 0.45)"
                  : is30
                    ? "rgba(251, 191, 36, 0.45)"
                    : "rgba(225, 226, 237, 0.08)"
              }
              strokeDasharray={is60 || is30 ? "4 4" : undefined}
              strokeWidth={1}
            />
            <text
              x={padL - 8}
              y={y + 3.5}
              textAnchor="end"
              fontSize={10}
              fill={is60 ? "#34d399" : is30 ? "#fbbf24" : "#6f7488"}
              fontFamily="var(--font-mono)"
            >
              {is60 ? "16.7" : is30 ? "33.3" : String(Math.round(t))}
            </text>
          </g>
        );
      })}

      {/* Zone bars */}
      {rows.map((r, i) => {
        const cx = padL + i * slotW + slotW / 2;
        const barW = hasBaseline ? Math.min(28, slotW * 0.28) : Math.min(36, slotW * 0.36);
        const yBase = yOf(0);
        const aMedY = yOf(r.a.medianMs);
        const aP99Y = yOf(r.a.p99Ms);
        const aX = hasBaseline ? cx + 2 : cx - barW / 2;
        const bX = cx - barW - 2;
        return (
          <g key={r.key}>
            {hasBaseline && r.b && (
              <rect
                x={bX}
                y={yOf(r.b.medianMs)}
                width={barW}
                height={Math.max(1, yBase - yOf(r.b.medianMs))}
                rx={3}
                fill="rgba(157, 162, 182, 0.34)"
              />
            )}
            <rect
              x={aX}
              y={aMedY}
              width={barW}
              height={Math.max(1, yBase - aMedY)}
              rx={3}
              fill="#2563eb"
            />
            {/* Run A P99 cap whisker */}
            <line
              x1={aX + barW / 2}
              y1={aMedY}
              x2={aX + barW / 2}
              y2={aP99Y}
              stroke="#f87171"
              strokeWidth={1.5}
              strokeOpacity={0.85}
            />
            <line
              x1={aX + 3}
              y1={aP99Y}
              x2={aX + barW - 3}
              y2={aP99Y}
              stroke="#f87171"
              strokeWidth={2}
            />
            <text
              x={cx}
              y={height - 12}
              textAnchor="middle"
              fontSize={10.5}
              fill="#9da2b6"
              fontFamily="var(--font-mono)"
            >
              {r.name.length > 14 ? `${r.name.slice(0, 13)}…` : r.name}
            </text>
          </g>
        );
      })}
    </svg>
  );
}

function ZoneRowGroup({
  row,
  hasBaseline,
  expanded,
  barA,
  barB,
  tickLow,
  shotUri,
  shotErr,
  onToggle,
}: {
  row: ReturnType<typeof compareReportZones>[number];
  hasBaseline: boolean;
  expanded: boolean;
  barA: number;
  barB: number;
  tickLow: number;
  shotUri?: string;
  shotErr?: string;
  onToggle: () => void;
}) {
  const deltaPositive = (row.avgDeltaPct ?? 0) >= 0;
  return (
    <>
      <tr
        onClick={onToggle}
        className="cursor-pointer transition-colors duration-100 hover:bg-[var(--bg-hover)]"
        style={{ background: expanded ? "var(--bg-panel)" : undefined }}
      >
        <td className="py-2.5 pl-4 pr-3 font-medium">
          <span className="inline-flex items-center gap-2">
            {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
            <span className="mono-sm text-[11px]" style={{ color: "var(--text-faint)" }}>
              {String(row.index).padStart(2, "0")}
            </span>
            <span>{row.name}</span>
            {row.a.shotFile && <Camera size={12} style={{ color: "var(--accent-2)" }} />}
          </span>
        </td>
        <td className="py-2.5 px-3 text-right relative min-w-[140px]">
          <div className="relative h-6 flex items-center justify-end">
            {/* Inline comparative micro-bars behind Avg FPS cell */}
            <div className="absolute inset-0 flex flex-col justify-center gap-0.5 pointer-events-none opacity-45">
              {hasBaseline && row.b && (
                <div className="h-1.5 rounded-sm ml-auto" style={{ width: `${barB}%`, background: "rgba(157,162,182,0.55)" }} />
              )}
              <div className="relative h-2 rounded-sm overflow-hidden ml-auto w-full">
                <div
                  className="h-full rounded-sm ml-auto"
                  style={{
                    width: `${barA}%`,
                    background:
                      row.avgDeltaPct != null && row.avgDeltaPct > 1
                        ? "rgba(52, 211, 153, 0.48)"
                        : "rgba(37, 99, 235, 0.52)",
                  }}
                />
                <div
                  className="absolute top-0 bottom-0 w-[2px]"
                  style={{ left: `${100 - tickLow}%`, background: "var(--danger)" }}
                  aria-hidden="true"
                />
              </div>
            </div>
            <span className="relative z-10 mono-md font-semibold">
              {row.a.avgFps.toFixed(2)}
            </span>
          </div>
        </td>
        <td className="py-2.5 px-3 text-right mono-md" style={{ color: "var(--text-muted)" }}>
          {row.a.low1pctFps.toFixed(2)}
        </td>
        {hasBaseline && (
          <td
            className="py-2.5 px-3 text-right mono-md font-semibold"
            style={{
              color:
                row.avgDeltaPct == null
                  ? "var(--text-faint)"
                  : deltaPositive
                    ? "var(--ok)"
                    : "var(--danger)",
            }}
          >
            {row.avgDeltaPct != null ? fmtSigned(row.avgDeltaPct, 1, "%") : "N/A"}
          </td>
        )}
        <td className="py-2.5 px-3 text-right mono-md">
          {row.a.medianMs.toFixed(2)}
        </td>
        <td className="py-2.5 pl-3 pr-4 text-right mono-md" style={{ color: "var(--text-muted)" }}>
          {row.a.p99Ms.toFixed(2)}
        </td>
      </tr>

      {expanded && (
        <tr style={{ background: "var(--bg-card-2)" }}>
          <td colSpan={hasBaseline ? 6 : 5} className="px-6 py-3">
            <div className="flex items-start justify-between gap-4 flex-wrap">
              <div className="flex items-center gap-6 mono-sm text-[11.5px]" style={{ color: "var(--text-muted)" }}>
                <span>Samples: <strong style={{ color: "var(--text-primary)" }}>{row.a.samples}</strong></span>
                <span>Min: <strong style={{ color: "var(--text-primary)" }}>{row.a.minMs.toFixed(2)} ms</strong></span>
                <span>Max: <strong style={{ color: "var(--text-primary)" }}>{row.a.maxMs.toFixed(2)} ms</strong></span>
                {row.low1DeltaFps != null && (
                  <span>
                    1% Low Δ:{" "}
                    <strong style={{ color: row.low1DeltaFps >= 0 ? "var(--ok)" : "var(--danger)" }}>
                      {fmtSigned(row.low1DeltaFps, 2, " FPS")}
                    </strong>
                  </span>
                )}
              </div>
              {row.a.shotFile && (
                <div className="w-full max-w-md mt-1">
                  {shotUri ? (
                    <img
                      src={shotUri}
                      alt={`Zone capture ${row.name}`}
                      className="rounded-md w-full h-auto block"
                      style={{ border: "var(--border-width) solid var(--border-default)" }}
                    />
                  ) : shotErr ? (
                    <span className="mono-sm text-[11px]" style={{ color: "var(--danger)" }}>
                      Screenshot unavailable: {shotErr}
                    </span>
                  ) : (
                    <span className="mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>
                      Loading zone capture {row.a.shotFile}…
                    </span>
                  )}
                </div>
              )}
            </div>
          </td>
        </tr>
      )}
    </>
  );
}
