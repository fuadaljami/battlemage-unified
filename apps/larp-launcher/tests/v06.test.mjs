import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { computeVramEstimate, formatDeltaMb, formatGb } from "../src/lib/vram.ts";
import {
  assignBenchRunNumbers,
  compareReportZones,
  computeEnvParity,
  computeKpiDeltas,
  formatBenchRunLabel,
  formatDiscordMarkdown,
  formatLocalBenchTimestamp,
} from "../src/lib/bench.ts";
import {
  detectActivePreset,
  formatConsoleProfileLabel,
  resolveConsoleProfile,
} from "../src/lib/presets.ts";
import {
  CUSTOM_ENV_TRAP_DENYLIST,
  parseAndValidateCustomEnvText,
} from "../src/lib/launchPrefs.ts";
import {
  isCurrentWarmRunEvent,
  mergeInitialWarmReply,
} from "../src/lib/warm.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../../..");

test("dynamic DXGI VRAM estimator computes safe headroom for B580 12 GB Smooth and flags over-budget Ultra", () => {
  const b580 = {
    gpuName: "Intel(R) Arc(TM) B580 Graphics",
    vendor: "intel",
    vendorId: 0x8086,
    deviceId: 0xe20b,
    vramMb: 12288,
    isUma: false,
    localBudgetMb: 11059,
    driverVersion: "32.0.101.9175",
    rebarStatus: "Enabled",
    logicalCores: 16,
    totalRamMb: 32768,
    commitLimitMb: 40960,
    osVersion: "Windows 11",
  };
  const smooth = computeVramEstimate(
    b580,
    {
      resolution: "1920x1080",
      upscaler: "xess",
      upscaler_mode: "balanced",
      frame_generation: "2x",
      texture_detail: "full",
      global_illumination_quality: "medium",
      water_reflection_res_x: "512",
      water_reflection_res_y: "256",
      rt_dynamic_shadows: "off",
      rt_lod_light_shadows: "off",
      volumetrics_lighting_quality: "low",
      volumetrics_quality: "low",
      local_shadow_quality: "low",
      hair_simulation_quality: "low",
      shadow_soft_shadows: "low",
    },
    { keep_graphics_pipelines: "off" },
    { console: "series-s" },
  );
  assert.equal(smooth.totalMb, 12288);
  assert.equal(smooth.budgetMb, 11059);
  assert.equal(smooth.status, "ok");
  assert.ok(smooth.headroomMb > 2000, `expected >2 GB headroom, got ${smooth.headroomMb}`);
  assert.equal(formatGb(smooth.budgetMb), "10.8 GB");
  assert.equal(formatDeltaMb(640), "+640 MB");
  assert.equal(formatDeltaMb(0), "0 MB");

  const overloaded = computeVramEstimate(
    b580,
    {
      resolution: "3840x2160",
      upscaler_mode: "native",
      frame_generation: "4x",
      texture_detail: "full",
      global_illumination_quality: "ultra",
      directional_shadow_quality: "ultra",
      local_shadow_quality: "ultra",
      rt_local_shadows: "ultra",
      rt_directional_shadows: "ultra",
      rt_dynamic_shadows: "on",
      rt_lod_light_shadows: "on",
      reflection_quality: "ultra",
      volumetrics_quality: "ultra",
    },
    { keep_graphics_pipelines: "on" },
    { console: "series-x" },
  );
  assert.equal(overloaded.status, "over");
  assert.ok(overloaded.headroomMb < 0);

  // Dynamically scales for an 8 GB adapter too
  const gpu8 = { ...b580, vramMb: 8192, localBudgetMb: 7372 };
  const est8 = computeVramEstimate(gpu8, { texture_detail: "full" }, {}, { console: "series-s" });
  assert.equal(est8.totalMb, 8192);
  assert.equal(est8.budgetMb, 7372);
});

test("benchmark comparator computes env parity, 1% low deltas, and Discord markdown", () => {
  const base = {
    id: "base.json",
    fileName: "base.json",
    path: "D:/logs/bench-results/base.json",
    schemaVersion: 1,
    timestampUtc: "2026-12-18T10:00:00Z",
    commitSha: "1111111",
    routeName: "virage-reference",
    adapterName: "Intel(R) Arc(TM) B580 Graphics",
    driverVersion: "32.0.101.9175",
    consoleProfile: "series-s",
    shotsEnabled: false,
    shotsDir: null,
    zones: [
      { index: 1, name: "coast", samples: 300, avgFps: 25.0, low1pctFps: 14.0, medianMs: 40.0, p99Ms: 71.4, minMs: 30.0, maxMs: 90.0, shotFile: null },
      { index: 2, name: "downtown", samples: 300, avgFps: 22.0, low1pctFps: 12.5, medianMs: 45.45, p99Ms: 80.0, minMs: 32.0, maxMs: 95.0, shotFile: null },
    ],
    total: { samples: 600, avgFps: 23.5, low1pctFps: 13.2, medianMs: 42.5, p99Ms: 76.0, minMs: 30.0, maxMs: 95.0 },
  };
  const runA = {
    ...base,
    id: "runA.json",
    fileName: "runA.json",
    commitSha: "8425938",
    zones: [
      { index: 1, name: "coast", samples: 300, avgFps: 27.5, low1pctFps: 16.8, medianMs: 36.36, p99Ms: 59.5, minMs: 28.0, maxMs: 70.0, shotFile: null },
      { index: 2, name: "downtown", samples: 300, avgFps: 24.2, low1pctFps: 14.0, medianMs: 41.32, p99Ms: 71.4, minMs: 30.0, maxMs: 82.0, shotFile: null },
    ],
    total: { samples: 600, avgFps: 25.85, low1pctFps: 15.4, medianMs: 38.7, p99Ms: 65.0, minMs: 28.0, maxMs: 82.0 },
  };

  assert.deepEqual(computeEnvParity(runA, base), { match: true, mismatches: [] });
  const mismatch = computeEnvParity(runA, { ...base, driverVersion: "32.0.101.9000", consoleProfile: "series-x" });
  assert.equal(mismatch.match, false);
  assert.equal(mismatch.mismatches.length, 2);

  const kpi = computeKpiDeltas(runA, base);
  assert.ok(Math.abs(kpi.avgDeltaPct - 10.0) < 0.01);
  assert.ok(kpi.low1DeltaPct > 16.0);
  assert.ok(kpi.medianDeltaMs < 0);
  assert.ok(kpi.p99DeltaMs < 0);

  const z = compareReportZones(runA, base);
  assert.equal(z.length, 2);
  assert.ok(Math.abs(z[0].avgDeltaPct - 10.0) < 0.01);

  const md = formatDiscordMarkdown(runA, base);
  assert.ok(md.includes("8425938"));
  assert.ok(md.includes("1111111"));
  assert.ok(md.includes("+10.0%"));
  assert.ok(md.includes("TOTAL"));
});

test("all 11 repo-root locales/*.json files are valid UTF-8 JSON", () => {
  const localesDir = path.join(repoRoot, "locales");
  const files = fs.readdirSync(localesDir).filter((f) => f.endsWith(".json")).sort();
  assert.equal(files.length, 11);
  for (const f of files) {
    const raw = fs.readFileSync(path.join(localesDir, f), "utf8");
    const parsed = JSON.parse(raw);
    assert.ok(typeof parsed.tag === "string" && parsed.tag.length > 0, `${f} missing tag`);
    assert.ok(parsed.messages && typeof parsed.messages === "object", `${f} missing messages`);
  }
});

test("B580 12 GB Smooth preset in backend never writes frame_rate=30 or display labels", () => {
  const src = fs.readFileSync(
    path.join(repoRoot, "apps/larp-launcher/src-tauri/src/settings_io.rs"),
    "utf8",
  );
  const blockStart = src.indexOf("PresetId::B580Smooth =>");
  assert.ok(blockStart > 0, "PresetId::B580Smooth arm missing");
  const block = src.slice(blockStart, blockStart + 2200);
  assert.ok(block.includes('"global_illumination_quality".into(), "medium".into()'));
  assert.ok(block.includes('"water_reflection_res_x".into(), "512".into()'));
  assert.ok(block.includes('"water_reflection_res_y".into(), "256".into()'));
  assert.ok(block.includes('"rt_dynamic_shadows".into(), "off".into()'));
  assert.ok(block.includes('"rt_lod_light_shadows".into(), "off".into()'));
  assert.ok(block.includes('"volumetrics_lighting_quality".into(), "low".into()'));
  assert.ok(block.includes('"volumetrics_quality".into(), "low".into()'));
  assert.ok(block.includes('"local_shadow_quality".into(), "low".into()'));
  assert.ok(block.includes('"hair_simulation_quality".into(), "low".into()'));
  assert.ok(block.includes('"shadow_soft_shadows".into(), "low".into()'));
  assert.ok(!block.includes('"frame_rate".into(), "30"'));
});

test("v0.6.0-test P0/P1 UI audit invariants hold across launcher source", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const read = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  // Global .l-divide-y helper replaces all bare Tailwind divide-y utilities
  const css = read("index.css");
  assert.ok(css.includes(".l-divide-y > :not([hidden]) ~ :not([hidden])"));
  for (const rel of [
    "pages/SdkPage.tsx",
    "pages/GraphicsPage.tsx",
    "components/SetupWizard.tsx",
    "pages/BenchmarkPage.tsx",
    "components/Saves.tsx",
  ]) {
    const content = read(rel);
    assert.ok(!/(^|[\s"'])divide-y([\s"']|$)/m.test(content), `${rel} still contains raw divide-y`);
  }

  // P0-1 & P0-2: PlayPage disables Quick Benchmark without paths, no lastSessionFps fallback
  const play = read("pages/PlayPage.tsx");
  assert.ok(!play.includes("lastSessionFps"), "PlayPage Latest Benchmark must not fall back to lastSessionFps");
  assert.ok(play.includes("No runs yet · Ctrl+7"));
  assert.ok(play.includes("Shader Warm Mode"));

  // P0-3 & P0-1: SetupWizard has larp.exe row, <kbd>Ctrl+K</kbd>, no hardcoded 76, no duplicate skip on Step 4
  const wizard = read("components/SetupWizard.tsx");
  assert.ok(wizard.includes("larp.exe runtime missing"));
  assert.ok(!wizard.includes("(`Ctrl+K`)"));
  assert.ok(wizard.includes("Ctrl+K"));
  assert.ok(!wizard.includes("all 76 settings"));
  assert.ok(wizard.includes("step < 3 &&"));
  assert.ok(wizard.includes("NVIDIA GPU Only"));
  assert.ok(wizard.includes("Official SDK ↗"));

  // P0-4: ControlsPage shows explicit Xbox button + INI key subtext
  const controls = read("pages/ControlsPage.tsx");
  assert.ok(controls.includes("INI key: {b.key}"));

  // P1-6: SavesPage uses 2-column lg split; Saves prefixes SARC slots
  const savesPage = read("pages/SavesPage.tsx");
  assert.ok(savesPage.includes("lg:grid-cols-12"));
  const savesComp = read("components/Saves.tsx");
  assert.ok(savesComp.includes("Slot ${String(num).padStart(2, \"0\")} · "));

  // P1-7 & P1-8: GraphicsPage hides 0 MB matrix, removes || 76 and Default: default
  const gfx = read("pages/GraphicsPage.tsx");
  assert.ok(gfx.includes("VRAM impact: None (0 MB across all values)"));
  assert.ok(!gfx.includes("activeSettingCount || 76"));
  assert.ok(!gfx.includes("Default: {row.defaultValue"));
  assert.ok(!gfx.includes("Reset to Default ({row.defaultValue"));
  assert.ok(gfx.includes("not exposed in the in-game menu"));

  // P1-8: BenchmarkPage copy cleanup
  const bench = read("pages/BenchmarkPage.tsx");
  assert.ok(!bench.includes("Step 4A"));
  assert.ok(!bench.includes("schema_version: 1"));

  // P1-9: App.tsx shortens GPU name & uses amber dot for Setup required; SdkPage NVIDIA GPU Only
  const app = read("App.tsx");
  assert.ok(app.includes("shortGpuName"));
  const sdk = read("pages/SdkPage.tsx");
  assert.ok(sdk.includes("NVIDIA GPU Only"));
  const doctor = read("pages/DoctorPage.tsx");
  assert.ok(doctor.includes("Configure Path"));
});

test("v0.6.1 launcher polish invariants hold across UI and backend", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const tauriRoot = path.join(repoRoot, "apps/larp-launcher/src-tauri/src");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");
  const readRs = (rel) => fs.readFileSync(path.join(tauriRoot, rel), "utf8");

  // 1. Hero dropdown unclipped + 2. Warm split button + 3. Latest Benchmark spacing
  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(play.includes("pointer-events-none absolute inset-0 overflow-hidden rounded-xl"));
  assert.ok(play.includes("ctx.warmSpeed"));
  assert.ok(play.includes("1% low: ${latestBenchLow.toFixed(2)}"));
  assert.ok(!play.includes("latestBenchLow.toFixed(2)} 1% low"));

  // 2. Persisted WarmSpeed in App.tsx & synced in SdkPage.tsx
  const app = readSrc("App.tsx");
  assert.ok(app.includes("larp.warmSpeed"));
  const sdkPage = readSrc("pages/SdkPage.tsx");
  assert.ok(sdkPage.includes("value={ctx.warmSpeed}"));
  assert.ok(sdkPage.includes("onChange={ctx.setWarmSpeed}"));

  // 4. DittoSR removed from launcher UI/backend (Graphics hides unless active)
  const sdkRs = readRs("sdk.rs");
  const doctorRs = readRs("doctor.rs");
  const ipc = readSrc("ipc-contract.ts");
  const wizard = readSrc("components/SetupWizard.tsx");
  const preview = readSrc("lib/devPreview.ts");
  assert.ok(!sdkRs.includes("DittoSr"));
  assert.ok(!doctorRs.includes("DittoSr"));
  assert.ok(!ipc.includes("dittoSr"));
  assert.ok(!sdkPage.includes("dittoSr"));
  assert.ok(!wizard.includes("dittoSr"));
  assert.ok(!preview.includes("dittoSr"));

  // 5. AMD FSR strictly modular (loader + upscaler/fg)
  assert.ok(sdkRs.includes("fsr_sr_ready"));
  assert.ok(sdkRs.includes("fsr_fg_ready"));
  assert.ok(!sdkRs.includes("amd_fidelityfx_dx12.dll") || sdkRs.includes("is_whitelisted_sdk_dll(SdkVendor::AmdFsr, \"amd_fidelityfx_dx12.dll\").is_none()"));
  assert.ok(sdkPage.includes("amd_fidelityfx_loader_dx12.dll + amd_fidelityfx_upscaler_dx12.dll"));

  // 6. SetupWizard official links on Intel, AMD, and NVIDIA
  assert.ok(wizard.includes('officialLink: "intelXess"'));
  assert.ok(wizard.includes('officialLink: "amdFsr"'));
  assert.ok(wizard.includes('officialLink: "nvidiaDlss"'));

  // 7. Saves cooldown, pruning, pagination, sticky left pane
  const runnerRs = readRs("runner.rs");
  const savesRs = readRs("saves.rs");
  const savesComp = readSrc("components/Saves.tsx");
  const savesPage = readSrc("pages/SavesPage.tsx");
  assert.ok(runnerRs.includes("Duration::from_secs(300)"));
  assert.ok(savesRs.includes("pub fn prune_auto_snapshots"));
  assert.ok(savesComp.includes("Prune old auto ("));
  assert.ok(savesComp.includes("Show all"));
  assert.ok(savesPage.includes("lg:sticky lg:top-0"));

  // 8, 9, 10. Graphics inspector click/keyboard-only, <1024 drawer, Ctrl+S guard
  const gfx = readSrc("pages/GraphicsPage.tsx");
  assert.ok(!gfx.includes("pinnedKey"));
  assert.ok(!gfx.includes("hoveredKey"));
  assert.ok(gfx.includes("window.innerWidth < 1024"));
  assert.ok(gfx.includes("window.innerWidth >= 1024"));
  assert.ok(gfx.includes("hideDittoChoice"));
  assert.ok(gfx.includes("!applying && !ctx.hardLocked"));

  // 11 & 12. Global modal shortcut block + Preset diff overhaul
  assert.ok(app.includes('[role="dialog"]'));
  assert.ok(app.includes("Changed only ("));
  assert.ok(app.includes("Already matches this preset."));
  assert.ok(app.includes("TAKES EFFECT"));
  assert.ok(app.includes("headerActions="));
  const ui = readSrc("components/ui.tsx");
  assert.ok(ui.includes("headerActions?: ReactNode"));

  // 13. Appearance popover Lang -> Language
  const i18n = readSrc("lib/i18n.ts");
  assert.ok(i18n.includes('"shell.langLabel": "Language"'));
});

test("v0.6.1 Part C diagnostics, crashes.log bundle path, and Skip Intro toggle invariants", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const tauriRoot = path.join(repoRoot, "apps/larp-launcher/src-tauri/src");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");
  const readRs = (rel) => fs.readFileSync(path.join(tauriRoot, rel), "utf8");

  // 1. doctor.rs looks in settings_ini parent directory first for crashes.log
  const doctorRs = readRs("doctor.rs");
  assert.ok(doctorRs.includes('settings_parent = resolved'));
  assert.ok(readRs("report.rs").includes("incidents::crashes(&logs, r)"));

  // 2. DoctorPage promoted header buttons + simplified Diagnostic tools card
  const doctor = readSrc("pages/DoctorPage.tsx");
  assert.ok(doctor.includes('Fix or report a problem'));
  assert.ok(doctor.includes('uiT("doctor.copyTesterReport")'));
  assert.ok(doctor.includes('Re-run Check'));
  assert.ok(doctor.includes('{Boolean(ctx.resolved?.presentmonExe) && ('));
  assert.ok(!doctor.includes('runLarpRecommend'));

  const i18n = readSrc("lib/i18n.ts");
  assert.ok(i18n.includes('"doctor.bundleLogsBtn": "Save Crash & Log ZIP"'));
  assert.ok(i18n.includes('"doctor.copyTesterReport": "Copy System Info"'));
  assert.ok(i18n.includes('"doctor.exportTesterBundle": "Fix or Report a Problem"'));
  assert.ok(i18n.includes('"doctor.profileRunBtn": "Launch GPU Profiler (CARD_TIMES)"'));
  assert.ok(i18n.includes('"doctor.debugDredBtn": "Launch Crash Debugger (Debug + DRED)"'));
  assert.ok(i18n.includes('"doctor.presentmonBtn": "PresentMon Capture (30s)"'));

  // 3. PlayPage Live Log quick buttons + Skip Intro Videos toggle in Play dropdown
  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(play.includes('Fix or Report'));
  assert.ok(play.includes('Open Logs'));
  assert.ok(play.includes('role="menuitemcheckbox"'));
  assert.ok(play.includes('ipc.saveLaunchPrefs'));
  assert.ok(play.includes('ctx.uiT("play.skipIntroLabel")'));

  // 4. CommandPalette Save Crash & Log ZIP beside Open Logs Folder
  const palette = readSrc("components/CommandPalette.tsx");
  assert.ok(palette.includes('label: "Fix or report a problem"'));
  assert.ok(palette.includes("openIncident("));
  assert.ok(!play.includes("runZipLogs") && !doctor.includes("runZipLogs"));
});

test("v0.6.1-test presets, crash diagnosis, startup alert, PID cleanup, console switcher, and stepper labels", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const tauriRoot = path.join(repoRoot, "apps/larp-launcher/src-tauri");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");
  const readLauncher = (rel) => fs.readFileSync(path.join(repoRoot, "apps/larp-launcher", rel), "utf8");

  // Version bumped to 0.9.0 in all 3 manifests
  assert.equal(JSON.parse(readLauncher("package.json")).version, "0.9.0");
  assert.equal(JSON.parse(readLauncher("src-tauri/tauri.conf.json")).version, "0.9.0");
  assert.ok(fs.readFileSync(path.join(tauriRoot, "Cargo.toml"), "utf8").includes('version = "0.9.0"'));

  // PlayPage: Crash Diagnosis card, Startup System Check alert strip, Console switcher, PID cleanup, concise Saves subtitle
  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(play.includes("Last Run Crash Diagnosis:"));
  assert.ok(play.includes("Open System Check →"));
  assert.ok(play.includes("Console Profile"));
  assert.ok(play.includes("consoleOverride: next"));
  assert.ok(!play.includes("Stop Game{ctx.gameStatus.pid"));
  assert.ok(play.includes("<span>Stop Game</span>"));
  assert.ok(play.includes('backup" : "backups"'));

  // App.tsx: PID removed from visible running banner & footer; banners routed through i18n
  const app = readSrc("App.tsx");
  const i18n = readSrc("lib/i18n.ts");
  assert.ok(app.includes('uiT("shell.runningRestartNotice")'));
  assert.ok(app.includes('uiT("shell.warmLockBanner")'));
  assert.ok(i18n.includes("Game running — saved changes apply on next restart (use F10 in-game for live changes)."));
  assert.ok(i18n.includes("Pre-compiling shaders — settings locked"));
  assert.ok(!app.includes("Running${gameStatus.pid ? ` (PID"));
  assert.ok(app.includes("refreshCrashDiagnosis"));
  assert.ok(app.includes("refreshDoctor"));

  // GraphicsPage: human-readable Auto / Off / On / Vendor (NGX) stepper labels
  const gfx = readSrc("pages/GraphicsPage.tsx");
  assert.ok(gfx.includes('if (!raw) return "Auto";'));
  assert.ok(gfx.includes('if (lower === "ngx") return "Vendor (NGX)";'));
  assert.ok(gfx.includes('if (lower === "0") return "Off";'));
  assert.ok(gfx.includes('if (lower === "1") return "On";'));
  assert.ok(gfx.includes("{displayLabel}"));
});

test("manual MiB budget input and zero remaining visible PID text", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  // GraphicsPage: manual MiB input for stream_budget & card_budget with 512..=65536 validation and custom stepper display
  const gfx = readSrc("pages/GraphicsPage.tsx");
  assert.ok(gfx.includes('const BUDGET_KEYS = new Set(["stream_budget", "card_budget"]);'));
  assert.ok(gfx.includes("const BUDGET_MIN_MIB = 512;"));
  assert.ok(gfx.includes("const BUDGET_MAX_MIB = 65536;"));
  assert.ok(gfx.includes('placeholder="Auto (blank)"'));
  assert.ok(gfx.includes("formatBudgetMibLabel"));
  assert.ok(gfx.includes("isCustomBudget"));

  // Zero quitGameBodyPid usage in App.tsx and no visible PID text/titles in App/Play/Doctor
  const app = readSrc("App.tsx");
  assert.ok(!app.includes("quitGameBodyPid"));
  assert.ok(app.includes('uiT("modal.quitGameBody")'));
  assert.ok(!app.includes("PID ${gameStatus.pid}"));

  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(!play.includes("PID ${ctx.gameStatus.pid}"));
  assert.ok(play.includes('title="Stop the running game"'));

  const doctor = readSrc("pages/DoctorPage.tsx");
  assert.ok(doctor.includes('uiT("doctor.diagPresentmonCapture", { csv: r.outputCsv })'));
  assert.ok(!doctor.includes("pid: r.pid"));

  const i18n = readSrc("lib/i18n.ts");
  assert.ok(!/"doctor\.diagPresentmonCapture":.*PID/m.test(i18n));
});

test("L6c PlayPage defensive CLI budget override banner and App.tsx override refresh", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(play.includes("ctx.state?.launch.streamBudgetOverride ?? null"));
  assert.ok(play.includes("ctx.state?.launch.cardBudgetOverride ?? null"));
  assert.ok(play.includes("--stream-budget ${streamBudgetOverride} MiB"));
  assert.ok(play.includes("--card-budget ${cardBudgetOverride} MiB"));
  assert.ok(play.includes("Clear Override"));
  assert.ok(
    play.includes(
      "ipc.saveLaunchPrefs({ ...base, streamBudgetOverride: null, cardBudgetOverride: null })"
    )
  );
  assert.ok(play.includes("activeBudgetOverrides.length > 0"));

  const app = readSrc("App.tsx");
  assert.ok(app.includes("touchesOverrideKey"));
  assert.ok(app.includes("p.menu?.stream_budget !== undefined"));
  assert.ok(app.includes("p.menu?.card_budget !== undefined"));
  assert.ok(app.includes("p.menu?.console !== undefined"));
});

test("W7-Launcher: numbered local-time benchmark labels, console presets wiring, and closed-game restart badge fix", () => {
  const reports = [
    { id: "r-newest.json", timestampUtc: "2026-12-26T10:54:00Z", commitSha: "bd6264e99", total: { avgFps: 28.24 } },
    { id: "r-oldest-b.json", timestampUtc: "2026-12-20T08:00:00Z", commitSha: "1111111aa", total: { avgFps: 22.0 } },
    { id: "r-oldest-a.json", timestampUtc: "2026-12-20T08:00:00Z", commitSha: "0000000bb", total: null },
  ];
  const nums = assignBenchRunNumbers(reports);
  assert.equal(nums.get("r-oldest-a.json"), 1);
  assert.equal(nums.get("r-oldest-b.json"), 2);
  assert.equal(nums.get("r-newest.json"), 3);

  const localTs = formatLocalBenchTimestamp("2026-12-26T10:54:00Z");
  assert.match(localTs, /^\d{2}-\d{2} \d{2}:\d{2}$/);
  assert.equal(formatLocalBenchTimestamp("not-a-timestamp"), "not-a-timestamp");
  assert.equal(formatLocalBenchTimestamp(""), "—");

  const labelNewest = formatBenchRunLabel(reports[0], nums.get(reports[0].id));
  assert.equal(labelNewest, `#3 · ${localTs} · bd6264e · 28.2 FPS`);
  const labelNullTotal = formatBenchRunLabel(reports[2], nums.get(reports[2].id));
  assert.ok(labelNullTotal.startsWith("#1 · "));
  assert.ok(labelNullTotal.endsWith(" · 0000000 · —"));

  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const readSrc = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  // Console presets wired across ipc-contract, GraphicsPage, PlayPage, App
  const ipc = readSrc("ipc-contract.ts");
  assert.ok(ipc.includes('"seriesS"') && ipc.includes('"seriesX"') && ipc.includes('"ps5Pro"'));
  const play = readSrc("pages/PlayPage.tsx");
  assert.ok(play.includes('id: "seriesS"') && play.includes('id: "seriesX"') && play.includes('id: "ps5Pro"'));

  // Closed-game restart badge fix in GraphicsPage
  const gfx = readSrc("pages/GraphicsPage.tsx");
  assert.ok(gfx.includes("ctx.running && restartRequiredCount > 0"));
  assert.ok(gfx.includes("gameRunning={ctx.running}"));
  assert.ok(gfx.includes("Next launch"));
  assert.ok(gfx.includes("Applies on launch"));
  assert.ok(gfx.includes("ps5ProLowVram"));

  // BenchmarkPage uses numbered local-time labels and passes runNumbers to Discord export
  const benchPage = readSrc("pages/BenchmarkPage.tsx");
  assert.ok(benchPage.includes("assignBenchRunNumbers"));
  assert.ok(benchPage.includes("formatDiscordMarkdown(runA, runB, runNumbers)"));
});

test("W7G-M7: unified console resolver and unambiguous preset detection (Low vs B580 Smooth, Series S/X, PS5 Pro, Custom)", () => {
  // Missing console field defaults consistently to Series S (never conflicting X vs S).
  assert.equal(resolveConsoleProfile(null, undefined), "series-s");
  assert.equal(resolveConsoleProfile(undefined, ""), "series-s");
  assert.equal(formatConsoleProfileLabel(resolveConsoleProfile(null, undefined)), "Series S");
  assert.equal(detectActivePreset({}, resolveConsoleProfile(null, undefined)), "seriesS");

  // Explicit Series X override or menu value resolves consistently to Series X.
  assert.equal(resolveConsoleProfile("series-x", "series-s"), "series-x");
  assert.equal(resolveConsoleProfile(null, "series-x"), "series-x");
  assert.equal(formatConsoleProfileLabel("series-x"), "Series X");
  assert.equal(
    detectActivePreset(
      { global_illumination_quality: "default", volumetrics_quality: "default", lighting_quality: "default" },
      "series-x",
    ),
    "seriesX",
  );

  // Shared Low preset (object_detail_distance=0.75) MUST NEVER be mislabeled as b580Smooth.
  const lowSettings = {
    global_illumination_quality: "medium",
    lighting_quality: "low",
    directional_shadow_quality: "medium",
    local_shadow_quality: "low",
    shadow_soft_shadows: "low",
    rt_dynamic_shadows: "off",
    reflection_quality: "low",
    volumetrics_quality: "low",
    water_reflection_res_x: "512",
    object_detail_distance: "0.75",
  };
  assert.equal(detectActivePreset(lowSettings, "series-s"), "low");
  assert.equal(detectActivePreset(lowSettings, "series-x"), "low");

  // B580 Smooth preset (object_detail_distance=1, hair_gpu_memory_budget=high, motion_blur=off, frame_rate=60, series-s).
  const b580SmoothSettings = {
    ...lowSettings,
    object_detail_distance: "1",
    hair_gpu_memory_budget: "high",
    motion_blur: "off",
    frame_rate: "60",
  };
  assert.equal(detectActivePreset(b580SmoothSettings, "series-s"), "b580Smooth");
  // Same settings on Series X or missing B580 Smooth distinguishers -> custom (unambiguous).
  assert.equal(detectActivePreset(b580SmoothSettings, "series-x"), "custom");
  assert.equal(detectActivePreset({ ...b580SmoothSettings, frame_rate: "120" }, "series-s"), "custom");

  // PS5 Pro requires Series X + its distinguishing high/medium/ultra overrides.
  const ps5ProSettings = {
    global_illumination_quality: "high",
    lighting_quality: "high",
    directional_shadow_quality: "high",
    local_shadow_quality: "high",
    reflection_quality: "high",
    volumetrics_quality: "medium",
    bvh_quality: "ultra",
    water_lighting_quality: "high",
  };
  assert.equal(detectActivePreset(ps5ProSettings, "series-x"), "ps5Pro");
  assert.equal(detectActivePreset(ps5ProSettings, "series-s"), "custom");

  // Ambiguous partial/mixed settings return "custom".
  assert.equal(
    detectActivePreset(
      { global_illumination_quality: "medium", volumetrics_quality: "medium", lighting_quality: "low" },
      "series-s",
    ),
    "custom",
  );

  // Both PlayPage and GraphicsPage share the unified helper from src/lib/presets.
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const play = fs.readFileSync(path.join(srcRoot, "pages/PlayPage.tsx"), "utf8");
  const gfx = fs.readFileSync(path.join(srcRoot, "pages/GraphicsPage.tsx"), "utf8");
  assert.ok(play.includes('from "../lib/presets"'));
  assert.ok(gfx.includes('from "../lib/presets"'));
});

test("W7J: warm elapsed/ETA lifted to App, harmless warm failures softened, Defender/Fast Warm tip present", () => {
  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const read = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  const ctx = read("context.ts");
  assert.ok(ctx.includes("warmElapsedMs: number | null;"));
  assert.ok(ctx.includes("warmEtaLabel: string | null;"));

  const app = read("App.tsx");
  assert.ok(app.includes("warmStartRef"));
  assert.ok(app.includes("warmEtaStateRef"));
  assert.ok(app.includes("formatWarmElapsed(warmElapsedMs)"));
  assert.ok(app.includes("warmProgress.running && warmEtaLabel ? warmEtaLabel : null"));

  const card = read("components/WarmProgressCard.tsx");
  const i18n = read("lib/i18n.ts");
  assert.ok(!card.includes("warmStartRef"), "WarmProgressCard must not keep local warmStartRef that resets on tab switch");
  assert.ok(card.includes("ctx.warmElapsedMs"));
  assert.ok(card.includes("ctx.warmEtaLabel"));
  assert.ok(card.includes('wp.failed > 0 && wp.failed <= 25 && wp.stage !== "error"'));
  assert.ok(card.includes('ctx.uiT("warm.skipped", { count: wp.failed })'));
  assert.ok(card.includes('ctx.uiT("warm.skippedTip")'));
  assert.ok(i18n.includes("Skipped: {count}"));
  assert.ok(i18n.includes("A few unused catalog permutations are skipped by the driver"));

  const tip = "Tip: Use Automatic threads and exclude the cache folder in Windows Defender for faster warming. Use Fast Warm (Drawn Only) to warm only played shaders in minutes.";
  assert.ok(read("pages/SdkPage.tsx").includes(tip));
  assert.ok(read("pages/PlayPage.tsx").includes(tip));
});

test("W7K: LARP_KEEP_GRAPHICS_PIPELINES denylisted, startWarm terminal-event race guarded, legacy banner wired", () => {
  assert.ok(CUSTOM_ENV_TRAP_DENYLIST.has("LARP_KEEP_GRAPHICS_PIPELINES"));
  const res = parseAndValidateCustomEnvText("LARP_KEEP_GRAPHICS_PIPELINES=1");
  assert.ok(res.error && res.error.includes("LARP_KEEP_GRAPHICS_PIPELINES"));

  const srcRoot = path.join(repoRoot, "apps/larp-launcher/src");
  const read = (rel) => fs.readFileSync(path.join(srcRoot, rel), "utf8");

  const app = read("App.tsx");
  assert.ok(app.includes("mergeInitialWarmReply(cur, initial, dismissedWarmRunIdRef.current)"));
  assert.ok(app.includes("isCurrentWarmRunEvent(payload, warmRunIdRef.current)"));

  const card = read("components/WarmProgressCard.tsx");
  assert.ok(card.includes('wp.failed > 0 && wp.failed <= 25 && wp.stage !== "error" && !wp.incomplete'));

  const ipcSrc = read("ipc-contract.ts");
  assert.ok(ipcSrc.includes("cleanLegacySettings:"));
  assert.ok(ipcSrc.includes("legacySettingsIssues?: LegacySettingIssue[];"));
  assert.ok(ipcSrc.includes("runId?: number;"));
  assert.ok(ipcSrc.includes("incomplete?: boolean;"));

  const play = read("pages/PlayPage.tsx");
  const i18n = read("lib/i18n.ts");
  assert.ok(play.includes('ctx.uiT("play.legacyCleanBtn")'));
  assert.ok(i18n.includes("Clean Legacy Settings"));
  assert.ok(play.includes("ipc.cleanLegacySettings()"));
  assert.ok(play.includes("legacyIssues.length > 0"));
});

test("W7M-RC2: warm runId filtering and same-stage zero-count total tie merge guard", () => {
  // Stale events from older runs are rejected.
  assert.equal(isCurrentWarmRunEvent({ runId: 1 }, 2), false);
  assert.equal(isCurrentWarmRunEvent({ runId: 2 }, 2), true);
  assert.equal(isCurrentWarmRunEvent({ runId: 3 }, 2), true);
  assert.equal(isCurrentWarmRunEvent({}, 2), true);

  const initial = { runId: 2, running: true, stage: "shaders", done: 0, total: 0 };

  // Same-stage zero-count tie with known total (0/500) MUST NOT be overwritten by 0/0 initial reply.
  const shaders0of500 = { runId: 2, running: true, stage: "shaders", done: 0, total: 500 };
  assert.deepEqual(mergeInitialWarmReply(shaders0of500, initial), shaders0of500);

  // Same-stage done progress (5/500) preserved.
  const shaders5of500 = { runId: 2, running: true, stage: "shaders", done: 5, total: 500 };
  assert.deepEqual(mergeInitialWarmReply(shaders5of500, initial), shaders5of500);

  // Terminal state from the SAME run arriving before start_warm reply is preserved.
  const doneSameRun = { runId: 2, running: false, stage: "done", done: 0, total: 0 };
  assert.deepEqual(mergeInitialWarmReply(doneSameRun, initial), doneSameRun);

  // Stale state from an OLDER run (runId: 1) MUST NOT block the new run's initial reply (runId: 2).
  const stalePrevRun = { runId: 1, running: false, stage: "done", done: 500, total: 500 };
  assert.deepEqual(mergeInitialWarmReply(stalePrevRun, initial), initial);
  const staleRunning = { runId: 1, running: true, stage: "pipelines", done: 100, total: 200 };
  assert.deepEqual(mergeInitialWarmReply(staleRunning, initial), initial);

  // Newer run (runId: 3) is preserved over an older delayed reply (runId: 2).
  const newerRun = { runId: 3, running: true, stage: "shaders", done: 0, total: 0 };
  assert.deepEqual(mergeInitialWarmReply(newerRun, initial), newerRun);

  // Dismissed fast-completing run (runId: 2 dismissed before start_warm resolved) must NOT resurrect `{ running: true }`.
  assert.equal(mergeInitialWarmReply(null, initial, 2), null);
  assert.equal(mergeInitialWarmReply(null, initial, 3), null);
  // A subsequent new run (runId: 3) after dismissing runId: 2 still initializes cleanly.
  assert.deepEqual(mergeInitialWarmReply(null, newerRun, 2), newerRun);
});
