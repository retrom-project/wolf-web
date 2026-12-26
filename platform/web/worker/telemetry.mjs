// Worker-side on-demand runtime telemetry aggregator for wolf-worker.mjs.
// Zero-overhead when HUD is hidden: fixed typed-array ring buffer records lightweight frame timing
// without heap allocation, WASM serialization, or postMessage traffic until explicitly enabled
// (`setEnabled(true)`) or queried on demand (`buildSnapshot()`).

export const TELEMETRY_PUSH_INTERVAL_MS = 500;
export const PERF_WINDOW_FRAMES = 60;

export function createWorkerTelemetry({
  post,
  getSession,
  getAudioStats,
  now = () => performance.now(),
  setIntervalFn = (...args) => globalThis.setInterval(...args),
  clearIntervalFn = id => globalThis.clearInterval(id),
}) {
  const frameTimestampsMs = new Float64Array(PERF_WINDOW_FRAMES);
  const frameCostMs = new Float64Array(PERF_WINDOW_FRAMES);
  const sortScratch = new Float64Array(PERF_WINDOW_FRAMES);
  let sampleCursor = 0;
  let sampleCount = 0;
  let enabled = false;
  let pushTimer = 0;

  function recordFrame(timestampMs, tickRenderMs) {
    if (!Number.isFinite(timestampMs)) return;
    frameTimestampsMs[sampleCursor] = timestampMs;
    frameCostMs[sampleCursor] = Number.isFinite(tickRenderMs) && tickRenderMs >= 0 ? tickRenderMs : 0;
    sampleCursor = (sampleCursor + 1) % PERF_WINDOW_FRAMES;
    if (sampleCount < PERF_WINDOW_FRAMES) {
      sampleCount += 1;
    }
  }

  function computePerfMetrics() {
    if (sampleCount === 0) {
      return {fps: 0, avgFrameMs: 0, p95FrameMs: 0, sampleCount: 0};
    }
    let sumCost = 0;
    for (let i = 0; i < sampleCount; i += 1) {
      const cost = frameCostMs[i];
      sortScratch[i] = cost;
      sumCost += cost;
    }
    const sorted = sortScratch.subarray(0, sampleCount);
    sorted.sort();
    const p95Idx = Math.min(sampleCount - 1, Math.max(0, Math.ceil(sampleCount * 0.95) - 1));
    const avgFrameMs = sumCost / sampleCount;
    const p95FrameMs = sorted[p95Idx];

    let fps = 0;
    if (sampleCount >= 2) {
      const oldestIdx = sampleCount < PERF_WINDOW_FRAMES ? 0 : sampleCursor;
      const newestIdx = (sampleCursor + PERF_WINDOW_FRAMES - 1) % PERF_WINDOW_FRAMES;
      const spanMs = frameTimestampsMs[newestIdx] - frameTimestampsMs[oldestIdx];
      if (Number.isFinite(spanMs) && spanMs > 0) {
        fps = ((sampleCount - 1) * 1000) / spanMs;
      }
    }
    return {
      fps: Number.isFinite(fps) && fps >= 0 ? Math.round(fps * 100) / 100 : 0,
      avgFrameMs: Number.isFinite(avgFrameMs) ? Math.round(avgFrameMs * 100) / 100 : 0,
      p95FrameMs: Number.isFinite(p95FrameMs) ? Math.round(p95FrameMs * 100) / 100 : 0,
      sampleCount,
    };
  }

  function buildSnapshot(sessionOverride) {
    const activeSession = sessionOverride ?? getSession?.();
    let rustSnap = {};
    if (activeSession && typeof activeSession.telemetry_snapshot_json === "function") {
      try {
        rustSnap = JSON.parse(activeSession.telemetry_snapshot_json()) || {};
      } catch {
        rustSnap = {};
      }
    }
    const audioRing =
      typeof getAudioStats === "function"
        ? getAudioStats()
        : {fillFrames: 0, capacityFrames: 0, fillRatio: 0, underrunCount: 0};
    return {
      ...rustSnap,
      performance: computePerfMetrics(),
      audioRing,
      sampledAtMs: Math.round(now()),
    };
  }

  function pushSnapshot() {
    if (!enabled) return;
    const activeSession = getSession?.();
    if (!activeSession) return;
    post({type: "telemetry", snapshot: buildSnapshot(activeSession)});
  }

  function clearTimer() {
    if (pushTimer) {
      clearIntervalFn(pushTimer);
      pushTimer = 0;
    }
  }

  function setEnabled(nextEnabled) {
    const want = Boolean(nextEnabled);
    if (want === enabled) return enabled;
    enabled = want;
    clearTimer();
    if (enabled) {
      pushSnapshot();
      pushTimer = setIntervalFn(pushSnapshot, TELEMETRY_PUSH_INTERVAL_MS);
    }
    return enabled;
  }

  function isEnabled() {
    return enabled;
  }

  function close() {
    enabled = false;
    clearTimer();
  }

  return {
    recordFrame,
    computePerfMetrics,
    buildSnapshot,
    setEnabled,
    isEnabled,
    close,
  };
}
