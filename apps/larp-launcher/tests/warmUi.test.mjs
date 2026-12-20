import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { computeWarmPercent, isShadersReady } from "../src/lib/warm.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcRoot = path.resolve(__dirname, "../src");

test("computeWarmPercent floors progress and never displays 100% before completion", () => {
  assert.equal(computeWarmPercent("pipelines", 0, 20000, false), 0);
  assert.equal(computeWarmPercent("pipelines", 19999, 20000, false), 99);
  assert.equal(computeWarmPercent("pipelines", 19999999, 20000000, false), 99);
  assert.equal(computeWarmPercent("pipelines", 20000, 20000, false), 100);
  assert.equal(computeWarmPercent("done", 20000, 20000, false), 100);
  assert.equal(computeWarmPercent("done", 0, 0, false), 100);
  assert.equal(computeWarmPercent("done", 0, 0, true), 0);
  assert.equal(computeWarmPercent("shaders", 0, 0, false), 0);
});

test("isShadersReady stays false while warming even when cache bytes already exist", () => {
  assert.equal(isShadersReady(true, true, 128 * 1024 * 1024), false);
  assert.equal(isShadersReady(false, true, 128 * 1024 * 1024), true);
  assert.equal(isShadersReady(false, true, 0), false);
  assert.equal(isShadersReady(false, false, 128 * 1024 * 1024), false);
  assert.equal(isShadersReady(false, undefined, 128 * 1024 * 1024), false);
});

test("PlayPage and WarmProgressCard wire warm UI helpers directly", () => {
  const play = fs.readFileSync(path.join(srcRoot, "pages/PlayPage.tsx"), "utf8");
  assert.ok(play.includes("isShadersReady(ctx.warming, ctx.cacheInfo?.cache?.exists, cacheBytes)"));

  const card = fs.readFileSync(path.join(srcRoot, "components/WarmProgressCard.tsx"), "utf8");
  assert.ok(card.includes("computeWarmPercent(wp.stage, wp.done, wp.total, isNoCatalog)"));
  assert.ok(!card.includes("Math.round((wp.done / wp.total) * 100)"));
});
