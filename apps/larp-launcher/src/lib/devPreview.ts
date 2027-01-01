/**
 * Strictly DEV-only browser preview shim activated ONLY when running `vite dev`
 * outside Tauri (`import.meta.env.DEV && !("__TAURI_INTERNALS__" in window)`).
 * Tree-shaken out completely (0 bytes) from `npm run build` production bundles.
 */

export function installDevPreviewIfNeeded(): void {
  if (!import.meta.env.DEV || typeof window === "undefined") return;
  if ("__TAURI_INTERNALS__" in window) return;

  const QUALITY = [
    { text: "low", value: 0 },
    { text: "medium", value: 1 },
    { text: "high", value: 2 },
    { text: "ultra", value: 3 },
  ];
  const SWITCH = [
    { text: "off", value: 0 },
    { text: "on", value: 1 },
  ];
  const makeSetting = (
    key: string,
    label: string,
    about: string,
    choices = QUALITY,
    when: { kind: "now" } | { kind: "reset" } | { kind: "start"; reason: string } = { kind: "reset" },
    defaultValue = "default",
    noReader = false,
  ) => ({
    key,
    page: "picture",
    label,
    about,
    choices,
    when,
    env: null,
    defaultValue,
    inBlock: true,
    noReader,
    untestedTab: null,
  });

  const mockSettings = [
    makeSetting("resolution", "Output Resolution", "Final presentation resolution before swapchain output.", [
      { text: "1280x720", value: 0 },
      { text: "1600x900", value: 1 },
      { text: "1920x1080", value: 2 },
      { text: "2560x1440", value: 3 },
      { text: "3840x2160", value: 4 },
    ], { kind: "start", reason: "Resize before launching to avoid 12 GB paging" }),
    makeSetting("upscaler", "Upscaler", "Temporal super-resolution backend.", [
      { text: "off", value: 0 },
      { text: "xess", value: 1 },
      { text: "fsr", value: 2 },
      { text: "dlss", value: 3 },
    ], { kind: "start", reason: "Read once at device startup" }),
    makeSetting("upscaler_mode", "Upscaler Quality Mode", "Internal render scale before upscaling.", [
      { text: "performance", value: 0 },
      { text: "balanced", value: 1 },
      { text: "quality", value: 2 },
      { text: "native", value: 3 },
    ], { kind: "reset" }),
    makeSetting("upscaler_sharpening", "Upscaler Sharpening", "Post-upscale contrast adaptive sharpening.", [
      { text: "0", value: 0 },
      { text: "0.25", value: 0.25 },
      { text: "0.5", value: 0.5 },
      { text: "0.75", value: 0.75 },
      { text: "1", value: 1 },
    ], { kind: "now" }),
    makeSetting("frame_generation", "Frame Generation", "Optical-flow / motion-vector interpolated frames.", [
      { text: "off", value: 0 },
      { text: "2x", value: 1 },
      { text: "3x", value: 2 },
      { text: "4x", value: 3 },
    ], { kind: "start", reason: "Requires swapchain recreation" }),
    makeSetting("frame_generator", "Frame Generator Backend", "Selects vendor FG DLL.", [
      { text: "xess", value: 0 },
      { text: "fsr", value: 1 },
      { text: "dlss", value: 2 },
    ], { kind: "start", reason: "Read at startup" }),
    makeSetting(
      "frame_rate",
      "Target Frame Rate",
      "Engine pacing target.",
      Array.from({ length: 221 }, (_, i) => {
        const fps = 20 + i;
        return { text: String(fps), value: fps };
      }),
      { kind: "now" },
    ),
    makeSetting("texture_detail", "Texture Detail", "Mipmap bias ceiling for streamed world textures.", [
      { text: "full", value: 0 },
      { text: "1 level down", value: 1 },
      { text: "2 levels down", value: 2 },
    ], { kind: "reset" }),
    makeSetting("global_illumination_quality", "Global Illumination Quality", "Indirect diffuse bounce and RTGI probe resolution. Keep Medium minimum on Arc B580 to prevent flash regressions."),
    makeSetting("lighting_quality", "Lighting Quality", "Direct and indirect local light budget."),
    makeSetting("directional_shadow_quality", "Directional Shadow Quality", "Sun/moon cascade map resolution and update distance."),
    makeSetting("local_shadow_quality", "Local Shadow Quality", "Shadow atlas quality for streetlamps, headlights, and interiors."),
    makeSetting("shadow_soft_shadows", "Soft Shadows", "Penumbra filtering quality."),
    makeSetting("shadow_grass_shadows", "Grass Shadows", "Shadow casting onto foliage cards."),
    makeSetting("rt_dynamic_shadows", "Ray-Traced Dynamic Shadows", "RT shadows for moving vehicles and characters.", SWITCH, { kind: "now" }),
    makeSetting("rt_directional_shadows", "Ray-Traced Directional Shadows", "Sun shadow rays."),
    makeSetting("rt_local_shadows", "Ray-Traced Local Shadows", "RT shadows for nearby point/spot lights."),
    makeSetting("rt_lod_light_shadows", "Ray-Traced Distant Lights", "RT shadows for far LOD lights.", SWITCH, { kind: "now" }),
    makeSetting("reflection_quality", "Reflection Quality", "Cube map and ray-traced reflection resolution."),
    makeSetting("mirror_quality", "Mirror Quality", "Planar mirror resolution."),
    makeSetting("volumetrics_quality", "Volumetrics Quality", "Fog, haze, and god-ray march quality.", QUALITY, { kind: "now" }),
    makeSetting("volumetrics_lighting_quality", "Volumetric Lighting Quality", "Scattering light quality inside fog volumes."),
    makeSetting("water_quality", "Water Quality", "Surface tessellation and wave simulation detail."),
    makeSetting("water_lighting_quality", "Water Lighting Quality", "Caustics and specular sun response on water."),
    makeSetting("water_reflection_res_x", "Water Reflection Width", "Horizontal resolution of planar water reflection.", [
      { text: "256", value: 256 },
      { text: "512", value: 512 },
      { text: "1024", value: 1024 },
      { text: "2048", value: 2048 },
    ], { kind: "now" }),
    makeSetting("water_reflection_res_y", "Water Reflection Height", "Vertical resolution of planar water reflection.", [
      { text: "128", value: 128 },
      { text: "256", value: 256 },
      { text: "512", value: 512 },
      { text: "1024", value: 1024 },
    ], { kind: "now" }),
    makeSetting("water_reflection_ssr", "Water SSR", "Screen-space reflection blend on water.", SWITCH, { kind: "now" }),
    makeSetting("hair_simulation_quality", "Hair Simulation Quality", "Strand physics and shading detail.", QUALITY, { kind: "now" }),
    makeSetting("subsurface_scatter_quality", "Subsurface Scattering", "Skin/foliage translucency."),
    makeSetting("particle_quality", "Particle Quality", "Effects density and resolution."),
    makeSetting("decal_quality", "Decal Quality", "Tire marks, debris, and surface decals."),
    makeSetting("tessellation", "Tessellation", "Geometric displacement detail."),
    makeSetting("pom_quality", "Parallax Occlusion", "Height-mapped surface depth."),
    makeSetting("grass_lod", "Grass LOD", "Foliage density multiplier.", [
      { text: "0.5", value: 0.5 },
      { text: "0.75", value: 0.75 },
      { text: "1", value: 1 },
    ]),
    makeSetting("object_detail_distance", "Object Detail Distance", "Streaming LOD distance scale.", [
      { text: "0.75", value: 0.75 },
      { text: "1", value: 1 },
      { text: "1.5", value: 1.5 },
    ]),
    makeSetting("tree_quality", "Tree Quality", "Foliage canopy draw quality."),
    makeSetting("motion_blur", "Motion Blur", "Per-object and camera blur.", SWITCH, { kind: "now" }),
    makeSetting("exposure", "Exposure (EV)", "Global scene exposure bias.", [
      { text: "-1.0", value: -1 },
      { text: "0.0", value: 0 },
      { text: "1.0", value: 1 },
    ], { kind: "now" }),
    makeSetting("first_person", "First-person view", "The view from the character's eyes, on foot and driving (the title has it, no control of its reaches it). F7 switches it too. Game build 1.0.2.1 only.", SWITCH, { kind: "now" }),
    // 5 legacy/unwired keys
    makeSetting("texture_quality", "Texture Quality (Legacy)", "Unwired key kept for INI compatibility.", QUALITY, { kind: "now" }, "default", true),
    makeSetting("desired_fps", "Desired FPS (Legacy)", "Unwired key.", QUALITY, { kind: "now" }, "default", true),
    makeSetting("graphics_quality_preset", "Quality Preset (Legacy)", "Unwired key.", QUALITY, { kind: "now" }, "default", true),
    makeSetting("sharpen_intensity", "Sharpen Intensity (Legacy)", "Unwired key.", QUALITY, { kind: "now" }, "default", true),
    makeSetting("async_compute_enabled", "Async Compute (Legacy)", "Unwired key.", SWITCH, { kind: "now" }, "default", true),
  ];

  const state: Record<string, unknown> = {
    schemaVersion: 2,
    paths: {
      gameDir: "D:\\Games\\SampleTitle\\Game",
      larpExe: "D:\\Runners\\larp-v03-m0-test\\bin\\larp.exe",
      dataDir: "D:\\Runners\\larp-v03-m0-test\\data",
      cacheDir: "D:\\Runners\\larp-v03-m0-test\\cache",
      presentmonExe: null,
    },
    ui: { theme: "auto", font: "jakarta", uiScale: 1.0, locale: "en" },
    launch: { skipToIis: false, consoleOverride: null, streamBudgetOverride: null, cardBudgetOverride: null, liteRt: null, dispatchOverlap: null, customEnv: {} },
    activeProfile: "default",
    telemetry: { launches: 12, totalPlaySecs: 18400, lastPlayedEpoch: 1797600000, lastExitCode: 0, lastError: null, lastSessionFps: 28.4 },
    firstRunCompleted: true,
    setupChecklistDismissed: false,
    customHeroBannerPath: null,
  };

  const snap: {
    settings: Record<string, string>;
    layer: Record<string, string>;
    menu: Record<string, string>;
    controls: Record<string, string>;
    settingsExists: boolean;
    menuExists: boolean;
    controlsExists: boolean;
    controlsEffectiveProfile: string;
    controlsEffectiveKeyboardDriving: boolean;
  } = {
    settings: {
      resolution: "1920x1080",
      upscaler: "xess",
      upscaler_mode: "balanced",
      upscaler_sharpening: "0.5",
      frame_generation: "2x",
      frame_generator: "xess",
      frame_rate: "60",
      texture_detail: "full",
      global_illumination_quality: "medium",
      directional_shadow_quality: "low",
      local_shadow_quality: "low",
      shadow_soft_shadows: "low",
      rt_dynamic_shadows: "off",
      rt_local_shadows: "low",
      rt_lod_light_shadows: "off",
      volumetrics_quality: "low",
      volumetrics_lighting_quality: "low",
      water_reflection_res_x: "512",
      water_reflection_res_y: "256",
      hair_simulation_quality: "low",
    },
    layer: { keep_graphics_pipelines: "off" },
    menu: { console: "series-s" },
    controls: { profile: "classic" },
    settingsExists: true,
    menuExists: true,
    controlsExists: true,
    controlsEffectiveProfile: "classic",
    controlsEffectiveKeyboardDriving: true,
  };

  const hw = {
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
    osVersion: "Windows 11 (10.0.26100)",
  };

  const benchReports = [
    {
      id: "20261219-181320-8425938-virage-reference.json",
      fileName: "20261219-181320-8425938-virage-reference.json",
      path: "D:\\Runners\\logs\\bench-results\\20261219-181320-8425938-virage-reference.json",
      schemaVersion: 1,
      timestampUtc: "2026-12-19T18:13:20Z",
      commitSha: "8425938",
      routeName: "virage-reference",
      adapterName: "Intel(R) Arc(TM) B580 Graphics",
      driverVersion: "32.0.101.9175",
      consoleProfile: "series-s",
      shotsEnabled: false,
      shotsDir: null,
      zones: [
        { index: 1, name: "island-road", samples: 300, avgFps: 31.42, low1pctFps: 19.85, medianMs: 31.83, p99Ms: 50.37, minMs: 24.1, maxMs: 61.2, shotFile: null },
        { index: 2, name: "downtown", samples: 300, avgFps: 24.88, low1pctFps: 15.10, medianMs: 40.19, p99Ms: 66.22, minMs: 29.4, maxMs: 78.4, shotFile: null },
        { index: 3, name: "coast", samples: 300, avgFps: 29.65, low1pctFps: 18.42, medianMs: 33.73, p99Ms: 54.29, minMs: 25.0, maxMs: 64.9, shotFile: null },
        { index: 4, name: "bridge-run", samples: 300, avgFps: 27.31, low1pctFps: 16.90, medianMs: 36.62, p99Ms: 59.17, minMs: 26.8, maxMs: 70.1, shotFile: null },
        { index: 5, name: "night-strip", samples: 300, avgFps: 23.94, low1pctFps: 14.32, medianMs: 41.77, p99Ms: 69.83, minMs: 30.2, maxMs: 82.0, shotFile: null },
        { index: 6, name: "harbor-pan", samples: 300, avgFps: 28.45, low1pctFps: 17.65, medianMs: 35.15, p99Ms: 56.66, minMs: 25.9, maxMs: 66.3, shotFile: null },
      ],
      total: { samples: 1800, avgFps: 27.61, low1pctFps: 16.84, medianMs: 36.22, p99Ms: 59.38, minMs: 24.1, maxMs: 82.0 },
    },
    {
      id: "20261218-220410-1a2b3c4-virage-reference.json",
      fileName: "20261218-220410-1a2b3c4-virage-reference.json",
      path: "D:\\Runners\\logs\\bench-results\\20261218-220410-1a2b3c4-virage-reference.json",
      schemaVersion: 1,
      timestampUtc: "2026-12-18T22:04:10Z",
      commitSha: "1a2b3c4",
      routeName: "virage-reference",
      adapterName: "Intel(R) Arc(TM) B580 Graphics",
      driverVersion: "32.0.101.9175",
      consoleProfile: "series-s",
      shotsEnabled: false,
      shotsDir: null,
      zones: [
        { index: 1, name: "island-road", samples: 300, avgFps: 28.90, low1pctFps: 17.20, medianMs: 34.60, p99Ms: 58.14, minMs: 26.2, maxMs: 70.0, shotFile: null },
        { index: 2, name: "downtown", samples: 300, avgFps: 22.85, low1pctFps: 13.40, medianMs: 43.76, p99Ms: 74.63, minMs: 31.8, maxMs: 88.2, shotFile: null },
        { index: 3, name: "coast", samples: 300, avgFps: 27.10, low1pctFps: 16.05, medianMs: 36.90, p99Ms: 62.31, minMs: 27.4, maxMs: 74.1, shotFile: null },
        { index: 4, name: "bridge-run", samples: 300, avgFps: 25.05, low1pctFps: 14.90, medianMs: 39.92, p99Ms: 67.11, minMs: 29.0, maxMs: 79.4, shotFile: null },
        { index: 5, name: "night-strip", samples: 300, avgFps: 22.10, low1pctFps: 12.80, medianMs: 45.25, p99Ms: 78.13, minMs: 33.0, maxMs: 92.5, shotFile: null },
        { index: 6, name: "harbor-pan", samples: 300, avgFps: 26.40, low1pctFps: 15.80, medianMs: 37.88, p99Ms: 63.29, minMs: 28.0, maxMs: 73.8, shotFile: null },
      ],
      total: { samples: 1800, avgFps: 25.40, low1pctFps: 14.82, medianMs: 39.37, p99Ms: 67.48, minMs: 26.2, maxMs: 92.5 },
    },
  ];

  const callbacks = new Map<number, (...args: unknown[]) => unknown>();
  let nextCb = 1;

  (window as unknown as Record<string, unknown>).__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: () => {},
  };

  (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
    metadata: {
      currentWindow: { label: "main" },
      currentWebview: { label: "main", windowLabel: "main" },
    },
    transformCallback: (fn: (...args: unknown[]) => unknown) => {
      const id = nextCb++;
      callbacks.set(id, fn);
      return id;
    },
    unregisterCallback: (id: number) => callbacks.delete(id),
    invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
      switch (cmd) {
        case "bootstrap":
          return {
            appVersion: "0.6.0-test",
            state,
            resolvedPaths: {
              gameDir: "D:\\Games\\SampleTitle\\Game",
              gameExe: "D:\\Games\\SampleTitle\\Game\\SampleTitle.exe",
              larpExe: "D:\\Runners\\larp-v03-m0-test\\bin\\larp.exe",
              larpRoot: "D:\\Runners\\larp-v03-m0-test",
              dataDir: "D:\\Runners\\larp-v03-m0-test\\data",
              cacheDir: "D:\\Runners\\larp-v03-m0-test\\cache",
              presentmonExe: null,
              titleId: "7952987A",
              titleDataDir: "D:\\Runners\\larp-v03-m0-test\\data\\7952987A",
              settingsIni: "D:\\Runners\\larp-v03-m0-test\\data\\7952987A\\settings.ini",
              menuStyleIni: "D:\\Runners\\larp-v03-m0-test\\data\\7952987A\\menu_style.ini",
              controlsIni: "D:\\Runners\\larp-v03-m0-test\\controls.ini",
              savesDir: "D:\\Runners\\larp-v03-m0-test\\data\\7952987A\\saves",
              logsDir: "D:\\Runners\\larp-v03-m0-test\\logs",
              manifest: {
                titleId: "7952987A",
                displayName: "Sample Title (Preview)",
                publisher: "Battlemage Dev Preview",
                executable: "SampleTitle.exe",
                hasSplash: false,
                hasLogo: false,
              },
            },
            schema: {
              settings: mockSettings,
              starts: [
                { key: "console", store: "menu", values: [{ value: "series-s", labelKey: "s" }, { value: "series-x", labelKey: "x" }], defaultIndex: 0, defaultValue: "series-s", first: null },
                { key: "stream_budget", store: "menu", values: [], defaultIndex: 0, defaultValue: "", first: null },
                { key: "prompts", store: "controls", values: [{ value: "auto", labelKey: "p.auto" }, { value: "xbox", labelKey: "p.xbox" }, { value: "playstation", labelKey: "p.ps" }, { value: "keyboard", labelKey: "p.kb" }], defaultIndex: 0, defaultValue: "auto", first: null },
                { key: "ds_triggers", store: "controls", values: [{ value: "off", labelKey: "dt.off" }, { value: "on", labelKey: "dt.on" }], defaultIndex: 0, defaultValue: "off", first: null },
                { key: "ds_trigger_strength", store: "controls", values: [{ value: "strong", labelKey: "ds.strong" }, { value: "medium", labelKey: "ds.med" }, { value: "weak", labelKey: "ds.weak" }, { value: "off", labelKey: "ds.off" }], defaultIndex: 0, defaultValue: "strong", first: null },
                { key: "ds_haptics", store: "controls", values: [{ value: "off", labelKey: "dh.off" }, { value: "on", labelKey: "dh.on" }], defaultIndex: 0, defaultValue: "off", first: null },
              ],
              renamedKeys: [],
              layout: [],
              untestedTabs: [],
              layerKeys: ["keep_graphics_pipelines", "pipeline_cache_dir"],
              qualityPresets: [],
              locales: [
                { tag: "en", name: "English", aliases: [], messages: {} },
                { tag: "de", name: "Deutsch", aliases: [], messages: {} },
                { tag: "zh-CN", name: "简体中文", aliases: [], messages: {} },
              ],
            },
            gameStatus: { running: false, pid: null, mode: null, startedEpoch: null, message: "Idle" },
            activeEnv: {},
            notice: "Browser dev preview (simulated IPC — real Rust backend runs inside Tauri)",
          };
        case "load_all_settings":
        case "reload_all_settings":
          return snap;
        case "save_settings_patch": {
          const p = (args.patch ?? {}) as Record<string, Record<string, string>>;
          if (p.settings) Object.assign(snap.settings, p.settings);
          if (p.layer) Object.assign(snap.layer, p.layer);
          if (p.menu) Object.assign(snap.menu, p.menu);
          if (p.controls) Object.assign(snap.controls, p.controls);
          return snap;
        }
        case "hardware_info":
          return hw;
        case "doctor_run":
          return {
            hardware: hw,
            devModeEnabled: true,
            powerPlanName: "High performance",
            powerPlanGuid: null,
            proxyDllsFound: [],
            checks: [
              { id: "gpu", title: "GPU Adapter (Arc B580)", severity: "ok", detail: "Intel(R) Arc(TM) B580 Graphics (12 GB, ReBAR Enabled)", action: null },
              { id: "driver", title: "Driver Version", severity: "ok", detail: "32.0.101.9175 pinned", action: null },
              { id: "dev_mode", title: "Windows Developer Mode", severity: "ok", detail: "Enabled", action: null },
              { id: "rebar", title: "Resizable BAR", severity: "ok", detail: "Enabled (GPUUploadHeapSupported)", action: null },
              { id: "ram", title: "System RAM / Commit", severity: "ok", detail: "32 GB RAM / 40 GB commit", action: null },
              { id: "cache", title: "Shader Cache", severity: "ok", detail: "13.0 GiB warm", action: null },
              { id: "agility_sdk", title: "D3D12 Agility SDK", severity: "problem", detail: "D3D12Core.dll missing from bin\\D3D12\\.", action: null },
              { id: "power", title: "Power Plan", severity: "ok", detail: "High performance", action: null },
            ],
          };
        case "sdk_scan":
          return {
            dlls: [
              { name: "libxess.dll", vendor: "intelXess", found: true, path: "D:\\Runners\\bin\\xess\\libxess.dll", sizeBytes: 18500000, sha256: "a1b2c3d4e5f60718293a4b5c6d7e8f90", fileVersion: "2.0.1.0", productName: "Intel XeSS" },
              { name: "libxess_fg.dll", vendor: "intelXess", found: true, path: "D:\\Runners\\bin\\xess\\libxess_fg.dll", sizeBytes: 12400000, sha256: "b2c3d4e5f60718293a4b5c6d7e8f90a1", fileVersion: "2.0.1.0", productName: "Intel XeSS-FG" },
              { name: "libxell.dll", vendor: "intelXess", found: true, path: "D:\\Runners\\bin\\xess\\libxell.dll", sizeBytes: 980000, sha256: "c3d4e5f60718293a4b5c6d7e8f90a1b2", fileVersion: "1.1.0.0", productName: "Intel XeLL" },
              { name: "amd_fidelityfx_loader_dx12.dll", vendor: "amdFsr", found: false, path: null, sizeBytes: null, sha256: null, fileVersion: null, productName: null },
              { name: "amd_fidelityfx_upscaler_dx12.dll", vendor: "amdFsr", found: false, path: null, sizeBytes: null, sha256: null, fileVersion: null, productName: null },
              { name: "amd_fidelityfx_framegeneration_dx12.dll", vendor: "amdFsr", found: false, path: null, sizeBytes: null, sha256: null, fileVersion: null, productName: null },
              { name: "nvngx_dlss.dll", vendor: "nvidiaDlss", found: false, path: null, sizeBytes: null, sha256: null, fileVersion: null, productName: null },
            ],
            xessSrReady: true,
            xessFgReady: true,
            fsrSrReady: false,
            fsrFgReady: false,
            dlssSrReady: false,
            dlssFgReady: false,
          };
        case "cache_info":
          return {
            cache: { path: "D:\\Runners\\larp-v03-m0-test\\cache", exists: true, totalBytes: 13_958_643_712, fileCount: 99201 },
            pipelineCache: { path: "D:\\Runners\\larp-v03-m0-test\\cache\\pipelines", exists: true, totalBytes: 420_000_000, fileCount: 14 },
            totalBytes: 14_378_643_712,
            staleFiles: 412,
            staleBytes: 1_288_490_188,
          };
        case "clean_compiled_cache":
          return { removedFiles: 12450, freedBytes: 8_589_934_592 };
        case "prune_old_cache":
          return { removedFiles: 412, freedBytes: 1_288_490_188 };
        case "list_bench_reports":
          return benchReports;
        case "discover_bench_route":
          return {
            path: "D:\\Runners\\routes\\virage-reference.json",
            name: "virage-reference",
            zoneCount: 6,
            zoneNames: ["island-road", "downtown", "coast", "bridge-run", "night-strip", "harbor-pan"],
          };
        case "bench_status":
          return { running: false, status: "idle", routeName: "", currentZoneIndex: 0, totalZones: 0, currentZoneName: "", completedZones: [], elapsedMs: 0, shotsEnabled: false, reportPath: null, message: "" };
        case "virage_package_status":
          return {
            installed: false,
            version: "v1.1.2",
            packageName: "virage-v1.1.2-headless-win-x64",
            packageDir: "D:\\Runners\\data\\virage\\package\\v1.1.2",
            modulePath: null,
            moduleSha256: null,
            expectedModuleSha256: "2580427766ef25a444a428f999bb4827416abc5f7e747dc63c3ab61119255116",
            expectedZipSize: 5_167_057,
            hasValidatorApp: false,
            error: "PortWatch VIrage v1.1.2 package is not installed yet.",
          };
        case "virage_download_package":
          return {
            installed: true,
            version: "v1.1.2",
            packageName: "virage-v1.1.2-headless-win-x64",
            packageDir: "D:\\Runners\\data\\virage\\package\\v1.1.2",
            modulePath: "D:\\Runners\\data\\virage\\package\\v1.1.2\\mods\\VIrage.asi",
            moduleSha256: "2580427766ef25a444a428f999bb4827416abc5f7e747dc63c3ab61119255116",
            expectedModuleSha256: "2580427766ef25a444a428f999bb4827416abc5f7e747dc63c3ab61119255116",
            expectedZipSize: 5_167_057,
            hasValidatorApp: true,
            error: null,
          };
        case "virage_cancel_download":
        case "stop_virage_benchmark":
          return false;
        case "virage_status":
          return {
            running: false,
            status: "idle",
            mode: null,
            preset: "",
            route: "",
            downloadedBytes: 0,
            totalBytes: 5_167_057,
            elapsedMs: 0,
            sessionDir: null,
            message: "",
          };
        case "start_virage_benchmark":
          return {
            running: true,
            status: "running",
            mode: args.mode ?? "quick",
            preset: args.mode === "portWatchReference" ? "portwatch-series-s" : "custom",
            route: args.mode === "portWatchReference" ? "tracks/virage-reference.toml" : "routes/city_60s.flight",
            downloadedBytes: 5_167_057,
            totalBytes: 5_167_057,
            elapsedMs: 0,
            sessionDir: "D:\\Runners\\data\\virage\\sessions\\preview",
            message: "Preview run started.",
          };
        case "list_virage_sessions":
          return [];
        case "open_virage_sessions_folder":
          return "D:\\Runners\\data\\virage\\sessions";
        case "preset_preview":
          return [
            { file: "settings.ini", key: "global_illumination_quality", current: "high", target: "medium", when: "reset" },
            { file: "settings.ini", key: "water_reflection_res_x", current: "1024", target: "512", when: "now" },
            { file: "settings.ini", key: "rt_dynamic_shadows", current: "on", target: "off", when: "now" },
          ];
        case "list_save_slots":
          return [
            { xuid: "0001", scid: "0001", containerDir: "", containerName: "Slot0", displayName: "Story Save 1", label: "Slot 1", version: 12, sizeKib: 4096, modifiedEpoch: 1797600000, isSarc: true },
            { xuid: "0001", scid: "0001", containerDir: "", containerName: "Slot1", displayName: "Story Save 2", label: "Slot 2", version: 12, sizeKib: 4288, modifiedEpoch: 1797595000, isSarc: true },
          ];
        case "list_profiles":
          return [{ name: "default", active: true, slotCount: 1, lastModifiedEpoch: 1797600000 }];
        case "list_snapshots":
          return [
            { id: "snap-manual-1", titleId: "7952987A", trigger: "manual", createdEpoch: 1797600000, fileCount: 3, totalBytes: 4194304 },
            { id: "snap-auto-1", titleId: "7952987A", trigger: "before_launch", createdEpoch: 1797590000, fileCount: 3, totalBytes: 4194304 },
          ];
        case "prune_old_auto_snapshots":
          return 0;
        case "set_onboarding_state":
          if (args.firstRunCompleted != null) state.firstRunCompleted = args.firstRunCompleted;
          if (args.setupChecklistDismissed != null) state.setupChecklistDismissed = args.setupChecklistDismissed;
          return { ...state };
        case "read_splash":
        case "read_custom_hero_banner":
        case "diagnose_last_crash":
          return null;
        case "plugin:event|listen":
          return nextCb++;
        case "plugin:event|unlisten":
        case "set_window_chrome":
          return null;
        default:
          return null;
      }
    },
  };
}
