import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { detectActivePreset } from "../src/lib/presets.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const launcherRoot = path.resolve(__dirname, "..");

test("ui.tsx registers frame_rate in SLIDER_SETTING_KEYS and devPreview exposes 20..=240", () => {
  const uiSrc = fs.readFileSync(path.join(launcherRoot, "src/components/ui.tsx"), "utf8");
  const match = uiSrc.match(/const SLIDER_SETTING_KEYS = new Set\(\[([\s\S]*?)\]\);/);
  assert.ok(match, "SLIDER_SETTING_KEYS definition must exist in ui.tsx");
  assert.match(match[1], /"frame_rate"/, "frame_rate must be registered in SLIDER_SETTING_KEYS");

  const previewSrc = fs.readFileSync(path.join(launcherRoot, "src/lib/devPreview.ts"), "utf8");
  assert.match(
    previewSrc,
    /makeSetting\(\s*"frame_rate"[\s\S]*?length:\s*221[\s\S]*?20\s*\+\s*i/,
    "devPreview frame_rate choices must span all 221 integers 20..=240",
  );
});

test("detectActivePreset keeps b580Smooth pinned to frame_rate=60 and classifies 144 as custom", () => {
  const base = {
    global_illumination_quality: "medium",
    lighting_quality: "low",
    directional_shadow_quality: "medium",
    local_shadow_quality: "low",
    reflection_quality: "low",
    volumetrics_quality: "low",
    rt_dynamic_shadows: "off",
    water_reflection_res_x: "512",
    object_detail_distance: "1",
    hair_gpu_memory_budget: "high",
    motion_blur: "off",
    frame_rate: "60",
  };
  assert.equal(detectActivePreset(base, "series-s"), "b580Smooth");
  assert.equal(detectActivePreset({ ...base, frame_rate: "144" }, "series-s"), "custom");
});
