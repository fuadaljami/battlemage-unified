import { useEffect, useMemo, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  Camera,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  ClipboardCopy,
  FolderOpen,
  Info,
  Play,
  RefreshCw,
  Route,
  Square,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type BenchRouteInfo, type BenchZoneDto } from "../ipc-contract";
import {
  compareReportZones,
  computeEnvParity,
  computeKpiDeltas,
  fmtSigned,
  formatDiscordMarkdown,
} from "../lib/bench";
import { errText } from "../lib/format";

function shortReportLabel(r: { commitSha: string; timestampUtc: string; routeName: string; total: { avgFps: number } | null }) {
  const date = r.timestampUtc.replace("T", " ").slice(0, 16);
  const fps = r.total ? `${r.total.avgFps.toFixed(1)} FPS` : "—";
  return `${r.commitSha.slice(0, 7)} · ${date} · ${fps}`;
}

export default function BenchmarkPage() {
  const ctx = useLauncher();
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

  const runA = useMemo(
    () => ctx.benchReports.find((r) => r.id === runAId) ?? ctx.benchReports[0] ?? null,
    [ctx.benchReports, runAId],
  );
  const runB = useMemo(
    () => (runBId ? ctx.benchReports.find((r) => r.id === runBId) ?? null : null),
    [ctx.benchReports, runBId],
  );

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
      await navigator.clipboard.writeText(formatDiscordMarkdown(runA, runB));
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
        </div>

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
              disabled={!route || !ctx.resolved?.larpExe || ctx.running || ctx.warming || starting}
              title="Runs larp.exe with LARP_BENCH_ROUTE and automatically unsets LARP_CARD_TIMES"
              onClick={() => void runBenchmark()}
            >
              <Play size={14} fill="currentColor" /> {starting ? "Starting…" : "Run Benchmark"}
            </button>
          )}
        </div>
      </div>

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
              Close web browsers and keep <code className="mono-sm">LARP_CARD_TIMES</code> off for clean apples-to-apples FPS. Benchmark runs unset <code className="mono-sm">LARP_CARD_TIMES</code> automatically.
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
              className="l-select mono-sm text-[11.5px] max-w-[270px]"
              value={runA?.id ?? ""}
              onChange={(e) => setRunAId(e.target.value)}
              disabled={ctx.benchReports.length === 0}
            >
              {ctx.benchReports.length === 0 ? (
                <option value="">No reports yet</option>
              ) : (
                ctx.benchReports.map((r) => (
                  <option key={r.id} value={r.id}>
                    {shortReportLabel(r)}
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
              className="l-select mono-sm text-[11.5px] max-w-[270px]"
              value={runBId}
              onChange={(e) => setRunBId(e.target.value)}
              disabled={ctx.benchReports.length === 0}
            >
              <option value="">None (single run)</option>
              {ctx.benchReports.map((r) => (
                <option key={r.id} value={r.id}>
                  {shortReportLabel(r)}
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
          sub={runB?.total ? `vs ${runB.total.avgFps.toFixed(2)}` : runA?.routeName ?? "No run selected"}
        />
        <KpiTile
          label="1% Low FPS"
          value={kpi.low1Fps != null ? kpi.low1Fps.toFixed(2) : "—"}
          delta={kpi.low1DeltaPct != null ? fmtSigned(kpi.low1DeltaPct, 1, "%") : null}
          positive={kpi.low1DeltaPct != null ? kpi.low1DeltaPct >= 0 : undefined}
          sub={runB?.total ? `vs ${runB.total.low1pctFps.toFixed(2)}` : "Frame pacing floor"}
        />
        <KpiTile
          label="Median Frame Time"
          value={kpi.medianMs != null ? `${kpi.medianMs.toFixed(2)} ms` : "—"}
          delta={kpi.medianDeltaMs != null ? fmtSigned(kpi.medianDeltaMs, 2, " ms") : null}
          positive={kpi.medianDeltaMs != null ? kpi.medianDeltaMs <= 0 : undefined}
          sub={runB?.total ? `vs ${runB.total.medianMs.toFixed(2)} ms` : "Lower is faster"}
        />
        <KpiTile
          label="P99 Frame Time"
          value={kpi.p99Ms != null ? `${kpi.p99Ms.toFixed(2)} ms` : "—"}
          delta={kpi.p99DeltaMs != null ? fmtSigned(kpi.p99DeltaMs, 2, " ms") : null}
          positive={kpi.p99DeltaMs != null ? kpi.p99DeltaMs <= 0 : undefined}
          sub={runB?.total ? `vs ${runB.total.p99Ms.toFixed(2)} ms` : "Tail stutter metric"}
        />
      </section>

      {/* Empty State vs Pure-SVG Frame-Time Chart + Comparative Zone Table */}
      {!runA ? (
        <section className="l-card px-6 py-12 flex flex-col items-center text-center gap-2">
          <Route size={28} style={{ color: "var(--text-faint)" }} />
          <div className="font-semibold text-[15px]">No benchmark reports found</div>
          <p className="text-[12.5px] max-w-md" style={{ color: "var(--text-muted)" }}>
            Run a benchmark above to generate a Step 4A <code className="mono-sm">schema_version: 1</code> JSON report under <code className="mono-sm">logs/bench-results/</code>, or drop existing report JSONs there and click Refresh.
          </p>
        </section>
      ) : (
        <>
          {/* Pure-SVG Zone Frame-Time Chart (16.67ms & 33.33ms reference lines + baseline overlay) */}
          <section className="l-card p-4 flex flex-col gap-2">
            <div className="flex items-center justify-between gap-3 flex-wrap">
              <div>
                <h2 className="font-semibold text-[14px]">Zone Frame-Time Profile (ms)</h2>
                <p className="text-[11.5px]" style={{ color: "var(--text-muted)" }}>
                  Lower is better · dashed horizontal guides mark 60 FPS (16.67 ms) and 30 FPS (33.33 ms)
                </p>
              </div>
              <div className="flex items-center gap-3 mono-sm text-[11px]" style={{ color: "var(--text-muted)" }}>
                <span className="inline-flex items-center gap-1.5">
                  <span className="w-2.5 h-2.5 rounded-sm" style={{ background: "var(--accent)" }} /> Run A Median
                </span>
                <span className="inline-flex items-center gap-1.5">
                  <span className="w-2.5 h-0.5" style={{ background: "var(--danger)" }} /> Run A P99
                </span>
                {runB && (
                  <span className="inline-flex items-center gap-1.5">
                    <span className="w-2.5 h-2.5 rounded-sm" style={{ background: "rgba(157,162,182,0.45)" }} /> Baseline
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
                <tbody className="divide-y" style={{ borderColor: "var(--border-subtle)" }}>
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
