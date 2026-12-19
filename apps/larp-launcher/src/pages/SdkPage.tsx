import { useEffect, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  ArrowUpRight,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  ExternalLink,
  Flame,
  FolderOpen,
  Info,
  RefreshCw,
  Upload,
  XCircle,
} from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type OpenFolderKind, type SdkOfficialLink, type SdkScanResult, type SdkVendor } from "../ipc-contract";
import { errText, fmtBytes } from "../lib/format";
import { WarmProgressCard } from "../components/WarmProgressCard";
import { WarmSpeedSelect, resolveWarmJobs, type WarmSpeedId } from "../components/WarmSpeedSelect";

type BadgeTone = "ok" | "warn" | "neutral";

interface VendorMeta {
  id: SdkVendor;
  title: string;
  subtitle: string;
  folderKind: OpenFolderKind;
  officialLink?: SdkOfficialLink;
  extraLink?: { label: string; link: SdkOfficialLink };
  note?: string;
  readyText: (s: SdkScanResult) => string;
  tone: (s: SdkScanResult) => BadgeTone;
}

const VENDORS: VendorMeta[] = [
  {
    id: "intelXess",
    title: "Intel XeSS 2.0 · XeSS-FG · XeLL",
    subtitle: "bin\\xess\\ — libxess.dll, libxess_fg.dll, libxell.dll",
    folderKind: "xess",
    officialLink: "intelXess",
    readyText: (s) =>
      `SR ${s.xessSrReady ? "Ready" : "Missing"} · FG ${s.xessFgReady ? "Ready" : "Missing"}`,
    tone: (s) =>
      s.xessSrReady && s.xessFgReady ? "ok" : s.xessSrReady || s.xessFgReady ? "warn" : "neutral",
  },
  {
    id: "amdFsr",
    title: "AMD FidelityFX FSR (3.1 / 4)",
    subtitle: "bin\\fsr\\ — modular or monolithic FidelityFX DX12 DLLs",
    folderKind: "fsr",
    officialLink: "amdFsr",
    readyText: (s) => (s.fsrReady ? "FSR Ready" : "Missing"),
    tone: (s) => (s.fsrReady ? "ok" : "neutral"),
  },
  {
    id: "dittoSr",
    title: "DittoSR (Optional Slot)",
    subtitle: "bin\\dittosr\\ — user-supplied amd_fidelityfx_dx12.dll + dittosr.ini",
    folderKind: "dittoSr",
    note: "Isolated from bin\\fsr\\. Non-executing SHA-256 and PE version inspection only — zero proprietary DLLs are bundled with Battlemage Unified.",
    readyText: (s) => (s.dittoSrReady ? "Ready" : "Not Installed"),
    tone: (s) => (s.dittoSrReady ? "ok" : "neutral"),
  },
  {
    id: "nvidiaDlss",
    title: "NVIDIA DLSS / Streamline",
    subtitle: "bin\\dlss\\ & bin\\streamline\\ — nvngx_dlss*.dll and sl.*.dll",
    folderKind: "dlss",
    officialLink: "nvidiaDlss",
    extraLink: { label: "Streamline Releases", link: "nvidiaStreamline" },
    readyText: (s) =>
      `SR ${s.dlssSrReady ? "Ready" : "Missing"} · FG ${s.dlssFgReady ? "Ready" : "Missing"}`,
    tone: (s) =>
      s.dlssSrReady && s.dlssFgReady ? "ok" : s.dlssSrReady || s.dlssFgReady ? "warn" : "neutral",
  },
];

function badgeStyle(tone: BadgeTone) {
  if (tone === "ok") return { color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" };
  if (tone === "warn") return { color: "var(--warn)", borderColor: "var(--warn-line)", background: "var(--warn-soft)" };
  return { color: "var(--text-muted)", borderColor: "var(--border-default)", background: "var(--bg-high)" };
}

const FOLDERS: { kind: OpenFolderKind; label: string }[] = [
  { kind: "cache", label: "Shader Cache" },
  { kind: "data", label: "Data" },
  { kind: "logs", label: "Logs" },
  { kind: "snapshots", label: "Snapshots" },
  { kind: "saves", label: "Saves" },
  { kind: "game", label: "Game Folder" },
];

export default function SdkPage() {
  const ctx = useLauncher();
  const [warmSpeed, setWarmSpeed] = useState<WarmSpeedId>("auto");
  const isIntel = ctx.hardware?.vendor === "intel";
  const [openVendors, setOpenVendors] = useState<Record<SdkVendor, boolean>>({
    intelXess: isIntel || !ctx.hardware,
    amdFsr: ctx.hardware?.vendor === "amd",
    dittoSr: true,
    nvidiaDlss: ctx.hardware?.vendor === "nvidia",
  });

  useEffect(() => {
    void ctx.refreshSdk();
    void ctx.refreshCache();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!ctx.hardware) return;
    setOpenVendors((prev) => ({
      ...prev,
      intelXess: prev.intelXess || ctx.hardware?.vendor === "intel",
      amdFsr: prev.amdFsr || ctx.hardware?.vendor === "amd",
      nvidiaDlss: prev.nvidiaDlss || ctx.hardware?.vendor === "nvidia",
    }));
  }, [ctx.hardware]);

  const importFolder = async (vendor: SdkVendor) => {
    try {
      const picked = await openDialog({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      const r = await ipc.sdkImportFolder(vendor, picked);
      ctx.notify(
        r.skipped.length
          ? `Imported ${r.imported.length} file(s) to ${r.destDir} (skipped ${r.skipped.length}).`
          : `Imported ${r.imported.length} file(s) to ${r.destDir}.`,
      );
      const ok = await ctx.refreshSdk();
      if (ok) await ctx.refreshRecommended();
    } catch (e) {
      ctx.notify(`Import failed: ${errText(e)}`);
    }
  };

  const openOfficial = async (link: SdkOfficialLink) => {
    try {
      const url = await ipc.sdkOpenOfficialPage(link);
      ctx.notify(`Opened ${url}`);
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const openFolder = async (kind: OpenFolderKind) => {
    try {
      await ipc.openFolder(kind);
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const copySha = async (sha: string) => {
    try {
      await navigator.clipboard.writeText(sha);
      ctx.notify("Copied SHA-256 hash.");
    } catch {
      ctx.notify("Clipboard unavailable.");
    }
  };

  const allDlls = ctx.sdkScan?.dlls ?? [];
  const hasModularFsr = allDlls.some(
    (d) => d.vendor === "amdFsr" && d.name === "amd_fidelityfx_loader_dx12.dll" && d.found,
  );
  const keepPipesOn = (ctx.snap?.layer.keep_graphics_pipelines ?? "off").toLowerCase() === "on";

  return (
    <div className="flex flex-col gap-4 max-w-[1280px]">
      <div className="flex items-start justify-between gap-3 flex-wrap">
        <div>
          <h1 className="text-[22px] font-bold tracking-tight">Graphics Tools</h1>
          <p className="text-[12.5px] mt-0.5" style={{ color: "var(--text-muted)" }}>
            Manage shader pipeline cache and user-supplied upscaler DLL slots (SHA-256 &amp; PE metadata checked offline).
          </p>
        </div>
        <button
          type="button"
          className="l-btn"
          onClick={async () => {
            const ok = await ctx.refreshSdk();
            ctx.notify(ok ? "Upscaler slots rescanned." : "Rescan failed.");
          }}
        >
          <RefreshCw size={14} /> Rescan Slots
        </button>
      </div>

      {/* Shader Pipeline Cache Card with clickable Keep Graphics Pipelines link */}
      <section className="l-card p-4 flex flex-col gap-3">
        <div className="flex items-start justify-between gap-3 flex-wrap">
          <div>
            <h2 className="font-semibold text-[15px]">Shader Pipeline Cache</h2>
            <p className="text-[12px] mt-0.5" style={{ color: "var(--text-muted)" }}>
              Offline warming prevents 3–5s live PSO compilation stalls.
            </p>
          </div>
          <div className="flex items-center gap-2 flex-wrap">
            <button
              type="button"
              onClick={() => ctx.jumpTo("keep_graphics_pipelines", "graphics", "setting")}
              className="l-btn !min-h-[30px] text-[12px]"
              title="Open Keep Graphics Pipelines setting in Graphics"
            >
              <span>Keep Graphics Pipelines</span>
              <span
                className="mono-sm px-1.5 py-px rounded text-[10.5px]"
                style={{
                  background: keepPipesOn ? "var(--warn-soft)" : "var(--ok-soft)",
                  color: keepPipesOn ? "var(--warn)" : "var(--ok)",
                }}
              >
                {keepPipesOn ? "ON" : "OFF"}
              </span>
              <ArrowUpRight size={13} />
            </button>
            <WarmSpeedSelect
              value={warmSpeed}
              onChange={setWarmSpeed}
              disabled={ctx.running || ctx.warming || !ctx.resolved?.larpExe}
              hardware={ctx.hardware}
              compact
            />
            <button
              type="button"
              className="l-btn l-btn-primary"
              disabled={ctx.running || ctx.warming || !ctx.resolved?.larpExe}
              onClick={() => void ctx.startWarm(undefined, resolveWarmJobs(warmSpeed, ctx.hardware))}
            >
              <Flame size={14} /> Pre-compile Shaders
            </button>
          </div>
        </div>

        {ctx.warmProgress && ctx.warmProgress.stage !== "idle" && <WarmProgressCard compact />}

        <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
          <div className="l-card-2 px-3.5 py-2.5">
            <div className="text-[10.5px] uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>Total Cache</div>
            <div className="mono-lg mt-0.5">{ctx.cacheInfo ? fmtBytes(ctx.cacheInfo.totalBytes) : "—"}</div>
          </div>
          <div className="l-card-2 px-3.5 py-2.5">
            <div className="text-[10.5px] uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>Pipeline Cache</div>
            <div className="mono-lg mt-0.5">
              {ctx.cacheInfo?.pipelineCache?.exists ? fmtBytes(ctx.cacheInfo.pipelineCache.totalBytes) : "—"}
            </div>
          </div>
          <div className="l-card-2 px-3.5 py-2.5 min-w-0">
            <div className="text-[10.5px] uppercase tracking-[0.06em]" style={{ color: "var(--text-faint)" }}>Directory</div>
            <div className="mono-sm text-[11px] mt-1 truncate" style={{ color: "var(--text-muted)" }} title={ctx.cacheInfo?.cache?.path ?? ""}>
              {ctx.cacheInfo?.cache?.path ?? "—"}
            </div>
          </div>
        </div>

        <div className="flex items-center gap-2 flex-wrap">
          {FOLDERS.map((f) => (
            <button key={f.kind} type="button" className="l-btn !min-h-[28px] text-[12px]" onClick={() => void openFolder(f.kind)}>
              <FolderOpen size={13} /> {f.label}
            </button>
          ))}
        </div>
      </section>

      {/* Collapsible Vendor DLL Sections */}
      <div className="flex flex-col gap-3">
        {VENDORS.map((v) => {
          const isOpen = openVendors[v.id];
          const dlls = allDlls.filter((d) => d.vendor === v.id);
          const tone = ctx.sdkScan ? v.tone(ctx.sdkScan) : "neutral";
          const isNvidiaOnIntel =
            v.id === "nvidiaDlss" &&
            isIntel &&
            Boolean(ctx.sdkScan && !ctx.sdkScan.dlssSrReady && !ctx.sdkScan.dlssFgReady);
          const badgeText = isNvidiaOnIntel
            ? "NVIDIA GPU Only"
            : ctx.sdkScan
              ? v.readyText(ctx.sdkScan)
              : "";
          const badgeTone: BadgeTone = isNvidiaOnIntel ? "neutral" : tone;
          return (
            <section key={v.id} className="l-card overflow-hidden">
              <div className="px-4 py-3 flex items-center justify-between gap-3 flex-wrap">
                <button
                  type="button"
                  aria-expanded={isOpen}
                  onClick={() => setOpenVendors((prev) => ({ ...prev, [v.id]: !prev[v.id] }))}
                  className="flex items-center gap-2.5 text-left min-w-0 flex-1 cursor-pointer"
                >
                  {isOpen ? <ChevronDown size={15} /> : <ChevronRight size={15} />}
                  <div className="min-w-0">
                    <div className="flex items-center gap-2 flex-wrap">
                      <span className="font-semibold text-[14px]">{v.title}</span>
                      {ctx.sdkScan && (
                        <span className="l-badge" style={badgeStyle(badgeTone)}>
                          {badgeText}
                        </span>
                      )}
                    </div>
                    <div className="mono-sm text-[11px] truncate" style={{ color: "var(--text-muted)" }}>
                      {v.subtitle}
                    </div>
                  </div>
                </button>
                <div className="flex items-center gap-2 flex-wrap flex-none">
                  <button
                    type="button"
                    className="l-btn !min-h-[28px] text-[12px]"
                    disabled={ctx.disabled}
                    onClick={() => void importFolder(v.id)}
                  >
                    <Upload size={13} /> Import Folder
                  </button>
                  <button
                    type="button"
                    className="l-btn !min-h-[28px] text-[12px]"
                    onClick={() => void openFolder(v.folderKind)}
                  >
                    <FolderOpen size={13} /> Open
                  </button>
                  {v.officialLink && (
                    <button
                      type="button"
                      className="l-btn l-btn-ghost !min-h-[28px] text-[12px]"
                      onClick={() => void openOfficial(v.officialLink!)}
                    >
                      <ExternalLink size={13} /> Releases
                    </button>
                  )}
                  {v.extraLink && (
                    <button
                      type="button"
                      className="l-btn l-btn-ghost !min-h-[28px] text-[12px]"
                      onClick={() => void openOfficial(v.extraLink!.link)}
                    >
                      <ExternalLink size={13} /> {v.extraLink.label}
                    </button>
                  )}
                </div>
              </div>

              {isOpen && (
                <div
                  className="px-4 pb-3.5 pt-2 flex flex-col gap-2"
                  style={{ borderTop: "var(--border-width) solid var(--border-subtle)" }}
                >
                  {v.note && (
                    <p className="text-[12px] px-3 py-2 rounded-md" style={{ background: "var(--bg-card-2)", color: "var(--text-muted)" }}>
                      {v.note}
                    </p>
                  )}
                  {dlls.length === 0 ? (
                    <p className="text-[12px]" style={{ color: "var(--text-muted)" }}>
                      {ctx.extrasStatus.sdk === "loading" ? "Scanning folders…" : "No files scanned yet."}
                    </p>
                  ) : (
                    <ul className="l-divide-y">
                      {dlls.map((d) => {
                        const isOptionalLegacy =
                          v.id === "amdFsr" && d.name === "amd_fidelityfx_dx12.dll" && hasModularFsr;
                        return (
                          <li key={`${d.vendor}:${d.name}`} className="py-2 flex items-start justify-between gap-3 flex-wrap">
                            <div className="min-w-0">
                              <div className="flex items-center gap-2 flex-wrap">
                                {d.found ? (
                                  <CheckCircle2 size={14} style={{ color: "var(--ok)" }} />
                                ) : isOptionalLegacy ? (
                                  <Info size={14} style={{ color: "var(--text-muted)" }} />
                                ) : (
                                  <XCircle size={14} style={{ color: "var(--text-faint)" }} />
                                )}
                                <span className="mono-sm font-semibold">{d.name}</span>
                                <span className="l-badge text-[10px]" style={badgeStyle(d.found ? "ok" : "neutral")}>
                                  {d.found ? "Found" : isOptionalLegacy ? "Optional" : "Missing"}
                                </span>
                                {d.fileVersion && <span className="l-badge mono-sm text-[10px]">v{d.fileVersion}</span>}
                              </div>
                              <div className="mono-sm text-[11px] mt-0.5 truncate" style={{ color: "var(--text-muted)" }}>
                                {d.path ?? "Not installed"}
                                {d.sizeBytes != null ? ` · ${fmtBytes(d.sizeBytes)}` : ""}
                              </div>
                            </div>
                            {d.sha256 && (
                              <button
                                type="button"
                                className="mono-sm text-[11px] inline-flex items-center gap-1 cursor-pointer hover:underline"
                                style={{ color: "var(--text-muted)" }}
                                onClick={() => void copySha(d.sha256!)}
                              >
                                {d.sha256.slice(0, 14)}… <Copy size={11} />
                              </button>
                            )}
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </div>
              )}
            </section>
          );
        })}
      </div>
    </div>
  );
}
