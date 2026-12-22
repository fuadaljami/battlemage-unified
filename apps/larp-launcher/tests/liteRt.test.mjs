import test from "node:test";
import assert from "node:assert/strict";
import { defaultLiteRtForHardware, effectiveLiteRt } from "../src/lib/launchPrefs.ts";

function makeHw(vendorId, deviceId, vramMb, isUma = false) {
  return {
    gpuName: "Test GPU",
    vendor: vendorId === 0x8086 ? "intel" : vendorId === 0x10de ? "nvidia" : "amd",
    vendorId,
    deviceId,
    vramMb,
    isUma,
    localBudgetMb: vramMb,
    driverVersion: "32.0.101.9175",
    rebarStatus: "Enabled",
    logicalCores: 16,
    totalRamMb: 32768,
    commitLimitMb: 40960,
    osVersion: "Windows 11",
  };
}

test("Lite RT defaults ON only for discrete 8 GB Intel Arc Alchemist", () => {
  const a750 = makeHw(0x8086, 0x56a1, 8192, false);
  const a580 = makeHw(0x8086, 0x56a2, 8192, false);
  const a770_16 = makeHw(0x8086, 0x56a0, 16384, false);
  const b580 = makeHw(0x8086, 0xe20b, 12288, false);
  const b570 = makeHw(0x8086, 0xe20c, 10240, false);
  const lunarLake = makeHw(0x8086, 0x64a0, 128, true);
  const rtx5060 = makeHw(0x10de, 0x2d05, 8192, false);
  const rx7600 = makeHw(0x1002, 0x7480, 8192, false);

  assert.equal(defaultLiteRtForHardware(a750), true);
  assert.equal(defaultLiteRtForHardware(a580), true);
  assert.equal(defaultLiteRtForHardware(a770_16), false);
  assert.equal(defaultLiteRtForHardware(b580), false);
  assert.equal(defaultLiteRtForHardware(b570), false);
  assert.equal(defaultLiteRtForHardware(lunarLake), false);
  assert.equal(defaultLiteRtForHardware(rtx5060), false);
  assert.equal(defaultLiteRtForHardware(rx7600), false);
  assert.equal(defaultLiteRtForHardware(null), false);

  // Explicit user toggle overrides hardware defaults in both directions.
  assert.equal(effectiveLiteRt({ liteRt: null }, a750), true);
  assert.equal(effectiveLiteRt({ liteRt: false }, a750), false);
  assert.equal(effectiveLiteRt({ liteRt: null }, b580), false);
  assert.equal(effectiveLiteRt({ liteRt: true }, b580), true);
  assert.equal(effectiveLiteRt({ liteRt: true }, rtx5060), true);
});
