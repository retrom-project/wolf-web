// Lock-free SharedArrayBuffer audio ring pump for wolf-worker.mjs.
// Handles 4-word reset generation handshakes (RESET_GEN / ACK_GEN / RESET_BASE / CONSUMED_GEN),
// pause -> resume prefill across suspended AudioWorklets, and non-fatal render error backoff.

export const AUDIO_SAB_BYTES = 64 * 1024;
export const AUDIO_CTRL_BYTES = 64;
export const AUDIO_RING_FRAMES = (AUDIO_SAB_BYTES - AUDIO_CTRL_BYTES) / 8; // 8184 stereo f32 frames
export const AUDIO_CTRL_WRITE_POS = 0;
export const AUDIO_CTRL_READ_POS = 1;
export const AUDIO_CTRL_RESET_GEN = 2;
export const AUDIO_CTRL_ACK_GEN = 3;
export const AUDIO_CTRL_RESET_BASE = 4;
export const AUDIO_CTRL_ACTIVE = 5;
export const AUDIO_CTRL_UNDERRUNS = 6;
export const AUDIO_CTRL_CONSUMED_GEN = 7;
export const AUDIO_CHUNK_FRAMES = 1024;
export const AUDIO_TARGET_FRAMES = 4096;
export const AUDIO_ERROR_DIAG_INTERVAL_MS = 5000;
export const AUDIO_ERROR_BACKOFF_MS = 1000;

export function createAudioRingPump({emitDiagnostic, now = () => performance.now()}) {
  let audioPort = null;
  let audioCtrl = null;
  let audioRing = null;
  let audioScratch = null;
  let audioAckGen = 0;
  let audioResetBase = 0;
  let audioErrorCount = 0;
  let audioBackoffUntilMs = 0;
  let lastAudioErrorDiagMs = -AUDIO_ERROR_DIAG_INTERVAL_MS;

  function attach({audioSab, audioPort: port, onWake}) {
    if (audioSab instanceof SharedArrayBuffer && audioSab.byteLength >= AUDIO_SAB_BYTES) {
      audioCtrl = new Int32Array(audioSab, 0, AUDIO_CTRL_BYTES / 4);
      audioRing = new Float32Array(audioSab, AUDIO_CTRL_BYTES, AUDIO_RING_FRAMES * 2);
      audioScratch = new Float32Array(AUDIO_CHUNK_FRAMES * 2);
      audioAckGen = Atomics.load(audioCtrl, AUDIO_CTRL_RESET_GEN);
      const initW = Atomics.load(audioCtrl, AUDIO_CTRL_WRITE_POS);
      audioResetBase = initW >= 0 && initW < AUDIO_RING_FRAMES ? initW : 0;
      Atomics.store(audioCtrl, AUDIO_CTRL_RESET_BASE, audioResetBase);
      Atomics.store(audioCtrl, AUDIO_CTRL_ACK_GEN, audioAckGen);
    }
    if (port) {
      audioPort = port;
      audioPort.onmessage = () => {
        onWake();
      };
    }
  }

  function setActive(active) {
    if (audioCtrl) {
      Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, active ? 1 : 0);
    }
  }

  function resetErrorBackoff() {
    audioErrorCount = 0;
    audioBackoffUntilMs = 0;
  }

  function syncAudioResetGen() {
    if (!audioCtrl) return;
    const resetGen = Atomics.load(audioCtrl, AUDIO_CTRL_RESET_GEN);
    if (resetGen !== audioAckGen) {
      const w = Atomics.load(audioCtrl, AUDIO_CTRL_WRITE_POS);
      const safeW = w >= 0 && w < AUDIO_RING_FRAMES ? w : 0;
      audioResetBase = safeW;
      Atomics.store(audioCtrl, AUDIO_CTRL_RESET_BASE, safeW);
      Atomics.store(audioCtrl, AUDIO_CTRL_ACK_GEN, resetGen);
      audioAckGen = resetGen;
    }
  }

  function pumpAudioRing(session, {allowInactive = false, stopped = false, paused = false} = {}) {
    if (stopped || paused || !session || !audioCtrl || !audioRing || !audioScratch) {
      return {chunksWritten: 0, queued: 0};
    }
    syncAudioResetGen();
    if (!allowInactive && Atomics.load(audioCtrl, AUDIO_CTRL_ACTIVE) === 0) {
      return {chunksWritten: 0, queued: 0};
    }

    const curNow = now();
    if (audioBackoffUntilMs > curNow) {
      return {chunksWritten: 0, queued: 0};
    }

    let w = Atomics.load(audioCtrl, AUDIO_CTRL_WRITE_POS);
    // If the AudioWorklet has not yet observed the acknowledged reset generation (e.g. while
    // suspended across pause -> resume), its next `process()` is guaranteed to jump READ_POS to
    // `audioResetBase` before reading any ring samples; treat `audioResetBase` as effective read
    // position so resume immediately pre-fills fresh frames without a guaranteed underrun.
    const consumedGen = Atomics.load(audioCtrl, AUDIO_CTRL_CONSUMED_GEN);
    const r =
      consumedGen === audioAckGen ? Atomics.load(audioCtrl, AUDIO_CTRL_READ_POS) : audioResetBase;
    if (w < 0 || w >= AUDIO_RING_FRAMES || r < 0 || r >= AUDIO_RING_FRAMES) {
      return {chunksWritten: 0, queued: 0};
    }

    let queued = w >= r ? w - r : AUDIO_RING_FRAMES - r + w;
    let free = AUDIO_RING_FRAMES - 1 - queued;
    let chunks = 0;

    while (queued < AUDIO_TARGET_FRAMES && free >= AUDIO_CHUNK_FRAMES && chunks < 4) {
      if (Atomics.load(audioCtrl, AUDIO_CTRL_RESET_GEN) !== audioAckGen) {
        syncAudioResetGen();
        break;
      }
      try {
        session.render_audio(audioScratch);
        audioErrorCount = 0;
      } catch (error) {
        audioErrorCount += 1;
        const errNow = now();
        if (errNow - lastAudioErrorDiagMs >= AUDIO_ERROR_DIAG_INTERVAL_MS) {
          lastAudioErrorDiagMs = errNow;
          emitDiagnostic(
            "WOLF_AUDIO_RENDER_ERROR",
            `audio render degraded to silence (count=${audioErrorCount}): ${error?.message || error}`,
          );
        }
        if (audioErrorCount >= 5) {
          audioBackoffUntilMs = errNow + AUDIO_ERROR_BACKOFF_MS;
        }
        return {chunksWritten: chunks, queued};
      }
      const firstFrames = Math.min(AUDIO_CHUNK_FRAMES, AUDIO_RING_FRAMES - w);
      audioRing.set(audioScratch.subarray(0, firstFrames * 2), w * 2);
      const secondFrames = AUDIO_CHUNK_FRAMES - firstFrames;
      if (secondFrames > 0) {
        audioRing.set(audioScratch.subarray(firstFrames * 2), 0);
      }
      w = (w + AUDIO_CHUNK_FRAMES) % AUDIO_RING_FRAMES;
      Atomics.store(audioCtrl, AUDIO_CTRL_WRITE_POS, w);
      queued += AUDIO_CHUNK_FRAMES;
      free -= AUDIO_CHUNK_FRAMES;
      chunks += 1;
    }
    return {chunksWritten: chunks, queued};
  }

  function close() {
    setActive(false);
    if (audioPort) {
      try {
        audioPort.close();
      } catch {}
      audioPort = null;
    }
  }

  function getRingStats() {
    const capacityFrames = AUDIO_RING_FRAMES - 1;
    if (!audioCtrl) {
      return {fillFrames: 0, capacityFrames, fillRatio: 0, underrunCount: 0};
    }
    const w = Atomics.load(audioCtrl, AUDIO_CTRL_WRITE_POS);
    const consumedGen = Atomics.load(audioCtrl, AUDIO_CTRL_CONSUMED_GEN);
    const r =
      consumedGen === audioAckGen ? Atomics.load(audioCtrl, AUDIO_CTRL_READ_POS) : audioResetBase;
    const underrunCount = Math.max(0, Atomics.load(audioCtrl, AUDIO_CTRL_UNDERRUNS) | 0);
    if (w < 0 || w >= AUDIO_RING_FRAMES || r < 0 || r >= AUDIO_RING_FRAMES) {
      return {fillFrames: 0, capacityFrames, fillRatio: 0, underrunCount};
    }
    const fillFrames = w >= r ? w - r : AUDIO_RING_FRAMES - r + w;
    const fillRatio =
      capacityFrames > 0 ? Math.max(0, Math.min(1, fillFrames / capacityFrames)) : 0;
    return {fillFrames, capacityFrames, fillRatio, underrunCount};
  }

  function getState() {
    return {audioAckGen, audioResetBase, audioErrorCount, audioBackoffUntilMs};
  }

  return {
    attach,
    setActive,
    resetErrorBackoff,
    syncAudioResetGen,
    pumpAudioRing,
    getRingStats,
    close,
    getState,
  };
}
