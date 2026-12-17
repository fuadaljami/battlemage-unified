import { useEffect, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { CheckCircle2, Copy, ExternalLink, Flame, FolderOpen, Info, RefreshCw, Upload, XCircle } from "lucide-react";
import { useLauncher } from "../context";
import { ipc, type OpenFolderKind, type SdkOfficialLink, type SdkScanResult, type SdkVendor } from "../ipc-contract";
import { errText, fmtBytes } from "../lib/format";
import type { UiKey, UiTranslateFn } from "../lib/i18n";
import { Card } from "../components/ui";
import { WarmProgressCard } from "../components/WarmProgressCard";
import { WarmSpeedSelect, resolveWarmJobs, type WarmSpeedId } from "../components/WarmSpeedSelect";

type BadgeTone = "ok" | "warn" | "neutral";

const VENDORS: {
  id: SdkVendor;
  titleKey: UiKey;
  subtitleKey: UiKey;
  readyText: (s: SdkScanResult, uiT: UiTranslateFn) => string;
  tone: (s: SdkScanResult) => BadgeTone;
}[] = [
  {
    id: "intelXess",
    titleKey: "sdk.vendorXessTitle",
    subtitleKey: "sdk.vendorXessSub",
    readyText: (s, uiT) =>
      `SR ${s.xessSrReady ? uiT("sdk.statusReady") : uiT("sdk.statusMissing")} · FG ${s.xessFgReady ? uiT("sdk.statusReady") : uiT("sdk.statusMissing")}`,
    tone: (s) => (s.xessSrReady && s.xessFgReady ? "ok" : s.xessSrReady || s.xessFgReady ? "warn" : "neutral"),
  },
  {
    id: "nvidiaDlss",
    titleKey: "sdk.vendorDlssTitle",
    subtitleKey: "sdk.vendorDlssSub",
    readyText: (s, uiT) =>
      `SR ${s.dlssSrReady ? uiT("sdk.statusReady") : uiT("sdk.statusMissing")} · FG ${s.dlssFgReady ? uiT("sdk.statusReady") : uiT("sdk.statusMissing")}`,
    tone: (s) => (s.dlssSrReady && s.dlssFgReady ? "ok" : s.dlssSrReady || s.dlssFgReady ? "warn" : "neutral"),
  },
  {
    id: "amdFsr",
    titleKey: "sdk.vendorFsrTitle",
    subtitleKey: "sdk.vendorFsrSub",
    readyText: (s, uiT) => `FSR ${s.fsrReady ? uiT("sdk.statusReady") : uiT("sdk.statusMissing")}`,
    tone: (s) => (s.fsrReady ? "ok" : "neutral"),
  },
];

function toneStyle(tone: BadgeTone): { color: string; borderColor: string } {
  if (tone === "ok") return { color: "var(--ok)", borderColor: "var(--ok)" };
  if (tone === "warn") return { color: "var(--warn)", borderColor: "var(--warn)" };
  return { color: "var(--text-muted)", borderColor: "var(--border-strong)" };
}

const FOLDERS: { kind: OpenFolderKind; labelKey: UiKey }[] = [
  { kind: "cache", labelKey: "sdk.folderCache" },
  { kind: "data", labelKey: "sdk.folderData" },
  { kind: "logs", labelKey: "sdk.folderLogs" },
  { kind: "snapshots", labelKey: "sdk.folderSnapshots" },
  { kind: "saves", labelKey: "sdk.folderSaves" },
  { kind: "game", labelKey: "sdk.folderGame" },
];

export default function SdkPage() {
  const ctx = useLauncher();
  const { uiT } = ctx;
  const [warmSpeed, setWarmSpeed] = useState<WarmSpeedId>("auto");

  useEffect(() => {
    void ctx.refreshSdk();
    void ctx.refreshCache();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const importFolder = async (vendor: SdkVendor) => {
    try {
      const picked = await openDialog({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      const r = await ipc.sdkImportFolder(vendor, picked);
      ctx.notify(
        r.skipped.length
          ? uiT("sdk.importedDllsSkipped", { count: r.imported.length, dest: r.destDir, skipped: r.skipped.length })
          : uiT("sdk.importedDlls", { count: r.imported.length, dest: r.destDir })
      );
      const ok = await ctx.refreshSdk();
      if (ok) await ctx.refreshRecommended();
    } catch (e) {
      ctx.notify(uiT("sdk.importFailed", { error: errText(e) }));
    }
  };

  const openOfficial = async (vendor: SdkOfficialLink) => {
    try {
      const url = await ipc.sdkOpenOfficialPage(vendor);
      ctx.notify(uiT("sdk.officialUrl", { url }));
    } catch (e) {
      ctx.notify(uiT("sdk.officialFailed", { error: errText(e) }));
    }
  };

  const copySha = async (sha: string) => {
    try {
      await navigator.clipboard.writeText(sha);
      ctx.notify(uiT("sdk.shaCopied"));
    } catch {
      ctx.notify(sha);
    }
  };

  const openFolder = async (kind: OpenFolderKind) => {
    try {
      const p = await ipc.openFolder(kind);
      ctx.notify(uiT("sdk.openedFolder", { path: p }));
    } catch (e) {
      ctx.notify(uiT("sdk.openFolderFailed", { error: errText(e) }));
    }
  };

  const allDlls = ctx.sdkScan?.dlls ?? [];
  const hasModularFsr =
    allDlls.some((d) => d.name === "amd_fidelityfx_loader_dx12.dll" && d.found) &&
    allDlls.some((d) => d.name === "amd_fidelityfx_upscaler_dx12.dll" && d.found);

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-start justify-between gap-3 flex-wrap">
        <div>
          <h2 className="text-2xl font-black">{uiT("sdk.title")}</h2>
          <p className="text-sm mt-1" style={{ color: "var(--text-muted)" }}>
            {uiT("sdk.subtitle")}
          </p>
        </div>
        <button
          type="button"
          className="l-btn"
          onClick={async () => {
            const ok = await ctx.refreshSdk();
            if (ok) {
              ctx.notify(uiT("sdk.rescanned"));
              void ctx.refreshRecommended();
            } else {
              ctx.notify(uiT("sdk.rescanFailed"));
            }
          }}
        >
          <RefreshCw size={14} /> {uiT("sdk.rescanBtn")}
        </button>
      </div>

      <div className="flex flex-col gap-1.5">
        <h3 className="text-sm font-bold uppercase tracking-wider" style={{ color: "var(--text-muted)" }}>
          {uiT("sdk.optionalComponentsTitle")}
        </h3>
        <p className="l-card-2 px-3 py-2 text-xs leading-snug" style={{ color: "var(--text-muted)" }}>
          {uiT("sdk.optionalComponentsGuide")}
        </p>
      </div>

      {VENDORS.map((v) => {
        const dlls = allDlls.filter((d) => d.vendor === v.id);
        const badgeTone = ctx.sdkScan ? v.tone(ctx.sdkScan) : "neutral";
        return (
          <Card
            key={v.id}
            title={uiT(v.titleKey)}
            subtitle={uiT(v.subtitleKey)}
            right={
              <>
                {ctx.sdkScan ? (
                  <span className="l-badge" style={toneStyle(badgeTone)}>
                    {v.readyText(ctx.sdkScan, uiT)}
                  </span>
                ) : ctx.extrasStatus.sdk === "loading" ? (
                  <span className="l-badge l-pulse" style={toneStyle("neutral")}>
                    {uiT("sdk.scanning")}
                  </span>
                ) : null}
                <button type="button" className="l-btn" disabled={ctx.disabled} onClick={() => void importFolder(v.id)}>
                  <Upload size={14} /> {uiT("sdk.importFromFolder")}
                </button>
                <button type="button" className="l-btn" onClick={() => void openOfficial(v.id)}>
                  <ExternalLink size={14} /> {uiT("sdk.openOfficialPage")}
                </button>
                {v.id === "nvidiaDlss" && (
                  <button type="button" className="l-btn" onClick={() => void openOfficial("nvidiaStreamline")}>
                    <ExternalLink size={14} /> {uiT("sdk.openStreamlinePage")}
                  </button>
                )}
              </>
            }
          >
            {v.id === "nvidiaDlss" && (
              <p className="l-card-2 px-3 py-2 text-xs leading-snug mb-3" style={{ color: "var(--text-muted)" }}>
                {uiT("sdk.streamlineGuide")}
              </p>
            )}
            {!ctx.sdkScan ? (
              ctx.extrasStatus.sdk === "error" ? (
                <p className="text-sm" style={{ color: "var(--text-muted)" }}>
                  {uiT("sdk.scanUnavailable")}
                </p>
              ) : (
                <div className="flex flex-col gap-2 py-1" aria-busy="true">
                  <span className="l-skeleton h-4 w-56" aria-hidden="true" />
                  <span className="l-skeleton h-3 w-80 max-w-full" aria-hidden="true" />
                  <p className="text-xs mt-0.5" style={{ color: "var(--text-muted)" }}>
                    {uiT("sdk.scanningFolders")}
                  </p>
                </div>
              )
            ) : dlls.length === 0 ? (
              <p className="text-sm" style={{ color: "var(--text-muted)" }}>
                {uiT("sdk.noDllsRegistered")}
              </p>
            ) : (
              <ul className="flex flex-col">
                {dlls.map((d) => {
                  const isLegacyFsrOptional =
                    d.name === "amd_fidelityfx_dx12.dll" && hasModularFsr;
                  return (
                    <li
                      key={d.name}
                      className="py-2.5 border-b last:border-b-0 flex items-start justify-between gap-3 flex-wrap"
                      style={{ borderColor: "var(--border)" }}
                    >
                      <div className="min-w-0">
                        <div className="flex items-center gap-2 flex-wrap">
                          {d.found ? (
                            <CheckCircle2 size={15} style={{ color: "var(--ok)" }} />
                          ) : isLegacyFsrOptional ? (
                            <Info size={15} style={{ color: "var(--text-muted)" }} />
                          ) : (
                            <XCircle size={15} style={{ color: "var(--text-faint)" }} />
                          )}
                          <span className="font-semibold text-[13px] tnum">
                            {d.name}
                            {isLegacyFsrOptional && (
                              <span className="font-normal ml-1.5" style={{ color: "var(--text-faint)" }}>
                                {uiT("sdk.legacyOptional")}
                              </span>
                            )}
                          </span>
                          <span
                            className="l-badge"
                            style={
                              d.found
                                ? { color: "var(--ok)", borderColor: "var(--ok)" }
                                : isLegacyFsrOptional
                                  ? { color: "var(--text-muted)", borderColor: "var(--border-strong)" }
                                  : { color: "var(--text-muted)", borderColor: "var(--border-strong)" }
                            }
                          >
                            {d.found ? uiT("common.found") : isLegacyFsrOptional ? uiT("common.optional") : uiT("common.missing")}
                          </span>
                          {d.fileVersion && <span className="l-badge tnum">v{d.fileVersion}</span>}
                          {d.productName && (
                            <span className="text-xs" style={{ color: "var(--text-muted)" }}>{d.productName}</span>
                          )}
                        </div>
                        <div className="text-xs mt-1 break-all tnum" style={{ color: "var(--text-muted)" }}>
                          {d.path ??
                            (isLegacyFsrOptional
                              ? uiT("sdk.legacyFsrNotNeeded")
                              : uiT("sdk.notInstalled"))}
                          {d.sizeBytes != null ? ` · ${fmtBytes(d.sizeBytes)}` : ""}
                        </div>
                        {d.sha256 && (
                          <button
                            type="button"
                            className="text-xs tnum mt-1 flex items-center gap-1 hover:underline"
                            style={{ color: "var(--text-muted)" }}
                            title={uiT("sdk.copyShaTip")}
                            onClick={() => void copySha(d.sha256!)}
                          >
                            {uiT("sdk.fingerprintLabel")} {d.sha256.slice(0, 16)}… <Copy size={11} />
                          </button>
                        )}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
          </Card>
        );
      })}

      <Card
        title={uiT("sdk.cacheFoldersTitle")}
        subtitle={uiT("sdk.cacheFoldersSub")}
        right={
          <>
            <button
              type="button"
              className="l-btn l-btn-primary"
              disabled={ctx.running || ctx.warming || !ctx.resolved?.larpExe}
              title={
                !ctx.resolved?.larpExe
                  ? uiT("warm.tipConfigureExe")
                  : ctx.warming
                    ? uiT("warm.tipInProgress")
                    : uiT("warm.tipAction")
              }
              onClick={() => void ctx.startWarm(undefined, resolveWarmJobs(warmSpeed, ctx.hardware))}
            >
              <Flame size={14} /> {uiT("warm.btnLabel")}
            </button>
            <WarmSpeedSelect
              value={warmSpeed}
              onChange={setWarmSpeed}
              disabled={ctx.running || ctx.warming || !ctx.resolved?.larpExe}
              hardware={ctx.hardware}
              compact
            />
            <button type="button" className="l-btn" onClick={() => void ctx.refreshCache()}>
              <RefreshCw size={14} /> {uiT("sdk.refreshSizes")}
            </button>
          </>
        }
      >
        <p className="l-card-2 px-3 py-2 text-xs leading-snug mb-3" style={{ color: "var(--text-muted)" }}>
          {uiT("sdk.shaderPrepGuide")}
        </p>
        {ctx.warmProgress && ctx.warmProgress.stage !== "idle" && (
          <div className="mb-4">
            <WarmProgressCard compact />
          </div>
        )}
        <div className="grid grid-cols-2 md:grid-cols-3 gap-x-6 gap-y-3 text-sm mb-4">
          <div>
            <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("sdk.totalCache")}</div>
            {!ctx.cacheInfo && ctx.extrasStatus.cache === "loading" ? (
              <span className="l-skeleton h-6 w-24 mt-1.5" aria-hidden="true" />
            ) : (
              <div className="font-bold tnum text-lg mt-0.5">{ctx.cacheInfo ? fmtBytes(ctx.cacheInfo.totalBytes) : "—"}</div>
            )}
          </div>
          <div>
            <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("sdk.pipelineCache")}</div>
            {!ctx.cacheInfo && ctx.extrasStatus.cache === "loading" ? (
              <>
                <span className="l-skeleton h-6 w-20 mt-1.5" aria-hidden="true" />
                <div className="text-xs mt-1" style={{ color: "var(--text-muted)" }}>{uiT("play.scanningCache")}</div>
              </>
            ) : (
              <>
                <div className="font-bold tnum text-lg mt-0.5">
                  {ctx.cacheInfo?.pipelineCache?.exists ? fmtBytes(ctx.cacheInfo.pipelineCache.totalBytes) : "—"}
                </div>
                <div className="text-xs tnum" style={{ color: "var(--text-muted)" }}>
                  {ctx.cacheInfo?.pipelineCache?.exists
                    ? uiT("sdk.pipelineFiles", { count: ctx.cacheInfo.pipelineCache.fileCount })
                    : uiT("play.noPipelineCache")}
                </div>
              </>
            )}
          </div>
          <div>
            <div className="text-xs uppercase tracking-wide" style={{ color: "var(--text-faint)" }}>{uiT("sdk.shaderCacheDir")}</div>
            {!ctx.cacheInfo && ctx.extrasStatus.cache === "loading" ? (
              <span className="l-skeleton h-4 w-48 max-w-full mt-1.5" aria-hidden="true" />
            ) : (
              <div className="text-xs tnum mt-1 break-all" style={{ color: "var(--text-muted)" }}>
                {ctx.cacheInfo?.cache?.path ?? "—"}
              </div>
            )}
          </div>
        </div>
        <div className="flex gap-2 flex-wrap">
          {FOLDERS.map((f) => (
            <button key={f.kind} type="button" className="l-btn" onClick={() => void openFolder(f.kind)}>
              <FolderOpen size={14} /> {uiT(f.labelKey)}
            </button>
          ))}
        </div>
      </Card>
    </div>
  );
}
