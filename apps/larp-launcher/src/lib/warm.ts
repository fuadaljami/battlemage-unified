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
