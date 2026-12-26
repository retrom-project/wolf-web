// Dedicated lazy-loaded Ogg Theora + Vorbis decode Worker for wolf-web (`wolf-ogv.wasm`).
// Runs completely off the main thread and off wolf-worker's VM/render tick loop.

const MAX_CATCHUP_SKIPS = 4;
const TAB_STALL_SEEK_THRESHOLD_MS = 1500;
const MAX_VIDEO_FRAME_DIM = 4096;
const STREAM_CHUNK_BYTES = 128 * 1024;
const STREAM_STATE_NEED_MORE_DATA = 0;
const STREAM_STATE_READY = 1;
const STREAM_STATE_BACKPRESSURE_FULL = 2;
const STREAM_STATE_NEED_SEEK_RELOAD = 3;
const STREAM_STATE_EOF = 4;
const VIDEO_DECODE_NEED_MORE_DATA = 3;
const AUDIO_DECODE_NEED_MORE_DATA = -2;
const VIDEO_SEEK_RELOAD_REQUIRED = 2;

let ex = null;
let globalPaused = false;
let tickTimer = 0;
let lastVmClockMs = 0;
const streams = new Map();

const textDecoder = new TextDecoder();

function lastWasmError() {
  if (!ex) return "OGV decoder uninitialized";
  // Query length before pointer so zero WASM calls occur between `ogv_last_error_ptr` and copy.
  const len = ex.ogv_last_error_len() >>> 0;
  if (!len) return "unknown OGV decode error";
  const ptr = ex.ogv_last_error_ptr() >>> 0;
  const memLen = ex.memory?.buffer?.byteLength ?? 0;
  if (!ptr || ptr + len > memLen) return "unknown OGV decode error";
  const copy = new Uint8Array(ex.memory.buffer, ptr, len).slice();
  return textDecoder.decode(copy);
}

function readOgvStats() {
  if (!ex || typeof ex.ogv_resident_bytes !== "function") return null;
  const residentBytes = ex.ogv_resident_bytes() >>> 0;
  const activeStreams =
    typeof ex.ogv_active_players === "function" ? ex.ogv_active_players() >>> 0 : streams.size;
  return {activeStreams, residentBytes};
}

function isStreamPaused(s) {
  return globalPaused || s.streamPaused;
}

function currentMediaTimeMs(s, now) {
  if (isStreamPaused(s) || s.ended) {
    return s.mediaAnchorMs;
  }
  if (s.vmClockEnabled) {
    const vmElapsedMs = Math.max(0, lastVmClockMs - s.vmAnchorMs);
    return s.mediaAnchorMs + vmElapsedMs * s.playbackRate;
  }
  return s.mediaAnchorMs + (now - s.wallAnchorMs) * s.playbackRate;
}

function snapshotClock(s, now) {
  s.mediaAnchorMs = currentMediaTimeMs(s, now);
  s.wallAnchorMs = now;
  s.vmAnchorMs = lastVmClockMs;
}

function copyRgbaAndPost(s) {
  // Query metadata before pointer so zero WASM calls occur between `ogv_video_rgba_ptr` and copy.
  const len = ex.ogv_video_rgba_len(s.handle) >>> 0;
  const ptsMs = ex.ogv_video_pts_ms(s.handle);
  const expectedLen = s.width * s.height * 4;
  const ptr = ex.ogv_video_rgba_ptr(s.handle) >>> 0;
  const memLen = ex.memory?.buffer?.byteLength ?? 0;
  if (!ptr || len < expectedLen || ptr + expectedLen > memLen) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_INVALID_FRAME_BUFFER",
      detail: `OGV RGBA buffer out of bounds (ptr=${ptr}, len=${len}, expected=${expectedLen}, mem=${memLen})`,
    });
    s.ended = true;
    return;
  }
  const copy = new Uint8Array(expectedLen);
  copy.set(new Uint8Array(ex.memory.buffer, ptr, expectedLen));
  const ogvStats = readOgvStats();
  globalThis.postMessage(
    {
      type: "frame",
      pictureId: s.pictureId,
      width: s.width,
      height: s.height,
      ptsMs,
      buffer: copy.buffer,
      ...(ogvStats ? {ogvStats} : {}),
    },
    [copy.buffer],
  );
}

function closeStream(pictureId) {
  const s = streams.get(pictureId);
  if (!s) return;
  streams.delete(pictureId);
  if (s.pendingAudioPulls) {
    s.pendingAudioPulls.length = 0;
  }
  if (ex && s.handle) {
    try {
      ex.ogv_close(s.handle);
    } catch {}
  }
  s.handle = 0;
  const ogvStats = readOgvStats();
  if (ogvStats) {
    globalThis.postMessage({type: "closed", pictureId, ogvStats});
  }
  if (streams.size === 0 && tickTimer) {
    clearTimeout(tickTimer);
    tickTimer = 0;
  }
}

function seekStream(s, rawTargetMs, now, emitAudioReset = true) {
  let targetMs = Number.isFinite(rawTargetMs) && rawTargetMs > 0 ? rawTargetMs : 0;
  if (s.durationMs > 0 && targetMs >= s.durationMs) {
    targetMs = s.looping ? targetMs % s.durationMs : Math.max(0, s.durationMs - s.frameMs);
  }
  const vRes = ex.ogv_seek_video_ms(s.handle, targetMs);
  if (vRes < 0) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_SEEK_FAILED",
      detail: lastWasmError(),
    });
    s.ended = true;
    return;
  }
  if (s.hasAudio) {
    const aRes = ex.ogv_seek_audio_ms(s.handle, targetMs);
    if (aRes < 0) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_AUDIO_SEEK_FAILED",
        detail: lastWasmError(),
      });
    }
  }
  s.audioEnded = false;
  s.pendingAudioPulls.length = 0;
  s.mediaAnchorMs = targetMs;
  s.wallAnchorMs = now;
  s.vmAnchorMs = lastVmClockMs;
  if (s.streaming && vRes === VIDEO_SEEK_RELOAD_REQUIRED) {
    s.seekReloading = true;
    s.reloadRequested = false;
    s.ended = false;
    s.nextPtsMs = targetMs;
    if (emitAudioReset && s.hasAudio) {
      s.audioGeneration += 1;
      globalThis.postMessage({
        type: "audio-reset",
        pictureId: s.pictureId,
        generation: s.audioGeneration,
        mediaTimeMs: targetMs,
      });
    }
    pumpStreamChunks(s);
    return;
  }
  s.ended = vRes === 0;
  s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
  if (vRes === 1) {
    copyRgbaAndPost(s);
  }
  if (emitAudioReset && s.hasAudio) {
    s.audioGeneration += 1;
    globalThis.postMessage({
      type: "audio-reset",
      pictureId: s.pictureId,
      generation: s.audioGeneration,
      mediaTimeMs: targetMs,
    });
  }
}

function pushBytesToStream(s, bytes) {
  let bufId = 0;
  try {
    bufId = ex.ogv_buf_alloc(bytes.byteLength) >>> 0;
    if (!bufId) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_OOM",
        detail: `failed to allocate ${bytes.byteLength} bytes in OGV stream decoder: ${lastWasmError()}`,
      });
      s.ended = true;
      return -1;
    }
    // Query length before pointer so zero WASM calls occur between `ogv_buf_ptr` and copy.
    const len = ex.ogv_buf_len(bufId) >>> 0;
    const ptr = ex.ogv_buf_ptr(bufId) >>> 0;
    const memLen = ex.memory?.buffer?.byteLength ?? 0;
    if (!ptr || len !== bytes.byteLength || ptr + len > memLen) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_BUFFER_BOUNDS",
        detail: `invalid OGV staging buffer bounds (ptr=${ptr}, len=${len}, bytes=${bytes.byteLength}, mem=${memLen})`,
      });
      s.ended = true;
      return -1;
    }
    new Uint8Array(ex.memory.buffer, ptr, len).set(bytes);
    const outcome = ex.ogv_stream_push_chunk(s.handle, bufId);
    bufId = 0;
    if (outcome < 0) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_STREAM_PUSH_FAILED",
        detail: lastWasmError(),
      });
      s.ended = true;
    }
    return outcome;
  } catch (error) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_STREAM_PUSH_EXCEPTION",
      detail: `exception pushing OGV chunk: ${error?.message || error}`,
    });
    s.ended = true;
    return -1;
  } finally {
    if (bufId) {
      try {
        ex.ogv_buf_free(bufId);
      } catch {}
    }
  }
}

function tryDeliverAudioPull(s, generation, maxFrames) {
  const frames = ex.ogv_decode_audio(s.handle, maxFrames);
  if (frames === AUDIO_DECODE_NEED_MORE_DATA && s.streaming) {
    return "need-more-data";
  }
  if (frames > 0) {
    // Query PTS before pointer so zero WASM calls occur between `ogv_audio_pcm_ptr` and copy.
    const ptsMs = ex.ogv_audio_pts_ms(s.handle);
    const ptr = ex.ogv_audio_pcm_ptr(s.handle) >>> 0;
    const sampleCount = frames * 2;
    const byteLen = sampleCount * 4;
    const memLen = ex.memory?.buffer?.byteLength ?? 0;
    if (!ptr || (ptr & 3) !== 0 || ptr + byteLen > memLen) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_INVALID_AUDIO_BUFFER",
        detail: `OGV audio buffer out of bounds or unaligned (ptr=${ptr}, bytes=${byteLen}, mem=${memLen})`,
      });
      s.audioEnded = true;
      s.pendingAudioPulls.length = 0;
      globalThis.postMessage({
        type: "audio-eof",
        pictureId: s.pictureId,
        generation,
      });
      return "ended";
    }
    const copy = new Float32Array(sampleCount);
    copy.set(new Float32Array(ex.memory.buffer, ptr, sampleCount));
    globalThis.postMessage(
      {
        type: "audio-chunk",
        pictureId: s.pictureId,
        generation,
        sampleRate: s.audioSampleRate,
        ptsMs,
        frames,
        pcm: copy.buffer,
      },
      [copy.buffer],
    );
    if (s.streaming) {
      pumpStreamChunks(s);
    }
    return "delivered";
  }
  if (frames < 0) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_AUDIO_DECODE_FAILED",
      detail: lastWasmError(),
    });
  }
  s.audioEnded = true;
  s.pendingAudioPulls.length = 0;
  globalThis.postMessage({
    type: "audio-eof",
    pictureId: s.pictureId,
    generation,
  });
  return "ended";
}

function drainPendingAudioPulls(s) {
  if (!s || !s.hasAudio || !s.pendingAudioPulls || s.pendingAudioPulls.length === 0) return;
  if (s.streaming && (!s.headersReady || s.seekReloading)) {
    pumpStreamChunks(s);
    return;
  }
  while (s.pendingAudioPulls.length > 0) {
    const req = s.pendingAudioPulls.shift();
    if (req.generation !== s.audioGeneration) {
      continue;
    }
    if (s.audioEnded) {
      s.pendingAudioPulls.length = 0;
      return;
    }
    const status = tryDeliverAudioPull(s, req.generation, req.maxFrames);
    if (status === "need-more-data") {
      s.pendingAudioPulls.unshift(req);
      pumpStreamChunks(s);
      return;
    }
    if (status === "ended") {
      return;
    }
  }
}

function tryDecodeInitialStreamFrame(s) {
  if (!s.headersReady || s.firstFrameEmitted || s.seekReloading || s.ended) return;
  const first = ex.ogv_decode_video_frame(s.handle, 0);
  if (first === 1) {
    copyRgbaAndPost(s);
    s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    s.firstFrameEmitted = true;
  } else if (first === 2) {
    s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    s.firstFrameEmitted = true;
  } else if (first === 0) {
    s.ended = true;
    s.firstFrameEmitted = true;
  } else if (first === VIDEO_DECODE_NEED_MORE_DATA) {
    pumpStreamChunks(s);
  } else if (first < 0) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_DECODE_FAILED",
      detail: lastWasmError(),
    });
    s.ended = true;
    s.firstFrameEmitted = true;
  }
}

function finalizeStreamHeaders(s) {
  const width = ex.ogv_width(s.handle) >>> 0;
  const height = ex.ogv_height(s.handle) >>> 0;
  if (width === 0 || height === 0 || width > MAX_VIDEO_FRAME_DIM || height > MAX_VIDEO_FRAME_DIM) {
    ex.ogv_close(s.handle);
    s.handle = 0;
    streams.delete(s.pictureId);
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_INVALID_DIMENSIONS",
      detail: `unsupported OGV dimensions ${width}x${height}`,
    });
    return;
  }
  const fpsNum = Math.max(1, ex.ogv_fps_num(s.handle) >>> 0);
  const fpsDen = Math.max(1, ex.ogv_fps_den(s.handle) >>> 0);
  const fps = fpsNum / fpsDen;
  const frameMs = 1000 / Math.max(fps, 1);
  const durationMs = ex.ogv_duration_ms(s.handle);
  const hasAudio = ex.ogv_has_audio(s.handle) === 1;
  const audioSampleRate = hasAudio ? ex.ogv_audio_sample_rate(s.handle) >>> 0 : 0;
  const now = performance.now();

  s.width = width;
  s.height = height;
  s.fps = fps;
  s.frameMs = frameMs;
  s.durationMs = durationMs;
  s.hasAudio = hasAudio;
  s.audioSampleRate = audioSampleRate;
  s.headersReady = true;
  s.wallAnchorMs = now;
  s.vmAnchorMs = lastVmClockMs;

  const ogvStats = readOgvStats();
  globalThis.postMessage({
    type: "opened",
    pictureId: s.pictureId,
    width,
    height,
    fps,
    durationMs,
    hasAudio,
    audioSampleRate,
    generation: s.audioGeneration,
    ...(ogvStats ? {ogvStats} : {}),
  });

  if (typeof s.pendingSeekMs === "number" && s.pendingSeekMs > 0) {
    const targetMs = s.pendingSeekMs;
    s.pendingSeekMs = null;
    s.firstFrameEmitted = true;
    seekStream(s, targetMs, now, false);
  } else {
    tryDecodeInitialStreamFrame(s);
  }
}

function signalStreamEof(s) {
  if (s.chunkEof || !s.handle) return 0;
  s.chunkEof = true;
  const outcome = ex.ogv_stream_set_eof(s.handle);
  if (outcome < 0) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_STREAM_EOF_FAILED",
      detail: lastWasmError(),
    });
    s.ended = true;
    return -1;
  }
  const updatedDur = ex.ogv_duration_ms(s.handle);
  if (updatedDur > s.durationMs) {
    s.durationMs = updatedDur;
  }
  return outcome;
}

function pumpStreamChunks(s) {
  if (!s || !s.streaming || s.ended || !s.handle) return;
  const state = ex.ogv_stream_buffer_state(s.handle);
  if (state === STREAM_STATE_NEED_SEEK_RELOAD) {
    if (s.reloadRequested && s.chunkInFlight) {
      return;
    }
    const targetOffset = ex.ogv_stream_target_byte_offset(s.handle);
    s.reloadRequested = true;
    s.chunkGeneration += 1;
    s.chunkOffset = Math.max(0, Math.floor(Number.isFinite(targetOffset) ? targetOffset : 0));
    s.chunkEof = false;
    s.chunkInFlight = true;
    globalThis.postMessage({
      type: "need-chunk",
      pictureId: s.pictureId,
      offset: s.chunkOffset,
      length: STREAM_CHUNK_BYTES,
      generation: s.chunkGeneration,
    });
    return;
  }
  if (
    state === STREAM_STATE_BACKPRESSURE_FULL ||
    state === STREAM_STATE_READY ||
    state === STREAM_STATE_EOF
  ) {
    return;
  }
  if (state !== STREAM_STATE_NEED_MORE_DATA || s.chunkInFlight || s.chunkEof) {
    return;
  }
  if (s.totalBytes > 0 && s.chunkOffset >= s.totalBytes) {
    const eofOutcome = signalStreamEof(s);
    if (eofOutcome === 1 && s.seekReloading) {
      s.seekReloading = false;
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
      copyRgbaAndPost(s);
    } else if (eofOutcome === 2 && s.seekReloading) {
      s.seekReloading = false;
      s.ended = true;
    }
    return;
  }
  s.chunkInFlight = true;
  globalThis.postMessage({
    type: "need-chunk",
    pictureId: s.pictureId,
    offset: s.chunkOffset,
    length: STREAM_CHUNK_BYTES,
    generation: s.chunkGeneration,
  });
}

function handleIncomingStreamChunk(s, buffer, eof, error) {
  if (!s || !s.streaming || !s.handle || s.ended) return;
  s.chunkInFlight = false;
  s.reloadRequested = false;
  if (error) {
    globalThis.postMessage({
      type: "error",
      pictureId: s.pictureId,
      code: "OGV_STREAM_READ_FAILED",
      detail: String(error),
    });
    s.ended = true;
    return;
  }
  const bytes = buffer && buffer.byteLength > 0 ? new Uint8Array(buffer) : null;
  let outcome = 0;
  if (bytes && bytes.byteLength > 0) {
    outcome = pushBytesToStream(s, bytes);
    if (outcome < 0 || s.ended) return;
    s.chunkOffset += bytes.byteLength;
  }
  const hitEof = Boolean(eof) || !bytes || bytes.byteLength === 0 || (s.totalBytes > 0 && s.chunkOffset >= s.totalBytes);
  if (hitEof) {
    const eofOutcome = signalStreamEof(s);
    if (eofOutcome < 0 || s.ended) return;
    if (eofOutcome > 0 && outcome === 0) {
      outcome = eofOutcome;
    }
  }

  if (!s.headersReady) {
    if ((ex.ogv_width(s.handle) >>> 0) > 0) {
      finalizeStreamHeaders(s);
      if (!s.handle) return;
    } else if (s.chunkEof) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "UNSUPPORTED_VIDEO_CODEC",
        detail: `failed to open streaming OGV ${s.path || ""}: ${lastWasmError()}`,
      });
      s.ended = true;
      return;
    }
  } else if (s.seekReloading) {
    if (outcome === 1) {
      s.seekReloading = false;
      s.ended = false;
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
      s.wallAnchorMs = performance.now();
      s.vmAnchorMs = lastVmClockMs;
      copyRgbaAndPost(s);
    } else if (outcome === 2) {
      s.seekReloading = false;
      s.ended = true;
    }
  } else if (!s.firstFrameEmitted) {
    tryDecodeInitialStreamFrame(s);
  } else if (!isStreamPaused(s) && !s.ended) {
    const now = performance.now();
    if (currentMediaTimeMs(s, now) >= s.nextPtsMs) {
      stepStream(s, now);
    }
  }

  if (s.pendingAudioPulls.length > 0 && s.headersReady && !s.seekReloading) {
    drainPendingAudioPulls(s);
  }

  pumpStreamChunks(s);
  scheduleTick();
}

function stepStream(s, now) {
  if (isStreamPaused(s) || s.ended || !s.handle) return Infinity;
  if (s.streaming && (!s.headersReady || s.seekReloading)) {
    pumpStreamChunks(s);
    return Infinity;
  }
  const nowMs = currentMediaTimeMs(s, now);
  if (nowMs < s.nextPtsMs) {
    if (s.streaming) pumpStreamChunks(s);
    return (s.nextPtsMs - nowMs) / Math.max(s.playbackRate, 0.0625);
  }

  // If the browser tab was backgrounded and clock jumped far ahead, seek directly rather than
  // decoding hundreds of frames sequentially.
  if (nowMs - s.nextPtsMs > TAB_STALL_SEEK_THRESHOLD_MS) {
    if (!s.looping && s.durationMs > 0 && nowMs >= s.durationMs) {
      s.mediaAnchorMs = s.durationMs;
      s.wallAnchorMs = now;
      s.ended = true;
      return Infinity;
    }
    seekStream(s, nowMs, now, true);
    if (s.seekReloading) return Infinity;
    return Math.max(1, (s.nextPtsMs - currentMediaTimeMs(s, performance.now())) / Math.max(s.playbackRate, 0.0625));
  }

  // Fast catch-up: skip YUV->RGBA on intermediate late frames when behind by > 1.5 frame periods.
  let skips = 0;
  let reachedEof = false;
  let needMoreData = false;
  while (
    skips < MAX_CATCHUP_SKIPS &&
    nowMs - s.nextPtsMs > s.frameMs * 1.5
  ) {
    const r = ex.ogv_decode_video_frame(s.handle, 1);
    if (r === 0) {
      reachedEof = true;
      break;
    }
    if (r === VIDEO_DECODE_NEED_MORE_DATA && s.streaming) {
      needMoreData = true;
      break;
    }
    if (r < 0) {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_DECODE_FAILED",
        detail: lastWasmError(),
      });
      s.ended = true;
      return Infinity;
    }
    s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    skips += 1;
  }

  if (!reachedEof && !needMoreData) {
    const r = ex.ogv_decode_video_frame(s.handle, 0);
    if (r === 1) {
      copyRgbaAndPost(s);
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    } else if (r === 2) {
      // 0-byte duplicate frame: keep previous uploaded RGBA texture untouched.
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    } else if (r === VIDEO_DECODE_NEED_MORE_DATA && s.streaming) {
      needMoreData = true;
    } else if (r === 0) {
      reachedEof = true;
    } else {
      globalThis.postMessage({
        type: "error",
        pictureId: s.pictureId,
        code: "OGV_DECODE_FAILED",
        detail: lastWasmError(),
      });
      s.ended = true;
      return Infinity;
    }
  }

  if (needMoreData) {
    pumpStreamChunks(s);
    return Infinity;
  }

  if (reachedEof) {
    if (s.looping) {
      seekStream(s, 0, performance.now(), true);
      if (s.seekReloading) return Infinity;
    } else {
      s.ended = true;
      return Infinity;
    }
  }

  if (s.streaming) {
    pumpStreamChunks(s);
  }

  const afterNow = performance.now();
  const afterMediaMs = currentMediaTimeMs(s, afterNow);
  const waitMs = (s.nextPtsMs - afterMediaMs) / Math.max(s.playbackRate, 0.0625);
  return Math.max(1, Math.min(waitMs, 50));
}

function scheduleTick() {
  if (tickTimer) {
    clearTimeout(tickTimer);
    tickTimer = 0;
  }
  if (!ex || streams.size === 0 || globalPaused) return;
  const now = performance.now();
  let minDelay = Infinity;
  for (const s of streams.values()) {
    if (
      isStreamPaused(s) ||
      s.ended ||
      s.vmClockEnabled ||
      (s.streaming && (!s.headersReady || s.seekReloading))
    ) {
      continue;
    }
    const dueMs = (s.nextPtsMs - currentMediaTimeMs(s, now)) / Math.max(s.playbackRate, 0.0625);
    if (dueMs < minDelay) minDelay = dueMs;
  }
  if (!Number.isFinite(minDelay)) return;
  const delay = Math.max(1, Math.min(minDelay, 50));
  tickTimer = setTimeout(runTick, delay);
}

function runTick() {
  tickTimer = 0;
  if (!ex || streams.size === 0 || globalPaused) return;
  const now = performance.now();
  let minDelay = Infinity;
  for (const s of streams.values()) {
    const nextDelay = stepStream(s, now);
    if (!s.vmClockEnabled && nextDelay < minDelay) minDelay = nextDelay;
  }
  if (Number.isFinite(minDelay)) {
    tickTimer = setTimeout(runTick, Math.max(1, Math.min(minDelay, 50)));
  }
}

globalThis.onmessage = async event => {
  const msg = event.data;
  if (!msg || typeof msg !== "object") return;

  if (msg.type === "init") {
    try {
      const wasmInput = msg.wasmModule || msg.wasmBytes;
      if (!wasmInput || (!msg.wasmModule && wasmInput.byteLength === 0)) {
        throw new Error("empty wolf-ogv.wasm payload");
      }
      const result = await WebAssembly.instantiate(wasmInput, {});
      ex = (result.instance || result).exports;
      globalThis.postMessage({type: "ready"});
    } catch (error) {
      globalThis.postMessage({
        type: "init-error",
        error: String(error?.message || error || "OGV WASM init failed"),
      });
    }
    return;
  }

  if (!ex) {
    if (msg.type === "open" || msg.type === "open-stream") {
      globalThis.postMessage({
        type: "error",
        pictureId: msg.pictureId | 0,
        code: "OGV_DECODER_NOT_READY",
        detail: "wolf-ogv.wasm not initialized",
      });
    }
    return;
  }

  switch (msg.type) {
    case "open": {
      const pictureId = msg.pictureId | 0;
      closeStream(pictureId);
      const buffer = msg.buffer;
      if (!buffer || buffer.byteLength === 0) {
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "OGV_EMPTY_BUFFER",
          detail: `empty OGV video buffer for ${msg.path || pictureId}`,
        });
        return;
      }
      const bytes = new Uint8Array(buffer);
      let bufId = 0;
      let handle = 0;
      try {
        bufId = ex.ogv_buf_alloc(bytes.byteLength) >>> 0;
        if (!bufId) {
          globalThis.postMessage({
            type: "error",
            pictureId,
            code: "OGV_OOM",
            detail: `failed to allocate ${bytes.byteLength} bytes in OGV decoder: ${lastWasmError()}`,
          });
          return;
        }
        // Query length before pointer so zero WASM calls occur between `ogv_buf_ptr` and copy.
        const len = ex.ogv_buf_len(bufId) >>> 0;
        const ptr = ex.ogv_buf_ptr(bufId) >>> 0;
        const memLen = ex.memory?.buffer?.byteLength ?? 0;
        if (!ptr || len !== bytes.byteLength || ptr + len > memLen) {
          globalThis.postMessage({
            type: "error",
            pictureId,
            code: "OGV_BUFFER_BOUNDS",
            detail: `invalid OGV staging buffer bounds (ptr=${ptr}, len=${len}, bytes=${bytes.byteLength}, mem=${memLen})`,
          });
          return;
        }
        new Uint8Array(ex.memory.buffer, ptr, len).set(bytes);
        handle = ex.ogv_open_buf(bufId) >>> 0;
        bufId = 0;
      } catch (error) {
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "OGV_OPEN_EXCEPTION",
          detail: `exception opening OGV ${msg.path || ""}: ${error?.message || error}`,
        });
        return;
      } finally {
        if (bufId) {
          try {
            ex.ogv_buf_free(bufId);
          } catch {}
        }
      }
      if (!handle) {
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "UNSUPPORTED_VIDEO_CODEC",
          detail: `failed to open OGV ${msg.path || ""}: ${lastWasmError()}`,
        });
        return;
      }
      const width = ex.ogv_width(handle) >>> 0;
      const height = ex.ogv_height(handle) >>> 0;
      if (width === 0 || height === 0 || width > MAX_VIDEO_FRAME_DIM || height > MAX_VIDEO_FRAME_DIM) {
        ex.ogv_close(handle);
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "OGV_INVALID_DIMENSIONS",
          detail: `unsupported OGV dimensions ${width}x${height}`,
        });
        return;
      }
      const fpsNum = Math.max(1, ex.ogv_fps_num(handle) >>> 0);
      const fpsDen = Math.max(1, ex.ogv_fps_den(handle) >>> 0);
      const fps = fpsNum / fpsDen;
      const frameMs = 1000 / Math.max(fps, 1);
      const durationMs = ex.ogv_duration_ms(handle);
      const hasAudio = ex.ogv_has_audio(handle) === 1;
      const audioSampleRate = hasAudio ? ex.ogv_audio_sample_rate(handle) >>> 0 : 0;
      const now = performance.now();
      const vmClockEnabled = typeof msg.vmTimeMs === "number" && Number.isFinite(msg.vmTimeMs);
      if (vmClockEnabled) {
        lastVmClockMs = Math.max(lastVmClockMs, msg.vmTimeMs);
      }

      const stream = {
        pictureId,
        handle,
        width,
        height,
        fps,
        frameMs,
        durationMs,
        looping: Boolean(msg.looping),
        streamPaused: Boolean(msg.paused),
        playbackRate: Math.max(0.0625, Math.min(16, Number(msg.playbackRate) || 1)),
        hasAudio,
        audioSampleRate,
        audioGeneration: 1,
        audioEnded: false,
        ended: false,
        pendingAudioPulls: [],
        vmClockEnabled,
        vmAnchorMs: vmClockEnabled ? msg.vmTimeMs : 0,
        mediaAnchorMs: 0,
        wallAnchorMs: now,
        nextPtsMs: 0,
      };
      streams.set(pictureId, stream);

      const ogvStats = readOgvStats();
      globalThis.postMessage({
        type: "opened",
        pictureId,
        width,
        height,
        fps,
        durationMs,
        hasAudio,
        audioSampleRate,
        generation: stream.audioGeneration,
        ...(ogvStats ? {ogvStats} : {}),
      });

      // Immediately decode & push frame 0 (or initial seek position) so first frame appears at once.
      if (typeof msg.pendingSeekMs === "number" && msg.pendingSeekMs > 0) {
        seekStream(stream, msg.pendingSeekMs, now, false);
      } else {
        const first = ex.ogv_decode_video_frame(handle, 0);
        if (first === 1) {
          copyRgbaAndPost(stream);
          stream.nextPtsMs = ex.ogv_next_video_pts_ms(handle);
        } else if (first === 0) {
          stream.ended = true;
        } else if (first < 0) {
          globalThis.postMessage({
            type: "error",
            pictureId,
            code: "OGV_DECODE_FAILED",
            detail: lastWasmError(),
          });
          stream.ended = true;
        }
      }

      scheduleTick();
      break;
    }
    case "open-stream": {
      const pictureId = msg.pictureId | 0;
      closeStream(pictureId);
      if (typeof ex.ogv_stream_open !== "function") {
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "OGV_STREAM_ABI_MISSING",
          detail: "wolf-ogv.wasm does not export streaming ABI",
        });
        return;
      }
      const totalBytes = Math.max(0, Math.floor(Number(msg.totalBytes) || 0));
      const totalLo = totalBytes >>> 0;
      const totalHi = Math.floor(totalBytes / 0x100000000) >>> 0;
      const handle = ex.ogv_stream_open(totalLo, totalHi) >>> 0;
      if (!handle) {
        globalThis.postMessage({
          type: "error",
          pictureId,
          code: "OGV_OOM",
          detail: `failed to open OGV stream ${msg.path || ""}: ${lastWasmError()}`,
        });
        return;
      }
      const now = performance.now();
      const vmClockEnabled = typeof msg.vmTimeMs === "number" && Number.isFinite(msg.vmTimeMs);
      if (vmClockEnabled) {
        lastVmClockMs = Math.max(lastVmClockMs, msg.vmTimeMs);
      }
      const stream = {
        pictureId,
        path: String(msg.path || ""),
        streaming: true,
        handle,
        width: 0,
        height: 0,
        fps: 30,
        frameMs: 33.333,
        durationMs: 0,
        totalBytes,
        looping: Boolean(msg.looping),
        streamPaused: Boolean(msg.paused),
        playbackRate: Math.max(0.0625, Math.min(16, Number(msg.playbackRate) || 1)),
        hasAudio: false,
        audioSampleRate: 0,
        audioGeneration: 1,
        audioEnded: false,
        ended: false,
        headersReady: false,
        firstFrameEmitted: false,
        seekReloading: false,
        reloadRequested: false,
        pendingSeekMs:
          typeof msg.pendingSeekMs === "number" && msg.pendingSeekMs > 0
            ? msg.pendingSeekMs
            : null,
        pendingAudioPulls: [],
        chunkOffset: 0,
        chunkGeneration: 1,
        chunkInFlight: false,
        chunkEof: false,
        vmClockEnabled,
        vmAnchorMs: vmClockEnabled ? msg.vmTimeMs : 0,
        mediaAnchorMs: 0,
        wallAnchorMs: now,
        nextPtsMs: 0,
      };
      streams.set(pictureId, stream);
      if (msg.initialChunk && msg.initialChunk.byteLength > 0) {
        handleIncomingStreamChunk(stream, msg.initialChunk, Boolean(msg.initialEof), null);
      } else {
        pumpStreamChunks(stream);
      }
      break;
    }
    case "stream-chunk": {
      const s = streams.get(msg.pictureId | 0);
      if (!s || !s.streaming || !s.handle) return;
      if ((msg.generation | 0) !== s.chunkGeneration) return;
      handleIncomingStreamChunk(s, msg.buffer, Boolean(msg.eof), msg.error);
      break;
    }
    case "close":
      closeStream(msg.pictureId | 0);
      break;
    case "close-all":
      for (const id of [...streams.keys()]) {
        closeStream(id);
      }
      break;
    case "vm-clock": {
      if (typeof msg.vmTimeMs !== "number" || !Number.isFinite(msg.vmTimeMs)) return;
      if (msg.vmTimeMs > lastVmClockMs) {
        lastVmClockMs = msg.vmTimeMs;
      }
      if (!globalPaused && streams.size > 0) {
        const now = performance.now();
        for (const s of streams.values()) {
          if (s.vmClockEnabled && !isStreamPaused(s) && !s.ended) {
            stepStream(s, now);
          }
        }
      }
      break;
    }
    case "set-paused": {
      const s = streams.get(msg.pictureId | 0);
      if (!s) return;
      const now = performance.now();
      snapshotClock(s, now);
      s.streamPaused = Boolean(msg.paused);
      s.wallAnchorMs = now;
      s.vmAnchorMs = lastVmClockMs;
      scheduleTick();
      break;
    }
    case "set-paused-all": {
      const now = performance.now();
      for (const s of streams.values()) {
        snapshotClock(s, now);
      }
      globalPaused = Boolean(msg.paused);
      for (const s of streams.values()) {
        s.wallAnchorMs = now;
        s.vmAnchorMs = lastVmClockMs;
      }
      scheduleTick();
      break;
    }
    case "set-speed": {
      const s = streams.get(msg.pictureId | 0);
      if (!s) return;
      const now = performance.now();
      snapshotClock(s, now);
      s.playbackRate = Math.max(0.0625, Math.min(16, Number(msg.playbackRate) || 1));
      s.streamPaused = false;
      s.wallAnchorMs = now;
      s.vmAnchorMs = lastVmClockMs;
      scheduleTick();
      break;
    }
    case "seek": {
      const s = streams.get(msg.pictureId | 0);
      if (!s) return;
      if (s.streaming && !s.headersReady) {
        s.pendingSeekMs = Math.max(0, Number(msg.timeMs) || 0);
        return;
      }
      seekStream(s, Number(msg.timeMs), performance.now(), true);
      scheduleTick();
      break;
    }
    case "audio-sync": {
      const s = streams.get(msg.pictureId | 0);
      if (!s || !s.hasAudio) return;
      const now = performance.now();
      const targetMs = currentMediaTimeMs(s, now);
      if (s.streaming) {
        seekStream(s, targetMs, now, true);
        scheduleTick();
        return;
      }
      if (ex.ogv_seek_audio_ms(s.handle, targetMs) < 0) {
        globalThis.postMessage({
          type: "error",
          pictureId: s.pictureId,
          code: "OGV_AUDIO_SEEK_FAILED",
          detail: lastWasmError(),
        });
        return;
      }
      s.audioEnded = false;
      s.pendingAudioPulls.length = 0;
      s.audioGeneration += 1;
      globalThis.postMessage({
        type: "audio-reset",
        pictureId: s.pictureId,
        generation: s.audioGeneration,
        mediaTimeMs: targetMs,
      });
      break;
    }
    case "audio-pull": {
      const s = streams.get(msg.pictureId | 0);
      if (!s || !s.hasAudio || s.audioEnded) return;
      if (msg.generation !== s.audioGeneration) return;
      const maxFrames = Math.max(256, Math.min(32768, Number(msg.maxFrames) | 0 || 8192));
      s.pendingAudioPulls.push({generation: msg.generation, maxFrames});
      drainPendingAudioPulls(s);
      break;
    }
    default:
      break;
  }
};
