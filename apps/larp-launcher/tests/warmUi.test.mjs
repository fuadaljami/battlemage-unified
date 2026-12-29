import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  computeWarmPercent,
  createWarmEtaState,
  formatCoarseEtaSeconds,
  formatWarmElapsed,
  isShadersReady,
  updateWarmEta,
} from "../src/lib/warm.ts";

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
  assert.ok(card.includes("formatWarmElapsed(liveElapsedMs)"));
  assert.ok(card.includes("ctx.warmEtaLabel"));

  const app = fs.readFileSync(path.join(srcRoot, "App.tsx"), "utf8");
  assert.ok(app.includes("updateWarmEta("));
});

test("formatWarmElapsed formats seconds, minutes, and hours concisely", () => {
  assert.equal(formatWarmElapsed(0), "0s");
  assert.equal(formatWarmElapsed(42_500), "42s");
  assert.equal(formatWarmElapsed(84_000), "1m 24s");
  assert.equal(formatWarmElapsed(3_720_000), "1h 02m");
});

test("updateWarmEta guards warmup (<5s or <10 items), resets on stage change, formats ~Xm Ys left, and handles >=98% tail", () => {
  // Warmup: < 5s -> Estimating...
  let s = createWarmEtaState();
  let r = updateWarmEta(s, "shaders", 0, 1000, 1000, 0);
  s = r.state;
  assert.equal(r.label, "Estimating...");

  r = updateWarmEta(s, "shaders", 50, 1000, 4_500, 5);
  s = r.state;
  assert.equal(r.label, "Estimating...");

  // Past 5s but < 10 items -> Estimating...
  r = updateWarmEta(s, "shaders", 9, 1000, 8_000, 1);
  s = r.state;
  assert.equal(r.label, "Estimating...");

  // Past 5s and >= 10 items -> smooth ~Xm Ys left ETA
  // 200 items in 20s = 10 items/s; 800 remaining = 80s -> ~1m 20s left
  r = updateWarmEta(s, "shaders", 200, 1000, 21_000, 20);
  s = r.state;
  assert.equal(r.label, "~1m 20s left");

  // Stage transition resets cleanly so Stage 1 speed never pollutes Stage 2
  r = updateWarmEta(s, "pipelines", 0, 5000, 22_000, 0);
  s = r.state;
  assert.equal(r.label, "Estimating...");

  // Still inside 5s warmup of Stage 2 even with 100 items done
  r = updateWarmEta(s, "pipelines", 100, 5000, 25_000, 2);
  s = r.state;
  assert.equal(r.label, "Estimating...");

  // After Stage 2 warmup, compute ETA from Stage 2 rolling window
  // From t=22_000 (0) to t=42_000 (200) -> 10 items/s, 4800 remaining -> 480s -> ~8m 0s left
  r = updateWarmEta(s, "pipelines", 200, 5000, 42_000, 4);
  s = r.state;
  assert.equal(r.label, "~8m 0s left");

  // Rolling throughput stall -> Finishing heavy pipelines...
  r = updateWarmEta(s, "pipelines", 200, 5000, 80_000, 4);
  s = r.state;
  assert.equal(r.label, "Finishing heavy pipelines...");

  // >= 98% tail message regardless of throughput
  r = updateWarmEta(s, "pipelines", 4950, 5000, 85_000, 99);
  assert.equal(r.label, "Finishing heavy pipelines...");

  // Smooth ~Xm Ys left / ~Xs left rounding
  assert.equal(formatCoarseEtaSeconds(42), "~40s left");
  assert.equal(formatCoarseEtaSeconds(355), "~5m 55s left");
  assert.equal(formatCoarseEtaSeconds(59), "~1m 0s left");
});
