// Dedicated lazy-loaded Ogg Theora + Vorbis decode Worker for wolf-web (`wolf-ogv.wasm`).
// Runs completely off the main thread and off wolf-worker's VM/render tick loop.

const MAX_CATCHUP_SKIPS = 4;
const TAB_STALL_SEEK_THRESHOLD_MS = 1500;
const MAX_VIDEO_FRAME_DIM = 4096;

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
  globalThis.postMessage(
    {
      type: "frame",
      pictureId: s.pictureId,
      width: s.width,
      height: s.height,
      ptsMs,
      buffer: copy.buffer,
    },
    [copy.buffer],
  );
}

function closeStream(pictureId) {
  const s = streams.get(pictureId);
  if (!s) return;
  streams.delete(pictureId);
  if (ex && s.handle) {
    try {
      ex.ogv_close(s.handle);
    } catch {}
  }
  s.handle = 0;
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
  s.ended = vRes === 0;
  s.audioEnded = false;
  s.mediaAnchorMs = targetMs;
  s.wallAnchorMs = now;
  s.vmAnchorMs = lastVmClockMs;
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

function stepStream(s, now) {
  if (isStreamPaused(s) || s.ended || !s.handle) return Infinity;
  const nowMs = currentMediaTimeMs(s, now);
  if (nowMs < s.nextPtsMs) {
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
    return Math.max(1, (s.nextPtsMs - currentMediaTimeMs(s, performance.now())) / Math.max(s.playbackRate, 0.0625));
  }

  // Fast catch-up: skip YUV->RGBA on intermediate late frames when behind by > 1.5 frame periods.
  let skips = 0;
  let reachedEof = false;
  while (
    skips < MAX_CATCHUP_SKIPS &&
    nowMs - s.nextPtsMs > s.frameMs * 1.5
  ) {
    const r = ex.ogv_decode_video_frame(s.handle, 1);
    if (r === 0) {
      reachedEof = true;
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

  if (!reachedEof) {
    const r = ex.ogv_decode_video_frame(s.handle, 0);
    if (r === 1) {
      copyRgbaAndPost(s);
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
    } else if (r === 2) {
      // 0-byte duplicate frame: keep previous uploaded RGBA texture untouched.
      s.nextPtsMs = ex.ogv_next_video_pts_ms(s.handle);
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

  if (reachedEof) {
    if (s.looping) {
      seekStream(s, 0, performance.now(), true);
    } else {
      s.ended = true;
      return Infinity;
    }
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
    if (isStreamPaused(s) || s.ended || s.vmClockEnabled) continue;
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
      const wasmBytes = msg.wasmBytes;
      if (!wasmBytes || wasmBytes.byteLength === 0) {
        throw new Error("empty wolf-ogv.wasm payload");
      }
      const result = await WebAssembly.instantiate(wasmBytes, {});
      ex = result.instance.exports;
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
    if (msg.type === "open") {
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
        vmClockEnabled,
        vmAnchorMs: vmClockEnabled ? msg.vmTimeMs : 0,
        mediaAnchorMs: 0,
        wallAnchorMs: now,
        nextPtsMs: 0,
      };
      streams.set(pictureId, stream);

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
      seekStream(s, Number(msg.timeMs), performance.now(), true);
      scheduleTick();
      break;
    }
    case "audio-sync": {
      const s = streams.get(msg.pictureId | 0);
      if (!s || !s.hasAudio) return;
      const now = performance.now();
      const targetMs = currentMediaTimeMs(s, now);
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
      const frames = ex.ogv_decode_audio(s.handle, maxFrames);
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
          globalThis.postMessage({
            type: "audio-eof",
            pictureId: s.pictureId,
            generation: s.audioGeneration,
          });
          break;
        }
        const copy = new Float32Array(sampleCount);
        copy.set(new Float32Array(ex.memory.buffer, ptr, sampleCount));
        globalThis.postMessage(
          {
            type: "audio-chunk",
            pictureId: s.pictureId,
            generation: s.audioGeneration,
            sampleRate: s.audioSampleRate,
            ptsMs,
            frames,
            pcm: copy.buffer,
          },
          [copy.buffer],
        );
      } else {
        if (frames < 0) {
          globalThis.postMessage({
            type: "error",
            pictureId: s.pictureId,
            code: "OGV_AUDIO_DECODE_FAILED",
            detail: lastWasmError(),
          });
        }
        s.audioEnded = true;
        globalThis.postMessage({
          type: "audio-eof",
          pictureId: s.pictureId,
          generation: s.audioGeneration,
        });
      }
      break;
    }
    default:
      break;
  }
};
