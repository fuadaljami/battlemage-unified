import test from "node:test";
import assert from "node:assert/strict";
import {
  createBootstrapHydrator,
  formatExtrasStatusMessage,
  INITIAL_EXTRAS_STATUS,
  isAnyExtrasLoading,
} from "../src/lib/bootstrapHydration.ts";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeHarness(overrides = {}) {
  const events = [];
  const state = {
    bootstrap: null,
    settings: null,
    unlockedCount: 0,
    recommended: null,
    slots: null,
    profiles: null,
    snapshots: null,
    cache: null,
    sdk: null,
    hardware: null,
    splash: undefined,
    logo: undefined,
    extrasStatus: { ...INITIAL_EXTRAS_STATUS },
  };

  const defaults = {
    bootstrap: () => Promise.resolve({ id: "boot" }),
    loadAllSettings: () => Promise.resolve({ settings: { language: "en" } }),
    presetPreviewRecommended: () => Promise.resolve([{ key: "upscaler", target: "xess" }]),
    listSaveSlots: () => Promise.resolve([{ containerName: "slot0" }]),
    listProfiles: () => Promise.resolve([{ name: "default" }]),
    listSnapshots: () => Promise.resolve([{ id: "snap1" }]),
    cacheInfo: () => Promise.resolve({ totalBytes: 1024 }),
    sdkScan: () => Promise.resolve({ xessSrReady: true }),
    hardwareInfo: () => Promise.resolve({ gpuName: "Intel Arc B580", vendor: "intel" }),
    readSplash: (kind) => Promise.resolve(`data:image/png;base64,${kind}`),
  };

  const hydrator = createBootstrapHydrator(
    { ...defaults, ...overrides },
    {
      onBootstrap: (b) => {
        state.bootstrap = b;
        events.push("bootstrap");
      },
      onSettings: (s) => {
        state.settings = s;
        events.push("settings");
      },
      onShellUnlocked: () => {
        state.unlockedCount += 1;
        events.push("shellUnlocked");
      },
      onRecommended: (r) => {
        state.recommended = r;
        events.push("recommended");
      },
      onSaves: (p) => {
        if (p.slots !== undefined) state.slots = p.slots;
        if (p.profiles !== undefined) state.profiles = p.profiles;
        if (p.snapshots !== undefined) state.snapshots = p.snapshots;
        events.push("saves");
      },
      onCache: (c) => {
        state.cache = c;
        events.push("cache");
      },
      onSdk: (s) => {
        state.sdk = s;
        events.push("sdk");
      },
      onHardware: (h) => {
        state.hardware = h;
        events.push("hardware");
      },
      onSplash: (src) => {
        state.splash = src;
        events.push("splash");
      },
      onLogo: (src) => {
        state.logo = src;
        events.push("logo");
      },
      onProbeState: (key, probeState) => {
        state.extrasStatus = { ...state.extrasStatus, [key]: probeState };
      },
    }
  );

  return { hydrator, state, events };
}

test("shell unlocks immediately after bootstrap + settings before background extras resolve", async () => {
  const hw = deferred();
  const sdk = deferred();
  const cache = deferred();
  const slots = deferred();
  const profiles = deferred();
  const snapshots = deferred();
  const recommended = deferred();
  const splash = deferred();
  const logo = deferred();

  const { hydrator, state, events } = makeHarness({
    hardwareInfo: () => hw.promise,
    sdkScan: () => sdk.promise,
    cacheInfo: () => cache.promise,
    listSaveSlots: () => slots.promise,
    listProfiles: () => profiles.promise,
    listSnapshots: () => snapshots.promise,
    presetPreviewRecommended: () => recommended.promise,
    readSplash: (kind) => (kind === "splash" ? splash.promise : logo.promise),
  });

  await hydrator.hydrateShell();

  assert.equal(state.unlockedCount, 1);
  assert.deepEqual(events, ["bootstrap", "settings", "shellUnlocked"]);
  assert.equal(state.hardware, null);
  assert.equal(state.sdk, null);
  assert.equal(state.cache, null);
  assert.equal(isAnyExtrasLoading(state.extrasStatus), true);
  assert.equal(
    formatExtrasStatusMessage(state.extrasStatus),
    "Checking hardware, SDKs, cache & saves…"
  );

  slots.resolve([{ containerName: "s1" }]);
  profiles.resolve([{ name: "default" }]);
  snapshots.resolve([]);
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(state.extrasStatus.saves, "ready");
  assert.equal(formatExtrasStatusMessage(state.extrasStatus), "Checking hardware, SDKs & cache…");

  cache.resolve({ totalBytes: 4096 });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(state.extrasStatus.cache, "ready");
  assert.equal(formatExtrasStatusMessage(state.extrasStatus), "Checking hardware & SDKs…");

  sdk.resolve({ xessSrReady: true });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(state.extrasStatus.sdk, "ready");
  assert.equal(formatExtrasStatusMessage(state.extrasStatus), "Checking hardware…");

  hw.resolve({ gpuName: "Intel Arc B580", vendor: "intel" });
  recommended.resolve([]);
  splash.resolve("splash-uri");
  logo.resolve("logo-uri");
  await hydrator.waitForBackground();

  assert.equal(isAnyExtrasLoading(state.extrasStatus), false);
  assert.equal(formatExtrasStatusMessage(state.extrasStatus), null);
  assert.deepEqual(state.hardware, { gpuName: "Intel Arc B580", vendor: "intel" });
  assert.equal(state.splash, "splash-uri");
  assert.equal(state.logo, "logo-uri");
});

test("individual probe errors do not block shell unlock or healthy sibling probes", async () => {
  const { hydrator, state } = makeHarness({
    loadAllSettings: () => Promise.reject(new Error("transient ini lock")),
    sdkScan: () => Promise.reject(new Error("sdk scan failed")),
    hardwareInfo: () => Promise.reject(new Error("wmi timeout")),
  });

  await hydrator.hydrateShell();
  await hydrator.waitForBackground();

  assert.equal(state.unlockedCount, 1);
  assert.equal(state.settings, null);
  assert.equal(state.extrasStatus.sdk, "error");
  assert.equal(state.extrasStatus.hardware, "error");
  assert.equal(state.extrasStatus.cache, "ready");
  assert.equal(state.extrasStatus.saves, "ready");
  assert.equal(state.extrasStatus.recommended, "ready");
  assert.equal(state.extrasStatus.assets, "ready");
  assert.equal(isAnyExtrasLoading(state.extrasStatus), false);
  assert.deepEqual(state.cache, { totalBytes: 1024 });
});

test("bootstrap rejection fails hydrateShell without unlocking shell", async () => {
  const { hydrator, state } = makeHarness({
    bootstrap: () => Promise.reject(new Error("ipc offline")),
  });

  await assert.rejects(() => hydrator.hydrateShell(), /ipc offline/);
  assert.equal(state.unlockedCount, 0);
  assert.equal(isAnyExtrasLoading(state.extrasStatus), false);
});

test("stale refresh responses and errors are ignored race-safely", async () => {
  const hw1 = deferred();
  const hw2 = deferred();
  const cache1 = deferred();
  const cache2 = deferred();
  let hwCall = 0;
  let cacheCall = 0;

  const { hydrator, state } = makeHarness({
    hardwareInfo: () => (++hwCall === 1 ? hw1.promise : hw2.promise),
    cacheInfo: () => (++cacheCall === 1 ? cache1.promise : cache2.promise),
  });

  const p1 = hydrator.refreshBackground();
  const p2 = hydrator.refreshBackground();

  hw2.resolve({ gpuName: "New GPU", vendor: "intel" });
  cache2.resolve({ totalBytes: 9999 });
  await p2;

  assert.deepEqual(state.hardware, { gpuName: "New GPU", vendor: "intel" });
  assert.deepEqual(state.cache, { totalBytes: 9999 });
  assert.equal(state.extrasStatus.cache, "ready");

  // Stale #1 resolves with outdated GPU and rejects cache after #2 already committed
  hw1.resolve({ gpuName: "Stale GPU", vendor: "amd" });
  cache1.reject(new Error("stale cache timeout"));
  await p1;

  assert.deepEqual(state.hardware, { gpuName: "New GPU", vendor: "intel" });
  assert.deepEqual(state.cache, { totalBytes: 9999 });
  assert.equal(state.extrasStatus.hardware, "ready");
  assert.equal(state.extrasStatus.cache, "ready");
});

test("stale failed shell bootstrap is ignored when superseded by a newer refresh", async () => {
  const boot1 = deferred();
  const boot2 = deferred();
  let call = 0;

  const { hydrator, state } = makeHarness({
    bootstrap: () => (++call === 1 ? boot1.promise : boot2.promise),
  });

  const first = hydrator.hydrateShell();
  const second = hydrator.hydrateShell();

  boot2.resolve({ id: "boot-v2" });
  await second;
  assert.deepEqual(state.bootstrap, { id: "boot-v2" });
  assert.equal(state.unlockedCount, 1);

  boot1.reject(new Error("stale boot error"));
  await first; // must NOT throw because it was superseded
  assert.deepEqual(state.bootstrap, { id: "boot-v2" });
  assert.equal(state.unlockedCount, 1);
  await hydrator.waitForBackground();
});

test("dispose and reactivate suppresses pre-unmount in-flight updates (StrictMode safe)", async () => {
  const boot1 = deferred();
  const boot2 = deferred();
  const hw1 = deferred();
  const hw2 = deferred();
  let bootCall = 0;
  let hwCall = 0;

  const { hydrator, state } = makeHarness({
    bootstrap: () => (++bootCall === 1 ? boot1.promise : boot2.promise),
    hardwareInfo: () => (++hwCall === 1 ? hw1.promise : hw2.promise),
  });

  // Mount 1: shell resolves and starts background probes, then unmounts before hw1 finishes.
  hydrator.activate();
  const mount1 = hydrator.hydrateShell();
  boot1.resolve({ id: "mount1-stale" });
  await mount1;
  assert.equal(state.unlockedCount, 1);
  assert.deepEqual(state.bootstrap, { id: "mount1-stale" });
  hydrator.dispose();
  assert.equal(hydrator.isDisposed(), true);

  // Mount 2 (StrictMode remount): fresh shell + background probes succeed.
  hydrator.activate();
  assert.equal(hydrator.isDisposed(), false);
  const mount2 = hydrator.hydrateShell();
  boot2.resolve({ id: "mount2" });
  await mount2;
  hw2.resolve({ gpuName: "Mount2 GPU", vendor: "intel" });
  await hydrator.waitForBackground();

  // Pre-unmount hw1 finally resolves late — must be ignored!
  hw1.resolve({ gpuName: "Mount1 Stale", vendor: "nvidia" });
  await Promise.resolve();
  await Promise.resolve();

  assert.deepEqual(state.bootstrap, { id: "mount2" });
  assert.deepEqual(state.hardware, { gpuName: "Mount2 GPU", vendor: "intel" });
  assert.equal(state.unlockedCount, 2);
});
