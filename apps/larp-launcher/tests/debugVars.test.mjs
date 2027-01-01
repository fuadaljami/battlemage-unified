import test from "node:test";
import assert from "node:assert/strict";
import {
  CUSTOM_ENV_PATH_DENYLIST,
  DENIED_TICK_SUFFIXES,
  applyLaunchPrefsReset,
  effectiveAsyncCompute,
  escapeSingleQuoted,
  parseAndValidateCustomEnvText,
} from "../src/lib/launchPrefs.ts";

function makeHw(vendorId, deviceId, isUma = false, logicalCores = 16) {
  return {
    gpuName: "Test GPU",
    vendor:
      vendorId === 0x8086
        ? "intel"
        : vendorId === 0x10de
          ? "nvidia"
          : vendorId === 0x1002
            ? "amd"
            : "unknown",
    vendorId,
    deviceId,
    vramMb: 12288,
    isUma,
    localBudgetMb: 12288,
    driverVersion: "32.0.101.9261",
    rebarStatus: "Enabled",
    logicalCores,
    totalRamMb: 32768,
    commitLimitMb: 49152,
    osVersion: "Windows 11",
  };
}

test("3C-69 typed debug_vars allowlist: whitespace, mixed casing, valid typed values", () => {
  const b580 = makeHw(0x8086, 0xe20b, false);
  const res = parseAndValidateCustomEnvText(
    "# comment\n; comment\n  larp_controls = MNK \n  LaRp_DuAlSeNsE = 0 \nLARP_LIST_CUT=192\nLARP_RT=GI\nLARP_NO_LIVE_QUADS=depth_only\nLARP_ASYNC_COMPUTE_QUEUE=0\n",
    b580,
  );
  assert.equal(res.error, null);
  assert.deepEqual(res.env, {
    LARP_CONTROLS: "mnk",
    LARP_DUALSENSE: "0",
    LARP_LIST_CUT: "192",
    LARP_RT: "gi",
    LARP_NO_LIVE_QUADS: "depth_only",
    LARP_ASYNC_COMPUTE_QUEUE: "0",
  });
});

test("3C-69 rejects duplicate keys, case-folded duplicates, and alias collisions", () => {
  const b580 = makeHw(0x8086, 0xe20b, false);

  const dupExact = parseAndValidateCustomEnvText(
    "LARP_CONTROLS=mnk\nLARP_CONTROLS=pad\n",
    b580,
  );
  assert.ok(dupExact.error && /duplicate/i.test(dupExact.error));

  const dupCase = parseAndValidateCustomEnvText(
    "LARP_CONTROLS=mnk\nlarp_controls=pad\n",
    b580,
  );
  assert.ok(dupCase.error && /duplicate/i.test(dupCase.error));

  const aliasCollision = parseAndValidateCustomEnvText(
    "LARP_FRAME_GENERATOR=xess\nLARP_FG_BACKEND=fsr\n",
    b580,
  );
  assert.ok(aliasCollision.error && /alias/i.test(aliasCollision.error));
});

test("3C-69 rejects TEQUILA_*, non-ASCII, NUL, malformed lines, unlisted keys, and denied values", () => {
  const b580 = makeHw(0x8086, 0xe20b, false);
  const unknownGpu = makeHw(0, 0, false);

  const cases = [
    ["TEQUILA_RT=gi", b580],
    ["tequila_controls=mnk", b580],
    ["LARP_CONTRÖLS=mnk", b580],
    ["LARP_LOG=тест", b580],
    ["LARP_CONTROLS=mnk\0", b580],
    ["LARP_CONTROLS", b580],
    ["LARP_SDL=0", b580],
    ["LARP_ASYNC_COMPUTE=1", b580],
    ["LARP_UNLISTED_FOO=1", b580],
    ["LARP_RT=off", b580],
    ["LARP_RT=0", b580],
    ["LARP_RT=false", b580],
    ["LARP_RT=no", b580],
    ["LARP_RT=none", b580],
    ["LARP_RT=disabled", b580],
    ["LARP_LIST_CUT=193", b580],
    ["LARP_LIST_CUT=512", b580],
    ["LARP_LIST_CUT=0", b580],
    ["LARP_LIST_CUT=-4", b580],
    ["LARP_LIST_CUT=abc", b580],
    ["LARP_NO_LIVE_QUADS=all", b580],
    ["LARP_NO_LIVE_QUADS=ALL", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=1", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=on", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=true", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=yes", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=auto", b580],
    ["LARP_ASYNC_COMPUTE_QUEUE=1", unknownGpu],
    ["LARP_ASYNC_COMPUTE_QUEUE=1", undefined],
    ["LARP_ASYNC_COMPUTE_QUEUE=on", undefined],
    ["LARP_ASYNC_COMPUTE_QUEUE=true", undefined],
    ["LARP_ASYNC_COMPUTE_QUEUE=yes", undefined],
    ["LARP_ASYNC_COMPUTE_QUEUE=auto", undefined],
    ["LARP_ASYNC_COMPUTE_QUEUE=1", null],
    ["LARP_ASYNC_COMPUTE_QUEUE=auto", null],
    ["LARP_LOG=info; calc.exe", b580],
  ];

  for (const [line, hw] of cases) {
    const res = parseAndValidateCustomEnvText(line, hw);
    assert.ok(res.error, `expected '${line}' to be rejected`);
  }

  // Disabling LARP_ASYNC_COMPUTE_QUEUE remains valid when hw is undefined/null.
  for (const hw of [undefined, null]) {
    for (const val of ["0", "off"]) {
      const ok = parseAndValidateCustomEnvText(`LARP_ASYNC_COMPUTE_QUEUE=${val}`, hw);
      assert.equal(ok.error, null, `expected hw=${hw} to allow ${val}`);
      assert.equal(ok.env.LARP_ASYNC_COMPUTE_QUEUE, val);
    }
  }

  // Strict decimal float parser parity with Rust f64::from_str.
  for (const badFloat of ["0x1", "0X1", "0b1", "0o1", ".", "1e"]) {
    const res = parseAndValidateCustomEnvText(`LARP_MIP_BIAS=${badFloat}`, b580);
    assert.ok(res.error, `expected float '${badFloat}' to be rejected`);
  }
  for (const okFloat of ["1", "1.5", ".5", "1.", "1e-1"]) {
    const res = parseAndValidateCustomEnvText(`LARP_MIP_BIAS=${okFloat}`, b580);
    assert.equal(res.error, null, `expected float '${okFloat}' to be accepted`);
    assert.equal(res.env.LARP_MIP_BIAS, okFloat);
  }

  // Managed path vars (including LARP_PIPELINE_CACHE_DIR) rejected
  for (const pathKey of CUSTOM_ENV_PATH_DENYLIST) {
    const res = parseAndValidateCustomEnvText(`${pathKey}=C:\\hijack`, b580);
    assert.ok(res.error, `expected managed path key '${pathKey}' to be rejected`);
  }

  // All 7 Astra Appendix A LARP_TICK_* keys rejected
  assert.equal(DENIED_TICK_SUFFIXES.size, 7);
  for (const suffix of DENIED_TICK_SUFFIXES) {
    const key = `LARP_TICK_${suffix}`;
    const res = parseAndValidateCustomEnvText(`${key}=1`, b580);
    assert.ok(res.error, `expected Astra Appendix A key '${key}' to be rejected`);
  }

  // Discrete NVIDIA accepts LARP_ASYNC_COMPUTE_QUEUE=1 in parser
  const rtx5060 = makeHw(0x10de, 0x2d05, false);
  const nvRes = parseAndValidateCustomEnvText("LARP_ASYNC_COMPUTE_QUEUE=1", rtx5060);
  assert.equal(nvRes.error, null);
  assert.equal(nvRes.env.LARP_ASYNC_COMPUTE_QUEUE, "1");
});

test("3C-69 single-quote escaping, post-Intel async compute state, cancellation, and explicit reset scopes", () => {
  assert.equal(escapeSingleQuoted("plain"), "'plain'");
  assert.equal(escapeSingleQuoted("it's a test"), "'it'\\''s a test'");
  assert.equal(escapeSingleQuoted("a\r\nb\0c"), "'abc'");

  const b580 = makeHw(0x8086, 0xe20b, false, 16);
  const rtx5060 = makeHw(0x10de, 0x2d05, false, 16);
  const intelEff = effectiveAsyncCompute(
    { customEnv: { LARP_ASYNC_COMPUTE_QUEUE: "1" } },
    b580,
  );
  assert.equal(intelEff.requested, true);
  assert.equal(intelEff.effective, false);
  assert.equal(intelEff.vetoed, true);

  // NVIDIA with > 5 default workers (16T -> 8 workers) still vetoes async compute
  const nvGt5 = effectiveAsyncCompute(
    { customEnv: { LARP_ASYNC_COMPUTE_QUEUE: "1" } },
    rtx5060,
  );
  assert.equal(nvGt5.effective, false);
  assert.equal(nvGt5.vetoed, true);

  // NVIDIA with explicit 5 workers allows async compute
  const nv5 = effectiveAsyncCompute(
    { customEnv: { LARP_ASYNC_COMPUTE_QUEUE: "1", LARP_SUBRENDER_WORKERS: "5" } },
    rtx5060,
  );
  assert.equal(nv5.effective, true);
  assert.equal(nv5.vetoed, false);

  // Unknown CPU (logicalCores === 0) fails closed even on discrete NVIDIA
  const rtx5060Cpu0 = makeHw(0x10de, 0x2d05, false, 0);
  const nvCpu0 = effectiveAsyncCompute(
    { customEnv: { LARP_ASYNC_COMPUTE_QUEUE: "1", LARP_SUBRENDER_WORKERS: "5" } },
    rtx5060Cpu0,
  );
  assert.equal(nvCpu0.effective, false);
  assert.equal(nvCpu0.vetoed, true);

  const initial = {
    skipToIis: true,
    consoleOverride: "series-x",
    streamBudgetOverride: null,
    cardBudgetOverride: null,
    liteRt: true,
    dispatchOverlap: "all",
    customEnv: { LARP_CONTROLS: "mnk" },
  };

  // Cancelled reset mutates nothing
  const cancelled = applyLaunchPrefsReset(initial, "launchPrefs", false);
  assert.equal(cancelled.cancelled, true);
  assert.equal(cancelled.applied, false);
  assert.deepEqual(cancelled.nextLaunch, initial);

  // DebugVars reset clears ONLY customEnv
  const dbgOnly = applyLaunchPrefsReset(initial, "debugVars", true);
  assert.equal(dbgOnly.applied, true);
  assert.equal(dbgOnly.touchesGameSettings, false);
  assert.deepEqual(dbgOnly.nextLaunch.customEnv, {});
  assert.equal(dbgOnly.nextLaunch.skipToIis, true);
  assert.equal(dbgOnly.nextLaunch.consoleOverride, "series-x");

  // LaunchPrefs reset clears all launch prefs & customEnv, does not touch gameSettings
  const launchReset = applyLaunchPrefsReset(initial, "launchPrefs", true);
  assert.equal(launchReset.applied, true);
  assert.equal(launchReset.touchesGameSettings, false);
  assert.equal(launchReset.nextLaunch.skipToIis, false);
  assert.equal(launchReset.nextLaunch.consoleOverride, null);
  assert.deepEqual(launchReset.nextLaunch.customEnv, {});

  // GameSettings reset touches gameSettings only and keeps launchPrefs intact
  const gameReset = applyLaunchPrefsReset(initial, "gameSettings", true);
  assert.equal(gameReset.applied, true);
  assert.equal(gameReset.touchesGameSettings, true);
  assert.deepEqual(gameReset.nextLaunch, initial);
});
