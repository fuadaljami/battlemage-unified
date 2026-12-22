import test from "node:test";
import assert from "node:assert/strict";
import {
  defaultDispatchOverlapForHardware,
  effectiveDispatchOverlap,
  normalizeDispatchOverlap,
} from "../src/lib/launchPrefs.ts";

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

test("Compute Overlap defaults to skinning on Intel Arc and stays off on non-Intel or null hardware", () => {
  const b580 = makeHw(0x8086, 0xe20b, 12288, false);
  const b570 = makeHw(0x8086, 0xe20c, 10240, false);
  const a750 = makeHw(0x8086, 0x56a1, 8192, false);
  const a770 = makeHw(0x8086, 0x56a0, 16384, false);
  const uma130v = makeHw(0x8086, 0x64a0, 128, true);
  const rtx5060 = makeHw(0x10de, 0x2d05, 8192, false);
  const rx7600 = makeHw(0x1002, 0x7480, 8192, false);

  for (const hw of [b580, b570, a750, a770, uma130v]) {
    assert.equal(defaultDispatchOverlapForHardware(hw), "skinning");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: null }, hw), "skinning");
    assert.equal(effectiveDispatchOverlap({}, hw), "skinning");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "off" }, hw), "off");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "skinning" }, hw), "skinning");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "all" }, hw), "all");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: " SKINNING " }, hw), "skinning");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "invalid" }, hw), "skinning");
  }

  for (const hw of [rtx5060, rx7600, null]) {
    assert.equal(defaultDispatchOverlapForHardware(hw), "off");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: null }, hw), "off");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "off" }, hw), "off");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "skinning" }, hw), "off");
    assert.equal(effectiveDispatchOverlap({ dispatchOverlap: "all" }, hw), "off");
  }

  assert.equal(normalizeDispatchOverlap("  ALL "), "all");
  assert.equal(normalizeDispatchOverlap("skinning"), "skinning");
  assert.equal(normalizeDispatchOverlap("Off"), "off");
  assert.equal(normalizeDispatchOverlap("bogus"), null);
  assert.equal(normalizeDispatchOverlap(null), null);
});
