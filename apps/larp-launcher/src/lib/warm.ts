/** Pure warm-progress percentage: floors and caps at 99% while items remain. */
export function computeWarmPercent(
  stage: string,
  done: number,
  total: number,
  isNoCatalog: boolean,
): number {
  if (total > 0) {
    const floored = Math.max(0, Math.floor((done / total) * 100));
    return done < total ? Math.min(99, floored) : Math.min(100, floored);
  }
  return stage === "done" && !isNoCatalog ? 100 : 0;
}

/** Whether the hero/telemetry badge should report shaders as ready. */
export function isShadersReady(
  warming: boolean,
  cacheExists: boolean | undefined,
  cacheBytes: number,
): boolean {
  return !warming && Boolean(cacheExists && cacheBytes > 0);
}

/** Formats elapsed warm time concisely (e.g. `42s`, `1m 24s`, `1h 02m`). */
export function formatWarmElapsed(elapsedMs: number): string {
  const totalSecs = Math.max(0, Math.floor(elapsedMs / 1000));
  if (totalSecs < 60) {
    return `${totalSecs}s`;
  }
  const mins = Math.floor(totalSecs / 60);
  const secs = totalSecs % 60;
  if (mins < 60) {
    return `${mins}m ${String(secs).padStart(2, "0")}s`;
  }
  const hrs = Math.floor(mins / 60);
  const remMins = mins % 60;
  return `${hrs}h ${String(remMins).padStart(2, "0")}m`;
}

export interface WarmEtaSample {
  nowMs: number;
  done: number;
}

export interface WarmEtaState {
  stage: string;
  stageStartMs: number;
  stageStartDone: number;
  samples: WarmEtaSample[];
}

export interface WarmEtaUpdate {
  state: WarmEtaState;
  label: string;
}

const ETA_WINDOW_MS = 30_000;
const ETA_WARMUP_MS = 15_000;
const ETA_MIN_ITEMS = 50;

export function createWarmEtaState(): WarmEtaState {
  return {
    stage: "",
    stageStartMs: 0,
    stageStartDone: 0,
    samples: [],
  };
}

/** Rounds remaining seconds coarsely so ETA never looks deceptively exact. */
export function formatCoarseEtaSeconds(remainingSecs: number): string {
  const secs = Math.max(1, remainingSecs);
  if (secs < 60) {
    const rounded = Math.max(5, Math.round(secs / 5) * 5);
    if (rounded >= 60) return "~1 min left";
    return `~${rounded}s left`;
  }
  const mins = Math.max(1, Math.round(secs / 60));
  return `~${mins} min left`;
}

/**
 * Rolling-window (30s) per-stage ETA estimator.
 * - Resets cleanly on stage transitions (`shaders` -> `pipelines`) so Stage 1 speed never pollutes Stage 2.
 * - Shows `"Estimating..."` for the first 15s or `< 50` completed items in the current stage.
 * - Shows `"Finishing heavy pipelines..."` when `pct >= 98` or rolling throughput stalls to 0.
 */
export function updateWarmEta(
  prev: WarmEtaState,
  stage: string,
  done: number,
  total: number,
  nowMs: number,
  pct: number,
): WarmEtaUpdate {
  const reset = prev.stage !== stage || done < prev.stageStartDone;
  const stageStartMs = reset ? nowMs : prev.stageStartMs;
  const stageStartDone = reset ? done : prev.stageStartDone;
  const baseSamples = reset ? [] : prev.samples;

  // Record sample if first in stage or state progressed / time advanced.
  const last = baseSamples[baseSamples.length - 1];
  let samples: WarmEtaSample[];
  if (!last || nowMs > last.nowMs || done !== last.done) {
    const cutoff = nowMs - ETA_WINDOW_MS;
    const next = [...baseSamples, { nowMs, done }];
    // Keep the last sample at or before cutoff as the anchor, plus all samples inside window.
    let anchorIdx = 0;
    for (let i = 0; i < next.length - 1; i++) {
      if (next[i].nowMs <= cutoff) {
        anchorIdx = i;
      } else {
        break;
      }
    }
    samples = next.slice(anchorIdx);
  } else {
    samples = baseSamples;
  }

  const state: WarmEtaState = {
    stage,
    stageStartMs,
    stageStartDone,
    samples,
  };

  if (total <= 0) {
    return { state, label: "Estimating..." };
  }
  if (pct >= 98) {
    return { state, label: "Finishing heavy pipelines..." };
  }

  const stageElapsedMs = nowMs - stageStartMs;
  const stageCompleted = done - stageStartDone;
  if (stageElapsedMs < ETA_WARMUP_MS || stageCompleted < ETA_MIN_ITEMS) {
    return { state, label: "Estimating..." };
  }

  const first = samples[0];
  const latest = samples[samples.length - 1];
  const dtMs = latest ? latest.nowMs - first.nowMs : 0;
  const dd = latest ? latest.done - first.done : 0;
  if (dtMs <= 0 || dd <= 0) {
    return { state, label: "Finishing heavy pipelines..." };
  }

  const itemsPerSec = dd / (dtMs / 1000);
  const remaining = Math.max(0, total - done);
  const remainingSecs = remaining / itemsPerSec;
  return { state, label: formatCoarseEtaSeconds(remainingSecs) };
}
