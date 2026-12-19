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
  HelpCircle,
  MonitorDown,
  Package,
  RefreshCw,
  ShieldAlert,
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
  const [report, setReport] = useState<DoctorReport | null>(null);
  const [busy, setBusy] = useState(false);
  const [diagOut, setDiagOut] = useState<string | null>(null);
  const [advOpen, setAdvOpen] = useState(false);

  const run = useCallback(async () => {
    setBusy(true);
    try {
      const r = await ipc.doctorRun();
      setReport(r);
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

  const exportTesterBundle = async () => {
    setDiagOut(uiT("doctor.buildingBundle"));
    try {
      const r = await ipc.exportTesterBundle();
      const summary = [
        uiT("doctor.bundleArchive", { path: r.archivePath }),
        uiT("doctor.bundleSize", { size: fmtBytes(r.sizeBytes), bytes: r.sizeBytes.toLocaleString() }),
        uiT("doctor.bundleFiles", { count: r.includedFiles.length, list: r.includedFiles.join(", ") }),
      ].join("\n");
      setDiagOut(summary);
      ctx.notify(uiT("doctor.bundleExported", { size: fmtBytes(r.sizeBytes) }));
    } catch (e) {
      const msg = uiT("doctor.bundleFailed", { error: errText(e) });
      setDiagOut(msg);
      ctx.notify(msg);
    }
  };

  const hw = report?.hardware ?? ctx.hardware;
  const hwLoading = !hw && (busy || ctx.extrasStatus.hardware === "loading");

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
            onClick={() =>
              void diag(uiT("doctor.diagBundleLogsLabel"), async () => {
                const r = await ipc.runZipLogs();
                return r.archivePath
                  ? uiT("doctor.diagZipLogsPath", { path: r.archivePath, code: r.exitCode ?? "?" })
                  : uiT("doctor.diagZipLogsOut", { code: r.exitCode ?? "?", output: r.output });
              })
            }
          >
            <MonitorDown size={14} /> Save Logs
          </button>
          <button type="button" className="l-btn l-btn-primary" disabled={busy} onClick={() => void run()}>
            <RefreshCw size={14} /> Check my PC
          </button>
        </div>
      </div>

      <div
        className="l-card-2 px-3.5 py-2.5 text-[12px] leading-relaxed"
        style={{ color: "var(--text-muted)" }}
      >
        <span className="font-semibold" style={{ color: "var(--text-primary)" }}>
          Hardware Note:
        </span>{" "}
        Primary validation targets Intel Arc Battlemage (Xe2-HPG, 12 GB B580). Windows Intel Alchemist (Xe-HPG) support is experimental — keep shaders pre-compiled and verify VRAM headroom before launching.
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
            <Field label={uiT("doctor.fieldRebar")} value={hw.rebarStatus || "—"} />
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
            className="l-btn l-btn-primary"
            onClick={() => void copyTesterReport()}
          >
            <Copy size={14} /> {uiT("doctor.copyTesterReport")}
          </button>
          <button
            type="button"
            className="l-btn l-btn-primary"
            onClick={() => void exportTesterBundle()}
          >
            <Package size={14} /> {uiT("doctor.exportTesterBundle")}
          </button>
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
            className="l-btn"
            disabled={ctx.warming || ctx.starting || !ctx.resolved?.presentmonExe}
            onClick={() =>
              void diag("PresentMon", async () => {
                const r = await ipc.startPresentmonCapture();
                return uiT("doctor.diagPresentmonCapture", { pid: r.pid, csv: r.outputCsv });
              })
            }
          >
            <Zap size={14} /> {uiT("doctor.presentmonBtn")}
          </button>
          <button
            type="button"
            className="l-btn"
            onClick={() =>
              void diag(uiT("doctor.diagBundleLogsLabel"), async () => {
                const r = await ipc.runZipLogs();
                return r.archivePath
                  ? uiT("doctor.diagZipLogsPath", { path: r.archivePath, code: r.exitCode ?? "?" })
                  : uiT("doctor.diagZipLogsOut", { code: r.exitCode ?? "?", output: r.output });
              })
            }
          >
            <MonitorDown size={14} /> {uiT("doctor.bundleLogsBtn")}
          </button>
          <button
            type="button"
            className="l-btn"
            onClick={() =>
              void diag("larp recommend", async () => {
                const r = await ipc.runLarpRecommend();
                return `${uiT("doctor.diagExit", { code: r.exitCode ?? "?" })}${r.output ? `: ${r.output.slice(0, 300)}` : ""}`;
              })
            }
          >
            <Wrench size={14} /> {uiT("doctor.runRecommendBtn")}
          </button>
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
