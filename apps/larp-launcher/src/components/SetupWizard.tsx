import { useRef, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  ArrowLeft,
  ArrowRight,
  CheckCircle2,
  ExternalLink,
  Flame,
  FolderOpen,
  ShieldCheck,
  Upload,
  XCircle,
} from "lucide-react";
import brandWordmark from "../assets/brand-wordmark.png";
import { useLauncher } from "../context";
import { ipc, type PresetId, type SdkOfficialLink, type SdkVendor } from "../ipc-contract";
import { errText, fmtMib } from "../lib/format";
import { ESCAPE_PRIORITY } from "../lib/escapeLayer";
import { useEscapeLayer } from "../lib/useEscapeLayer";

type StarterChoice = "b580Smooth" | "medium" | "high" | "keep";

const STEPS = [
  "1. Hardware & Paths",
  "2. Starter Preset",
  "3. Upscaler DLLs",
  "4. Build Shaders",
] as const;

export function SetupWizard() {
  const ctx = useLauncher();
  const [step, setStep] = useState(0);
  const [presetChoice, setPresetChoice] = useState<StarterChoice>(
    ctx.hardware?.vendor === "intel" && (ctx.hardware.vramMb ?? 0) >= 9500
      ? "b580Smooth"
      : "b580Smooth",
  );
  const [busy, setBusy] = useState(false);
  const nativeDialogOpenRef = useRef(false);

  useEscapeLayer(
    "setup-wizard",
    ctx.wizardOpen,
    () => ctx.setWizardOpen(false),
    ESCAPE_PRIORITY.MODAL,
    undefined,
    () => nativeDialogOpenRef.current || busy,
  );

  if (!ctx.wizardOpen) return null;

  const pickGameDir = async () => {
    nativeDialogOpenRef.current = true;
    try {
      const picked = await openDialog({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      const cur = ctx.state?.paths ?? {
        gameDir: null,
        larpExe: null,
        dataDir: null,
        cacheDir: null,
        presentmonExe: null,
      };
      await ctx.savePathsNow({ ...cur, gameDir: picked });
      ctx.notify("Game folder updated.");
    } catch (e) {
      ctx.notify(errText(e));
    } finally {
      nativeDialogOpenRef.current = false;
    }
  };

  const pickLarpExe = async () => {
    nativeDialogOpenRef.current = true;
    try {
      const picked = await openDialog({
        directory: false,
        multiple: false,
        filters: [{ name: "Executable", extensions: ["exe"] }],
      });
      if (!picked || Array.isArray(picked)) return;
      const check = await ipc.validatePathInput("larpExe", picked);
      if (!check.ok) {
        ctx.notify(check.error ?? "Invalid larp.exe path.");
        return;
      }
      const cur = ctx.state?.paths ?? {
        gameDir: null,
        larpExe: null,
        dataDir: null,
        cacheDir: null,
        presentmonExe: null,
      };
      await ctx.savePathsNow({ ...cur, larpExe: picked });
      ctx.notify("larp.exe runtime updated.");
    } catch (e) {
      ctx.notify(errText(e));
    } finally {
      nativeDialogOpenRef.current = false;
    }
  };

  const openOfficialSdk = async (link: SdkOfficialLink) => {
    try {
      const url = await ipc.sdkOpenOfficialPage(link);
      ctx.notify(`Opened ${url}`);
    } catch (e) {
      ctx.notify(errText(e));
    }
  };

  const importSdk = async (vendor: SdkVendor) => {
    setBusy(true);
    nativeDialogOpenRef.current = true;
    try {
      const picked = await openDialog({ directory: true, multiple: false });
      if (!picked || Array.isArray(picked)) return;
      const res = await ipc.sdkImportFolder(vendor, picked);
      ctx.notify(`Imported ${res.imported.length} file(s) into ${res.destDir}`);
      await ctx.refreshSdk();
    } catch (e) {
      ctx.notify(errText(e));
    } finally {
      nativeDialogOpenRef.current = false;
      setBusy(false);
    }
  };

  const skipWizard = async () => {
    setBusy(true);
    try {
      await ctx.completeFirstRun();
      ctx.setWizardOpen(false);
    } finally {
      setBusy(false);
    }
  };

  const finishWizard = async (runWarm: boolean) => {
    setBusy(true);
    try {
      if (presetChoice !== "keep" && !ctx.disabled) {
        const pid: PresetId = presetChoice;
        try {
          await ipc.applyPreset(pid);
          await ctx.refreshBootstrap();
        } catch (e) {
          ctx.notify(`Preset apply skipped: ${errText(e)}`);
        }
      }
      await ctx.completeFirstRun();
      ctx.setWizardOpen(false);
      if (runWarm && ctx.resolved?.larpExe) {
        void ctx.startWarm();
      }
    } finally {
      setBusy(false);
    }
  };

  const gameExe = ctx.resolved?.gameExe;
  const larpExe = ctx.resolved?.larpExe;
  const step1Valid = Boolean(gameExe && larpExe);
  const activeSettingCount = (ctx.schema?.settings ?? []).filter((s) => !s.noReader).length;
  const isIntel = ctx.hardware?.vendor === "intel";
  const hw = ctx.hardware;
  const sdk = ctx.sdkScan;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center p-6"
      style={{ background: "rgba(8, 10, 16, 0.78)" }}
      role="dialog"
      aria-modal="true"
      aria-labelledby="wizard-heading"
    >
      <section
        className="w-full max-w-[740px] max-h-[90vh] rounded-xl flex flex-col overflow-hidden"
        style={{
          background: "var(--bg-low)",
          border: "var(--border-width) solid var(--border-default)",
          boxShadow: "var(--shadow)",
        }}
      >
        {/* 4-Step Progress Bar */}
        <nav
          aria-label="Setup steps"
          className="grid grid-cols-4 gap-2 px-6 py-4 flex-none"
          style={{
            background: "var(--bg-lowest)",
            borderBottom: "var(--border-width) solid var(--border-subtle)",
          }}
        >
          {STEPS.map((label, idx) => {
            const active = idx === step;
            const stepWarn = idx === 0 && idx < step && !step1Valid;
            const done = idx < step && (idx !== 0 || step1Valid);
            return (
              <button
                key={label}
                type="button"
                onClick={() => setStep(idx)}
                className="px-2.5 py-1.5 rounded-md mono-sm text-[11px] text-left truncate cursor-pointer transition-colors duration-100"
                style={{
                  background: active
                    ? "var(--bg-high)"
                    : stepWarn
                      ? "var(--warn-soft)"
                      : done
                        ? "var(--ok-soft)"
                        : "var(--bg-low)",
                  border: `1px solid ${
                    active
                      ? "var(--accent-line)"
                      : stepWarn
                        ? "var(--warn-line)"
                        : done
                          ? "var(--ok-line)"
                          : "var(--border-subtle)"
                  }`,
                  color: active
                    ? "var(--accent-2)"
                    : stepWarn
                      ? "var(--warn)"
                      : done
                        ? "var(--ok)"
                        : "var(--text-muted)",
                }}
              >
                {label}
              </button>
            );
          })}
        </nav>

        {/* Body */}
        <div className="p-6 overflow-y-auto min-h-0 flex flex-col gap-5">
          {step === 0 && (
            <>
              <div className="flex flex-col items-center text-center gap-2">
                <div
                  className="px-5 py-3 rounded-xl"
                  style={{
                    background: "radial-gradient(circle at 50% 40%, rgba(37,99,235,0.16), transparent 72%)",
                  }}
                >
                  <img
                    src={brandWordmark}
                    alt="Battlemage Unified"
                    className="h-[116px] w-auto object-contain mx-auto"
                  />
                </div>
                <h1 id="wizard-heading" className="text-[20px] font-bold tracking-tight">
                  Welcome to Battlemage Unified v{ctx.bootstrap?.appVersion ?? "0.6.0-test"}
                </h1>
                <p className="text-[13px] max-w-lg" style={{ color: "var(--text-muted)" }}>
                  Confirm your detected GPU, game executable path, and automatic INI backup before choosing a starter profile.
                </p>
              </div>

              <div
                className="rounded-lg overflow-hidden l-divide-y"
                style={{
                  background: "var(--bg-panel)",
                  border: "var(--border-width) solid var(--border-subtle)",
                }}
              >
                <div className="px-4 py-3 flex items-center justify-between gap-4">
                  <div className="flex items-center gap-2.5 min-w-0">
                    <CheckCircle2 size={16} style={{ color: hw ? "var(--ok)" : "var(--warn)" }} className="flex-none" />
                    <span className="font-semibold text-[13px] truncate">
                      {hw?.gpuName ?? "Detecting primary GPU…"}
                    </span>
                  </div>
                  <span className="mono-sm flex-none" style={{ color: "var(--text-muted)" }}>
                    {hw
                      ? `${fmtMib(hw.vramMb)} · GPU Upload Heap ${hw.rebarStatus === "Enabled" ? "ON" : hw.rebarStatus} · ${hw.driverVersion}`
                      : "Pending"}
                  </span>
                </div>

                <div className="px-4 py-3 flex items-center justify-between gap-3">
                  <div className="flex items-center gap-2.5 min-w-0 flex-1">
                    {gameExe ? (
                      <CheckCircle2 size={16} style={{ color: "var(--ok)" }} className="flex-none" />
                    ) : (
                      <XCircle size={16} style={{ color: "var(--warn)" }} className="flex-none" />
                    )}
                    <div className="min-w-0 flex-1">
                      <div className="font-semibold text-[13px]">
                        {gameExe ? "Game executable detected" : "Game executable not configured"}
                      </div>
                      <div className="mono-sm truncate" style={{ color: "var(--text-muted)" }}>
                        {gameExe ?? "Select the Game subfolder containing MicrosoftGame.config"}
                      </div>
                    </div>
                  </div>
                  <button
                    type="button"
                    className="l-btn flex-none"
                    onClick={() => void pickGameDir()}
                  >
                    <FolderOpen size={13} /> Change…
                  </button>
                </div>

                <div className="px-4 py-3 flex items-center justify-between gap-3">
                  <div className="flex items-center gap-2.5 min-w-0 flex-1">
                    {larpExe ? (
                      <CheckCircle2 size={16} style={{ color: "var(--ok)" }} className="flex-none" />
                    ) : (
                      <XCircle size={16} style={{ color: "var(--warn)" }} className="flex-none" />
                    )}
                    <div className="min-w-0 flex-1">
                      <div className="font-semibold text-[13px]" style={larpExe ? undefined : { color: "var(--warn)" }}>
                        {larpExe ? "larp.exe runtime detected" : "larp.exe runtime missing"}
                      </div>
                      <div className="mono-sm truncate" style={{ color: larpExe ? "var(--text-muted)" : "var(--warn)" }}>
                        {larpExe ?? "Select bin\\larp.exe (not larp-launcher.exe) to enable launch, warm & benchmark"}
                      </div>
                    </div>
                  </div>
                  <button
                    type="button"
                    className="l-btn flex-none"
                    onClick={() => void pickLarpExe()}
                  >
                    <FolderOpen size={13} /> Browse…
                  </button>
                </div>

                <div className="px-4 py-3 flex items-center justify-between gap-4">
                  <div className="flex items-center gap-2.5">
                    <ShieldCheck size={16} style={{ color: "var(--ok)" }} className="flex-none" />
                    <span className="font-semibold text-[13px]">settings.ini safety backup ready</span>
                  </div>
                  <span className="mono-sm" style={{ color: "var(--ok)" }}>
                    Auto-created on write
                  </span>
                </div>
              </div>
            </>
          )}

          {step === 1 && (
            <>
              <div>
                <h1 id="wizard-heading" className="text-[20px] font-bold tracking-tight">
                  Choose a Starter Preset
                </h1>
                <p className="text-[13px] mt-1" style={{ color: "var(--text-muted)" }}>
                  Every preset writes only validated engine keys — never display labels or frame_rate=30. You can fine-tune{" "}
                  {activeSettingCount > 0 ? `all ${activeSettingCount} settings` : "all active settings"} anytime on Graphics.
                </p>
              </div>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                {[
                  {
                    id: "b580Smooth" as StarterChoice,
                    title: "B580 12 GB Smooth",
                    badge: "Recommended",
                    desc: "GI Medium safe floor, 512×256 water reflections, RT dynamic shadows OFF, low shadows/volumetrics/hair, Series S, uncapped stream pool.",
                  },
                  {
                    id: "medium" as StarterChoice,
                    title: "Balanced (Medium)",
                    badge: "General",
                    desc: "Medium shadows, reflections, volumetrics, and GI Medium for mid-range discrete GPUs.",
                  },
                  {
                    id: "high" as StarterChoice,
                    title: "Quality (High)",
                    badge: "16 GB+ GPUs",
                    desc: "Full textures, high lighting/shadows/GI, and extended detail distance. Watch VRAM on 12 GB cards.",
                  },
                  {
                    id: "keep" as StarterChoice,
                    title: "Keep existing settings.ini",
                    badge: "No changes",
                    desc: "Leave your current settings.ini untouched and review settings manually later.",
                  },
                ].map((opt) => {
                  const selected = presetChoice === opt.id;
                  return (
                    <button
                      key={opt.id}
                      type="button"
                      onClick={() => setPresetChoice(opt.id)}
                      className="text-left p-4 rounded-lg flex flex-col gap-1.5 cursor-pointer transition-colors duration-100"
                      style={{
                        background: selected ? "var(--accent-soft)" : "var(--bg-panel)",
                        border: `1px solid ${selected ? "var(--accent-line)" : "var(--border-subtle)"}`,
                      }}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-[13.5px]" style={{ color: "var(--text-primary)" }}>
                          {opt.title}
                        </span>
                        <span
                          className="l-badge text-[10.5px]"
                          style={
                            opt.id === "b580Smooth"
                              ? { color: "var(--ok)", borderColor: "var(--ok-line)", background: "var(--ok-soft)" }
                              : undefined
                          }
                        >
                          {opt.badge}
                        </span>
                      </div>
                      <p className="text-[12px] leading-relaxed" style={{ color: "var(--text-muted)" }}>
                        {opt.desc}
                      </p>
                    </button>
                  );
                })}
              </div>
            </>
          )}

          {step === 2 && (
            <>
              <div>
                <h1 id="wizard-heading" className="text-[20px] font-bold tracking-tight">
                  Upscaler DLL Readiness
                </h1>
                <p className="text-[13px] mt-1" style={{ color: "var(--text-muted)" }}>
                  Bring your own official vendor DLLs (zero proprietary DLLs are bundled). Files are SHA-256 verified before copying.
                </p>
              </div>
              <div className="flex flex-col gap-2">
                {[
                  {
                    vendor: "intelXess" as SdkVendor,
                    name: "Intel XeSS 2.0 · XeSS-FG · XeLL",
                    officialLink: "intelXess" as SdkOfficialLink,
                    ready: Boolean(sdk?.xessSrReady),
                    detail: sdk?.xessFgReady
                      ? "SR + FG + XeLL ready"
                      : sdk?.xessSrReady
                        ? "SR ready · FG missing"
                        : "Missing libxess.dll",
                  },
                  {
                    vendor: "amdFsr" as SdkVendor,
                    name: "AMD FidelityFX FSR (3.1 / 4)",
                    officialLink: "amdFsr" as SdkOfficialLink,
                    ready: Boolean(sdk?.fsrSrReady),
                    detail: sdk?.fsrFgReady
                      ? "SR + FG ready"
                      : sdk?.fsrSrReady
                        ? "SR ready · FG missing"
                        : "Requires loader + upscaler DLLs",
                  },
                  {
                    vendor: "nvidiaDlss" as SdkVendor,
                    name: "NVIDIA DLSS / Streamline",
                    officialLink: "nvidiaDlss" as SdkOfficialLink,
                    ready: Boolean(sdk?.dlssSrReady),
                    nvidiaOnly: isIntel && !sdk?.dlssSrReady && !sdk?.dlssFgReady,
                    detail: sdk?.dlssSrReady ? "Ready" : "NVIDIA GPUs only",
                  },
                ].map((row) => (
                  <div
                    key={row.vendor}
                    className="px-4 py-3 rounded-lg flex items-center justify-between gap-3"
                    style={{
                      background: "var(--bg-panel)",
                      border: "var(--border-width) solid var(--border-subtle)",
                    }}
                  >
                    <div className="flex items-center gap-2.5 min-w-0">
                      {row.ready ? (
                        <CheckCircle2 size={16} style={{ color: "var(--ok)" }} className="flex-none" />
                      ) : (
                        <XCircle size={16} style={{ color: "var(--text-faint)" }} className="flex-none" />
                      )}
                      <div className="min-w-0">
                        <div className="flex items-center gap-2 flex-wrap">
                          <span className="font-semibold text-[13px] truncate">{row.name}</span>
                          {"nvidiaOnly" in row && row.nvidiaOnly && (
                            <span
                              className="l-badge text-[10px]"
                              style={{ color: "var(--text-muted)", borderColor: "var(--border-default)", background: "var(--bg-high)" }}
                            >
                              NVIDIA GPU Only
                            </span>
                          )}
                        </div>
                        <div className="text-[11.5px]" style={{ color: "var(--text-muted)" }}>
                          {row.detail}
                        </div>
                      </div>
                    </div>
                    <div className="flex items-center gap-1.5 flex-none">
                      {row.officialLink && (
                        <button
                          type="button"
                          className="l-btn l-btn-ghost text-[12px]"
                          onClick={() => void openOfficialSdk(row.officialLink)}
                        >
                          <ExternalLink size={13} /> Official SDK ↗
                        </button>
                      )}
                      <button
                        type="button"
                        className="l-btn flex-none"
                        disabled={busy || ctx.disabled}
                        onClick={() => void importSdk(row.vendor)}
                      >
                        <Upload size={13} /> Import Folder
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            </>
          )}

          {step === 3 && (
            <>
              <div>
                <h1 id="wizard-heading" className="text-[20px] font-bold tracking-tight">
                  Pre-compile Shaders (Warm)
                </h1>
                <p className="text-[13px] mt-1 leading-relaxed" style={{ color: "var(--text-muted)" }}>
                  Running offline shader pre-compilation translates shaders and builds driver PSOs before launch, eliminating 3–5 second live freezes during gameplay. Warm runs in the background as a non-modal strip so you can keep browsing settings.
                </p>
              </div>
              <div
                className="p-4 rounded-lg flex items-start gap-3"
                style={{
                  background: "var(--bg-panel)",
                  border: "var(--border-width) solid var(--border-subtle)",
                }}
              >
                <Flame size={18} style={{ color: "var(--accent-2)" }} className="flex-none mt-0.5" />
                <div className="text-[12.5px] leading-relaxed" style={{ color: "var(--text-muted)" }}>
                  <div className="font-semibold mb-1" style={{ color: "var(--text-primary)" }}>
                    Selected Starter Preset:{" "}
                    {presetChoice === "b580Smooth"
                      ? "B580 12 GB Smooth"
                      : presetChoice === "keep"
                        ? "Keep existing settings.ini"
                        : presetChoice.toUpperCase()}
                  </div>
                  You can finish now and launch Warm later from the Play page or Command Palette (
                  <kbd
                    className="mono-sm px-1.5 py-0.5 rounded text-[11px]"
                    style={{
                      background: "var(--bg-high)",
                      border: "1px solid var(--border-default)",
                      color: "var(--text-primary)",
                    }}
                  >
                    Ctrl+K
                  </kbd>
                  ).
                </div>
              </div>
            </>
          )}
        </div>

        {/* Footer */}
        <footer
          className="flex flex-col gap-2 px-6 py-3.5 flex-none"
          style={{
            background: "var(--bg-lowest)",
            borderTop: "var(--border-width) solid var(--border-subtle)",
          }}
        >
          <div className="flex items-center justify-between gap-3">
            <div className="flex items-center gap-3 min-w-0">
              {step < 3 && (
                <button
                  type="button"
                  className="l-btn flex-none"
                  disabled={busy}
                  onClick={() => void skipWizard()}
                >
                  Skip for now
                </button>
              )}
              <span className="text-[12px]" style={{ color: "var(--text-muted)" }}>
                An inline setup checklist stays on Play.
              </span>
            </div>

            <div className="flex items-center gap-2 flex-none">
              {step > 0 && (
                <button
                  type="button"
                  className="l-btn"
                  disabled={busy}
                  onClick={() => setStep((s) => s - 1)}
                >
                  <ArrowLeft size={14} /> Back
                </button>
              )}
              {step < 3 ? (
                <button
                  type="button"
                  className="l-btn l-btn-primary"
                  disabled={busy}
                  onClick={() => setStep((s) => s + 1)}
                >
                  Continue <ArrowRight size={14} />
                </button>
              ) : (
                <>
                  <button
                    type="button"
                    className="l-btn"
                    disabled={busy}
                    onClick={() => void finishWizard(false)}
                  >
                    Finish &amp; Warm Later
                  </button>
                  <button
                    type="button"
                    className="l-btn l-btn-primary"
                    disabled={busy || !larpExe}
                    onClick={() => void finishWizard(true)}
                  >
                    <Flame size={14} /> Build Shaders Now
                  </button>
                </>
              )}
            </div>
          </div>
          {step === 3 && !larpExe && (
            <div className="text-right text-[11.5px]" style={{ color: "var(--warn)" }}>
              Set bin\larp.exe in Step 1 / Paths Setup to enable Build Shaders Now.
            </div>
          )}
        </footer>
      </section>
    </div>
  );
}
