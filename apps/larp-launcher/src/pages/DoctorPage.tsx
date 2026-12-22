import { openIncident } from "../components/IncidentDialog";
import { useCallback, useEffect, useState } from "react";
import {
  Activity,
  AlertTriangle,
  ArrowRight,
  Bug,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  FileArchive,
  HelpCircle,
  MonitorDown,
  Package,
  RefreshCw,
  ShieldAlert,
  Sparkles,
  Trash2,
  Wrench,
  XCircle,
  Zap,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type DoctorReport } from "../ipc-contract";
import { errText, fmtBytes, fmtMib } from "../lib/format";
import type { UiTranslateFn } from "../lib/i18n";
import { Card } from "../components/ui";

function severityBadge(sev: string, uiT: UiTranslateFn) {
  if (sev === "ok")
    return (
      <span className="l-badge" style={{ color: "var(--ok)", borderColor: "var(--ok)" }}>
        <CheckCircle2 size={12} /> {uiT("common.ok")}
      </span>
    );
  if (sev === "warn")
    return (
      <span className="l-badge" style={{ color: "var(--warn)", borderColor: "var(--warn)" }}>
        <AlertTriangle size={12} /> {uiT("common.warning")}
      </span>
    );
  if (sev === "problem")
    return (
      <span className="l-badge" style={{ color: "var(--danger)", borderColor: "var(--danger)" }}>
        <XCircle size={12} /> {uiT("common.problem")}
      </span>
    );
  return (
    <span className="l-badge">
      <HelpCircle size={12} /> {uiT("common.unknown")}
    </span>
  );
}

function formatDoctorAction(action: string, uiT: UiTranslateFn): string {
  switch (action) {
    case "fix_nv_profile":
      return uiT("doctor.actionFixNvProfile");
    case "enable_dev_mode":
      return uiT("doctor.actionEnableDevMode");
    default:
      return action;
  }
}

function isPathOrSdkCheck(id: string, title: string): boolean {
  const hay = `${id} ${title}`.toLowerCase();
  return (
    hay.includes("agility") ||
    hay.includes("d3d12") ||
    hay.includes("larp") ||
    hay.includes("path") ||
    hay.includes("game") ||
    hay.includes("cache") ||
    hay.includes("sdk") ||
    hay.includes("dll") ||
    hay.includes("dittosr")
  );
}

export default function DoctorPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [report, setReport] = useState<DoctorReport | null>(() => ctx.doctor);
  const [busy, setBusy] = useState(false);
  const [diagOut, setDiagOut] = useState<string | null>(null);
  const [advOpen, setAdvOpen] = useState(false);
  const [confirmCleanCache, setConfirmCleanCache] = useState(false);
  const [cleaningCache, setCleaningCache] = useState(false);
  const [pruningCache, setPruningCache] = useState(false);

  const run = useCallback(async () => {
    setBusy(true);
    try {
      const r = await ctx.refreshDoctor();
      if (r) setReport(r);
      else setReport(await ipc.doctorRun());
    } catch (e) {
      ctx.notify(ctx.uiT("doctor.failed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void run();
  }, [run]);

  const enableDevMode = async () => {
    setBusy(true);
    try {
      const r = await ipc.enableDevMode();
      ctx.notify(r.message);
      setDiagOut(r.message);
      await run();
    } catch (e) {
      ctx.notify(uiT("doctor.enableDevModeFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  const fixHeap = async () => {
    setBusy(true);
    try {
      const r = await ipc.fixNvProfile(2048);
      ctx.notify(r.message);
      setDiagOut(r.message);
      await run();
    } catch (e) {
      ctx.notify(uiT("doctor.nvHeapFixFailed", { error: errText(e) }));
    } finally {
      setBusy(false);
    }
  };

  const diag = async (label: string, fn: () => Promise<string>) => {
    setDiagOut(uiT("doctor.diagRunning", { label }));
    try {
      const out = await fn();
      setDiagOut(`${label}: ${out}`);
      ctx.notify(uiT("doctor.diagFinished", { label }));
    } catch (e) {
      setDiagOut(uiT("doctor.diagFailed", { label, error: errText(e) }));
    }
  };

  const copyTesterReport = async () => {
    setDiagOut(uiT("doctor.generatingReport"));
    try {
      const md = await ipc.buildTesterReport();
      let copied = false;
      try {
        await navigator.clipboard.writeText(md);
        copied = true;
      } catch {
        copied = false;
      }
      setDiagOut(md);
      ctx.notify(copied ? uiT("doctor.reportCopied") : uiT("doctor.reportManualCopy"));
    } catch (e) {
      const msg = uiT("doctor.reportFailed", { error: errText(e) });
      setDiagOut(msg);
      ctx.notify(msg);
    }
  };

  const handlePruneOldCache = async () => {
    if (pruningCache || cleaningCache || ctx.running || ctx.warming || ctx.benching || ctx.starting) return;
    setPruningCache(true);
    try {
      const res = await ipc.pruneOldCache();
      await ctx.refreshCache();
      const msg =
        res.removedFiles === 0
          ? "No stale driver cache entries to prune."
          : `Pruned ${fmtBytes(res.freedBytes)} (${res.removedFiles.toLocaleString()} stale files). Active cache kept — no re-warm needed.`;
      setDiagOut(msg);
      ctx.notify(msg);
    } catch (e) {
      ctx.notify(errText(e));
    } finally {
      setPruningCache(false);
    }
  };

  const handleCleanCache = async () => {
    if (cleaningCache || pruningCache || ctx.running || ctx.warming || ctx.benching || ctx.starting) return;
    setCleaningCache(true);
    try {
      const res = await ipc.cleanCompiledCache();
      setConfirmCleanCache(false);
      await ctx.refreshCache();
      const msg =
        res.removedFiles === 0
          ? "Cache is already clean. Discovery lists kept."
          : `Freed ${fmtBytes(res.freedBytes)} (${res.removedFiles.toLocaleString()} files). Discovery lists kept — click Warm Shaders to rebuild cleanly.`;
      setDiagOut(msg);
      ctx.notify(msg);
    } catch (e) {
      ctx.notify(errText(e));
    } finally {
      setCleaningCache(false);
    }
  };

  const hw = report?.hardware ?? ctx.hardware;
  const hwLoading = !hw && (busy || ctx.extrasStatus.hardware === "loading");
  const staleBytes = ctx.cacheInfo?.staleBytes ?? 0;
  const staleFiles = ctx.cacheInfo?.staleFiles ?? 0;
  const cacheLocked = ctx.running || ctx.warming || ctx.benching || ctx.starting;

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-start justify-between gap-3 flex-wrap">
        <div>
          <h1 className="text-[22px] font-bold tracking-tight">System Check</h1>
          <p className="text-[12.5px] mt-0.5" style={{ color: "var(--text-muted)" }}>
            {uiT("doctor.subtitle")}
          </p>
        </div>
        <div className="flex items-center gap-2 flex-wrap">
          <button type="button" className="l-btn" onClick={() => ctx.setWizardOpen(true)}>
            <Wrench size={14} /> Re-open Setup Wizard
          </button>
          <button
            type="button"
            className="l-btn"
            onClick={() => openIncident(Boolean(ctx.crashDiagnosis))}
          >
            <MonitorDown size={14} /> Fix or report a problem
          </button>
          <button
            type="button"
            className="l-btn"
            onClick={() => openIncident(Boolean(ctx.crashDiagnosis))}
          >
            <FileArchive size={14} /> Export Logs ZIP
          </button>
          <button
            type="button"
            className="l-btn"
            style={
              staleBytes > 0
                ? {
                    borderColor: "var(--warn-line, var(--warn))",
                    color: "var(--warn)",
                    background: "color-mix(in srgb, var(--warn) 10%, transparent)",
                  }
                : undefined
            }
            disabled={pruningCache || cleaningCache || cacheLocked || staleBytes === 0}
            title={
              staleBytes > 0
                ? `Safely remove ${staleFiles.toLocaleString()} stale old-driver cache files (${fmtBytes(staleBytes)}) without re-warming`
                : "No stale old-driver cache detected"
            }
            onClick={() => void handlePruneOldCache()}
          >
            <Sparkles size={14} />{" "}
            {pruningCache
              ? "Pruning…"
              : staleBytes > 0
                ? `Prune Old Cache (${fmtBytes(staleBytes)})`
                : "Prune Old Cache"}
          </button>
          <button
            type="button"
            className="l-btn"
            style={{
              borderColor: "var(--danger-line, var(--warn))",
              color: "var(--danger)",
              background: "color-mix(in srgb, var(--danger) 8%, transparent)",
            }}
            disabled={cleaningCache || pruningCache || cacheLocked || !ctx.cacheInfo?.cache?.exists}
            title="Delete compiled shaders/blobs and warm-bad.txt while keeping saves and discovery lists"
            onClick={() => setConfirmCleanCache(true)}
          >
            <Trash2 size={14} /> Clean Cache
          </button>
          <button
            type="button"
            className="l-btn"
            onClick={() => void copyTesterReport()}
          >
            <Copy size={14} /> {uiT("doctor.copyTesterReport")}
          </button>
          <button type="button" className="l-btn l-btn-primary" disabled={busy} onClick={() => void run()}>
            <RefreshCw size={14} /> Re-run Check
          </button>
        </div>
      </div>

      {confirmCleanCache && (
        <div
          className="l-card-2 px-3.5 py-2.5 flex items-center justify-between gap-3 flex-wrap"
          style={{ borderColor: "var(--danger-line, var(--warn))" }}
        >
          <span className="text-[12px] leading-snug" style={{ color: "var(--warn)" }}>
            Clean Cache deletes compiled shaders, pipeline blobs, and warm-bad.txt. Saves and discovery lists are kept.
          </span>
          <div className="flex items-center gap-2">
            <button
              type="button"
              className="l-btn !min-h-[28px] !px-2.5 text-[12px] font-medium"
              style={{ borderColor: "var(--danger-line)", color: "var(--danger)" }}
              disabled={cleaningCache || pruningCache || cacheLocked}
              onClick={() => void handleCleanCache()}
            >
              {cleaningCache ? "Cleaning…" : "Confirm Clean"}
            </button>
            <button
              type="button"
              className="l-btn !min-h-[28px] !px-2.5 text-[12px]"
              disabled={cleaningCache}
              onClick={() => setConfirmCleanCache(false)}
            >
              Cancel
            </button>
          </div>
        </div>
      )}

      {!advOpen && diagOut && (
        <pre
          className="tnum text-xs p-3 rounded whitespace-pre-wrap break-all overflow-x-auto"
          style={{ background: "var(--bg-card-2)", border: "1px solid var(--border)", color: "var(--text-muted)" }}
        >
          {diagOut}
        </pre>
      )}

      <div
        className="l-card-2 px-3.5 py-2.5 text-[12px] leading-relaxed"
        style={{ color: "var(--text-muted)" }}
      >
        <span className="font-semibold" style={{ color: "var(--text-primary)" }}>
          Hardware Note:
        </span>{" "}
        Primary validation targets Intel Arc Battlemage (B580 / B570), plus Windows Intel Arc Alchemist (A770 / A750 / A580 — Lite RT auto-enabled on 8 GB discrete cards) and Lunar Lake (130V) support. Keep shaders pre-compiled and verify VRAM headroom before launching.
      </div>

      <Card title={uiT("doctor.checksTitle")} subtitle={uiT("doctor.checksSub")}>
        {report ? (
          <div className="flex flex-col">
            {report.checks.map((c) => {
              const showConfigurePath = c.severity !== "ok" && isPathOrSdkCheck(c.id, c.title);
              return (
                <div
                  key={c.id}
                  className="flex items-start justify-between gap-4 py-2.5 border-b last:border-b-0 flex-wrap"
                  style={{ borderColor: "var(--border)" }}
                >
                  <div className="min-w-[240px] flex-1">
                    <div className="font-semibold text-[13px]">{c.title}</div>
                    <p className="text-xs mt-1 leading-snug" style={{ color: "var(--text-muted)" }}>
                      {c.detail}
                      {c.action ? (
                        <span className="block mt-0.5">
                          {uiT("doctor.suggested", { action: formatDoctorAction(c.action, uiT) })}
                        </span>
                      ) : null}
                    </p>
                  </div>
                  <div className="flex items-center gap-2 flex-none justify-end min-w-[110px]">
                    {c.id === "dev_mode" && !report.devModeEnabled && (
                      <button type="button" className="l-btn l-btn-primary !min-h-[28px] text-xs" disabled={busy} onClick={() => void enableDevMode()}>
                        <Wrench size={13} /> {uiT("doctor.enableDevMode")}
                      </button>
                    )}
                    {c.id === "nv_shader_heap" && hw?.vendor === "nvidia" && (
                      <button type="button" className="l-btn l-btn-primary !min-h-[28px] text-xs" disabled={busy} onClick={() => void fixHeap()}>
                        <Wrench size={13} /> {uiT("doctor.set2048Mb")}
                      </button>
                    )}
                    {showConfigurePath && (
                      <button
                        type="button"
                        className="l-btn !min-h-[28px] text-xs"
                        onClick={() => ctx.jumpTo("paths", "play", "start")}
                      >
                        Configure Path <ArrowRight size={12} />
                      </button>
                    )}
                    {severityBadge(c.severity, uiT)}
                  </div>
                </div>
              );
            })}
            {report.proxyDllsFound.length > 0 && (
              <p className="text-xs mt-2 tnum" style={{ color: "var(--text-muted)" }}>
                {uiT("doctor.proxyDllsFound", { list: report.proxyDllsFound.join(", ") })}
              </p>
            )}
          </div>
        ) : (
          <p className="text-sm" style={{ color: "var(--text-muted)" }}>
            {busy ? uiT("doctor.runningChecks") : uiT("doctor.noReportYet")}
          </p>
        )}
      </Card>

      <Card title={<span className="flex items-center gap-2"><Cpu size={17} /> {uiT("doctor.hardwareTitle")}</span>}>
        {hw ? (
          <dl className="grid grid-cols-2 md:grid-cols-3 gap-x-6 gap-y-3 text-sm">
            <Field label={uiT("doctor.fieldGpu")} value={hw.gpuName ?? uiT("common.unknown")} />
            <Field
              label={uiT("doctor.fieldVendorDevice")}
              value={`${hw.vendor} · 0x${hw.vendorId.toString(16).toUpperCase().padStart(4, "0")} / 0x${hw.deviceId.toString(16).toUpperCase().padStart(4, "0")}`}
            />
            <Field label={uiT("doctor.fieldVram")} value={fmtMib(hw.vramMb)} />
            <Field label={uiT("doctor.fieldDriver")} value={hw.driverVersion || "—"} />
            <Field label="D3D12 GPU Upload Heap" value={hw.rebarStatus || "—"} />
            <Field label={uiT("doctor.fieldPowerPlan")} value={report?.powerPlanName ?? "—"} />
            <Field label={uiT("doctor.fieldRamCommit")} value={`${fmtMib(hw.totalRamMb)} / ${fmtMib(hw.commitLimitMb)}`} />
            <Field label={uiT("doctor.fieldCpuCores")} value={String(hw.logicalCores)} />
            <Field label={uiT("doctor.fieldOs")} value={hw.osVersion || "—"} />
          </dl>
        ) : hwLoading ? (
          <div className="flex flex-col gap-2 py-1" aria-busy="true">
            <span className="l-skeleton h-4 w-64 max-w-full" aria-hidden="true" />
            <span className="l-skeleton h-4 w-48 max-w-full" aria-hidden="true" />
            <p className="text-xs mt-0.5" style={{ color: "var(--text-muted)" }}>
              {uiT("doctor.scanningHardware")}
            </p>
          </div>
        ) : (
          <p className="text-sm" style={{ color: "var(--text-muted)" }}>
            {uiT("doctor.noHardwareReport")}
          </p>
        )}
      </Card>

      <section className="l-card p-4">
        <button
          type="button"
          className="w-full flex items-center justify-between gap-3 text-left"
          onClick={() => setAdvOpen((o) => !o)}
          aria-expanded={advOpen}
        >
          <span className="flex items-center gap-2">
            {advOpen ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
            <span>
              <span className="font-bold text-[15px]">{uiT("doctor.advancedTitle")}</span>
              <span className="block text-xs mt-0.5" style={{ color: "var(--text-muted)" }}>
                {uiT("doctor.advancedSub")}
              </span>
            </span>
          </span>
          <span className="l-btn !min-h-[28px]">{advOpen ? uiT("common.collapse") : uiT("common.expand")}</span>
        </button>

        {advOpen && (
          <div className="mt-4 flex flex-col gap-4">
            <Card title={uiT("doctor.diagTitle")} subtitle={uiT("doctor.diagSub")}>
        <div className="flex gap-2 flex-wrap">
          <button
            type="button"
            className="l-btn"
            disabled={ctx.disabled}
            title={uiT("play.cardTimesOverheadWarn")}
            onClick={() =>
              void diag(uiT("doctor.diagProfileLabel"), async () => {
                const ok = await ctx.startGame("cardTimes");
                if (!ok) throw new Error("launch failed");
                return uiT("doctor.diagProfileLaunched");
              })
            }
          >
            <Activity size={14} /> {uiT("doctor.profileRunBtn")}
          </button>
          <button
            type="button"
            className="l-btn"
            disabled={ctx.disabled}
            onClick={() =>
              void diag(uiT("doctor.diagDredLabel"), async () => {
                const ok = await ctx.startGame("debugDred30s");
                if (!ok) throw new Error("launch failed");
                return uiT("doctor.diagDredLaunched");
              })
            }
          >
            <Bug size={14} /> {uiT("doctor.debugDredBtn")}
          </button>
          <button
            type="button"
            className="l-btn l-btn-primary"
            onClick={() => openIncident(Boolean(ctx.crashDiagnosis))}
          >
            <Package size={14} /> {uiT("doctor.exportTesterBundle")}
          </button>
          {Boolean(ctx.resolved?.presentmonExe) && (
            <button
              type="button"
              className="l-btn"
              disabled={ctx.warming || ctx.starting}
              onClick={() =>
                void diag("PresentMon", async () => {
                  const r = await ipc.startPresentmonCapture();
                  return uiT("doctor.diagPresentmonCapture", { csv: r.outputCsv });
                })
              }
            >
              <Zap size={14} /> {uiT("doctor.presentmonBtn")}
            </button>
          )}
        </div>
        {diagOut && (
          <pre
            className="tnum text-xs mt-3 p-3 rounded whitespace-pre-wrap break-all overflow-x-auto"
            style={{ background: "var(--bg-card-2)", border: "1px solid var(--border)", color: "var(--text-muted)" }}
          >
            {diagOut}
          </pre>
        )}
      </Card>

      <Card
        title={<span className="flex items-center gap-2"><ShieldAlert size={17} style={{ color: "var(--danger)" }} /> {uiT("doctor.guardrailsTitle")}</span>}
        subtitle={uiT("doctor.guardrailsSub")}
      >
        <ul className="text-sm flex flex-col gap-1.5 list-disc pl-5">
          <li>
            <span className="tnum font-semibold">LIST_CUT &gt; 192</span> — {uiT("doctor.guardrailListCut")}
          </li>
          <li>
            <span className="tnum font-semibold">UAV_ORDER=1</span> — {uiT("doctor.guardrailUavOrder")}
          </li>
          <li>
            <span className="tnum font-semibold">NO_LIVE_QUADS=all</span> — {uiT("doctor.guardrailNoLiveQuads")}
          </li>
          <li>
            <span className="tnum font-semibold">FAST_FP</span> — {uiT("doctor.guardrailFastFp")}
          </li>
          <li>
            <span className="tnum font-semibold">LARP_DISPATCH_OVERLAP=1 (All)</span> — {uiT("doctor.guardrailDispatchOverlap")}
          </li>
          <li>
            <span className="tnum font-semibold">keep_graphics_pipelines = on</span> — {uiT("doctor.guardrailKeepGfxPipelines")}
          </li>
          <li>
            <span className="tnum font-semibold">LARP_RT=off</span> — {uiT("doctor.guardrailRtOff")}
          </li>
        </ul>
        <p className="text-xs mt-3" style={{ color: "var(--text-muted)" }}>
          {uiT("doctor.guardrailDredNote")}
        </p>
      </Card>
          </div>
        )}
      </section>
    </div>
  );
}

function Field({ label, value }: { label: string; value: string }) {
  return (
    <div>
      <dt className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{label}</dt>
      <dd className="font-semibold mt-0.5 tnum break-all">{value}</dd>
    </div>
  );
}
