// Retrom browser host entry module for wolf-web (`wolf-host-v1` ABI).
// All game bytes arrive on demand through Retrom's bounded Content I/O reader.

import {createDialogController} from "./dialogs.mjs";
import {createAssetLoader, toTransferableBuffer} from "./host/asset-loader.mjs";
import {createAudioUnlocker, openAudio} from "./host/audio-host.mjs";
import {
  DIAGNOSTIC_REPORT_SCHEMA_VERSION,
  probeBrowserCapabilities,
  sanitizeDiagnosticReport,
} from "./host/diagnostic-report.mjs";
import {
  createDiagnosticsHud,
  matchesHudShortcut,
  parseHudShortcut,
} from "./host/diagnostics-hud.mjs";
import {
  applyGamepadHaptics,
  mapStandardGamepad,
  mapStandardGamepadSources,
  mergeConnectedGamepads,
  mergeConnectedGamepadsSources,
} from "./host/gamepad-mapper.mjs";
import {attachInput} from "./host/input-controller.mjs";
import {
  createCanvasCursorController,
  createPointerMoveCoalescer,
  createViewportManager,
  mapClientPointToLogical,
} from "./host/viewport-manager.mjs";
import {createVirtualKeyOverlay} from "./host/virtual-keys.mjs";

export const abi = "wolf-host-v1";
export {
  DIAGNOSTIC_REPORT_SCHEMA_VERSION,
  applyGamepadHaptics,
  createAudioUnlocker,
  createCanvasCursorController,
  createDiagnosticsHud,
  createPointerMoveCoalescer,
  createVirtualKeyOverlay,
  mapClientPointToLogical,
  mapStandardGamepad,
  mapStandardGamepadSources,
  matchesHudShortcut,
  mergeConnectedGamepads,
  mergeConnectedGamepadsSources,
  parseHudShortcut,
  probeBrowserCapabilities,
  sanitizeDiagnosticReport,
};

const SAB_HEADER_BYTES = 16;
const SAB_PAYLOAD_BYTES = 4 * 1024 * 1024;
const SAB_STATE_IDLE = 0;
const SAB_STATE_REQUEST = 1;
const SAB_STATE_READY = 2;
const SAB_STATE_WRITING = 3;
const SAB_STATE_ERROR = 4;
const SAB_STATE_ABORT = -2;
const SAB_REQ_ID_MASK = 0x0fffffff;
const packSabWord = (requestId, state) => ((requestId & SAB_REQ_ID_MASK) << 3) | (state & 0x7);

const SYNC_GROUP_MAX_FILES = 128;
const SYNC_MAX_GROUPS = 4;
const FONT_CHUNK_BYTES = 1024 * 1024;

function normalizeSafeRelativePath(value, code) {
  if (typeof value !== "string") throw new Error(code);
  const normalized = value.trim().replaceAll("\\", "/");
  if (
    !normalized ||
    normalized.startsWith("/") ||
    normalized.endsWith("/") ||
    normalized.includes("\0") ||
    normalized.includes(":")
  ) {
    throw new Error(code);
  }
  for (const part of normalized.split("/")) {
    if (!part || part === "." || part === "..") throw new Error(code);
  }
  return normalized;
}

function normalizeOverlayRoots(raw) {
  if (raw == null) return [];
  if (!Array.isArray(raw)) throw new Error("WOLF_OVERLAY_ROOTS_INVALID");
  const out = [];
  const seen = new Set();
  for (const entry of raw) {
    const normalized = normalizeSafeRelativePath(entry, "WOLF_OVERLAY_ROOTS_INVALID");
    const lower = normalized.toLowerCase();
    if (!seen.has(lower)) {
      seen.add(lower);
      out.push(normalized);
    }
  }
  return out;
}

function isRuntimeMetadataPath(path) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  const first = lower.split("/").find(part => part && part !== ".");
  return first === ".retrom";
}

function activeOverlayTier(path, overlayPrefixes) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  for (let i = 0; i < overlayPrefixes.length; i += 1) {
    if (lower.startsWith(overlayPrefixes[i])) return i;
  }
  return -1;
}

function syncPriority(path, overlayPrefixes) {
  const lower = path.toLowerCase();
  const tier = activeOverlayTier(path, overlayPrefixes);
  if (tier >= 0) {
    return lower.endsWith(".wolf") ? 0 : 2;
  }
  if (lower.endsWith(".wolf") || lower === "gamefile.data" || lower.endsWith("/gamefile.data")) {
    return 1;
  }
  if (lower.endsWith(".dat") || lower.endsWith(".mps") || lower.endsWith("game.ini")) return 3;
  return 4;
}

async function openDirectSyncGroups(config, files, overlayRoots) {
  if (
    !config.syncClientURL ||
    typeof config.openSyncGroup !== "function" ||
    !Array.isArray(files) ||
    !files.length
  ) {
    return {syncClientURL: undefined, syncGroups: []};
  }
  const overlayPrefixes = overlayRoots.map(root => `${root.toLowerCase()}/`);
  const seen = new Set();
  const candidates = files
    .filter(file => {
      if (!file || !(file.sizeBytes > 0) || seen.has(file.path)) return false;
      if (isRuntimeMetadataPath(file.path) && activeOverlayTier(file.path, overlayPrefixes) < 0) {
        return false;
      }
      seen.add(file.path);
      return true;
    })
    .sort((a, b) => {
      const pa = syncPriority(a.path, overlayPrefixes);
      const pb = syncPriority(b.path, overlayPrefixes);
      if (pa !== pb) return pa - pb;
      return (b.sizeBytes || 0) - (a.sizeBytes || 0);
    });

  const syncGroups = [];
  let syncClientURL = config.syncClientURL;
  for (
    let offset = 0;
    offset < candidates.length && syncGroups.length < SYNC_MAX_GROUPS;
    offset += SYNC_GROUP_MAX_FILES
  ) {
    const chunk = candidates.slice(offset, offset + SYNC_GROUP_MAX_FILES).map(f => f.path);
    const group = await config.openSyncGroup(chunk);
    if (group?.syncClientURL) syncClientURL = group.syncClientURL;
    syncGroups.push(group);
  }
  return {syncClientURL, syncGroups};
}

async function readOverlayFont(files, readFile, overlayFontPath) {
  if (overlayFontPath == null || overlayFontPath === "") return null;
  const normalized = normalizeSafeRelativePath(overlayFontPath, "WOLF_OVERLAY_FONT_INVALID");
  const lower = normalized.toLowerCase();
  const file = files.find(
    entry => entry && entry.path.replaceAll("\\", "/").toLowerCase() === lower,
  );
  if (!file || !(file.sizeBytes > 0)) throw new Error("WOLF_OVERLAY_FONT_NOT_FOUND");
  const out = new Uint8Array(file.sizeBytes);
  for (let offset = 0; offset < file.sizeBytes;) {
    const length = Math.min(FONT_CHUNK_BYTES, file.sizeBytes - offset);
    const chunk = await readFile(file.path, offset, length);
    if (!chunk || chunk.length !== length) throw new Error("WOLF_OVERLAY_FONT_READ_FAILED");
    out.set(chunk, offset);
    offset += length;
  }
  return out.buffer;
}

function copyTextHookBuffer(raw) {
  if (raw == null) return null;
  if (
    raw instanceof ArrayBuffer ||
    Object.prototype.toString.call(raw) === "[object ArrayBuffer]"
  ) {
    return raw.byteLength > 0 ? raw.slice(0) : null;
  }
  if (ArrayBuffer.isView(raw)) {
    if (raw.byteLength === 0) return null;
    const copy = new Uint8Array(raw.byteLength);
    copy.set(new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength));
    return copy.buffer;
  }
  throw new Error("WOLF_TEXT_HOOK_INVALID");
}

const MAX_VIDEO_FRAME_DIM = 1920;
const OGV_AUDIO_CHUNK_FRAMES = 8192;
const OGV_AUDIO_LOW_WATER_SEC = 0.35;
const OGV_AUDIO_MAX_INFLIGHT = 2;
const OGV_WORKER_BUNDLED_SOURCE = null;

function videoMimeType(path) {
  const lower = String(path || "").toLowerCase();
  if (lower.endsWith(".mp4") || lower.endsWith(".m4v")) return "video/mp4";
  if (lower.endsWith(".webm")) return "video/webm";
  if (lower.endsWith(".ogv")) return "video/ogg";
  if (lower.endsWith(".mov")) return "video/quicktime";
  if (lower.endsWith(".avi")) return "video/x-msvideo";
  if (lower.endsWith(".mkv")) return "video/x-matroska";
  return "application/octet-stream";
}

export function isOggTheoraBuffer(path, buffer) {
  const lower = String(path || "").toLowerCase();
  const bytes =
    buffer instanceof ArrayBuffer
      ? new Uint8Array(buffer, 0, Math.min(buffer.byteLength, 65536))
      : ArrayBuffer.isView(buffer)
        ? new Uint8Array(buffer.buffer, buffer.byteOffset, Math.min(buffer.byteLength, 65536))
        : null;
  if (
    bytes &&
    bytes.length >= 35 &&
    bytes[0] === 0x4f &&
    bytes[1] === 0x67 &&
    bytes[2] === 0x67 &&
    bytes[3] === 0x53
  ) {
    for (let i = 28; i + 7 <= bytes.length; i += 1) {
      if (
        bytes[i] === 0x80 &&
        bytes[i + 1] === 0x74 &&
        bytes[i + 2] === 0x68 &&
        bytes[i + 3] === 0x65 &&
        bytes[i + 4] === 0x6f &&
        bytes[i + 5] === 0x72 &&
        bytes[i + 6] === 0x61
      ) {
        return true;
      }
    }
  }
  return lower.endsWith(".ogv");
}

function createVideoController(canvas, audio, onFrame, onError, ogvOptions = {}) {
  const doc = canvas?.ownerDocument || globalThis.document;
  const win = doc?.defaultView || globalThis;
  const entries = new Map();
  let globalPaused = false;
  let closed = false;
  let ogvWorker = null;
  let ogvWorkerBlobURL = null;
  let ogvWorkerPromise = null;
  let activeOgvCount = 0;
  let lastSyncedVmTimeMs = -1;
  let ogvLedgerStats = null;
  let peakOgvResidentBytes = 0;

  const recordPeakOgvBytes = bytes => {
    if (Number.isFinite(bytes) && bytes > peakOgvResidentBytes) {
      peakOgvResidentBytes = Math.trunc(bytes);
    }
  };

  const sumOpenEntryResidentBytes = () => {
    let total = 0;
    for (const entry of entries.values()) {
      if (!entry.closed && Number.isFinite(entry.residentBytes) && entry.residentBytes > 0) {
        total += Math.trunc(entry.residentBytes);
      }
    }
    return total;
  };

  const pumpOgvAudio = entry => {
    if (
      closed ||
      globalPaused ||
      !entry ||
      entry.closed ||
      entry.kind !== "ogv" ||
      !entry.openedOnWorker ||
      !entry.hasAudio ||
      entry.audioEnded ||
      entry.paused ||
      !ogvWorker ||
      !entry.pcmStream
    ) {
      return;
    }
    if (entry.pcmStream.getState() !== "running") {
      entry.audioNeedsSync = true;
      return;
    }
    const approxChunkSec =
      entry.audioSampleRate > 0
        ? OGV_AUDIO_CHUNK_FRAMES / entry.audioSampleRate / Math.max(entry.playbackRate, 0.0625)
        : 0.18;
    while (
      entry.audioInFlight < OGV_AUDIO_MAX_INFLIGHT &&
      entry.pcmStream.bufferedSec() + entry.audioInFlight * approxChunkSec < OGV_AUDIO_LOW_WATER_SEC
    ) {
      entry.audioInFlight += 1;
      ogvWorker.postMessage({
        type: "audio-pull",
        pictureId: entry.pictureId,
        generation: entry.audioGeneration,
        maxFrames: OGV_AUDIO_CHUNK_FRAMES,
      });
    }
  };

  const syncOgvAudio = entry => {
    if (
      closed ||
      globalPaused ||
      !entry ||
      entry.closed ||
      entry.kind !== "ogv" ||
      !entry.openedOnWorker ||
      !entry.hasAudio ||
      entry.paused ||
      !ogvWorker ||
      !entry.pcmStream
    ) {
      return;
    }
    if (entry.pcmStream.getState() !== "running") {
      entry.audioNeedsSync = true;
      return;
    }
    entry.audioNeedsSync = false;
    entry.audioInFlight = 0;
    entry.pcmStream.stopSources();
    ogvWorker.postMessage({type: "audio-sync", pictureId: entry.pictureId});
  };

  const handleOgvWorkerMessage = event => {
    const msg = event.data;
    if (closed || !msg || typeof msg !== "object") return;
    if (
      msg.ogvStats &&
      typeof msg.ogvStats === "object" &&
      Number.isFinite(msg.ogvStats.residentBytes)
    ) {
      ogvLedgerStats = {
        activeStreams: Math.max(0, Math.trunc(Number(msg.ogvStats.activeStreams) || 0)),
        residentBytes: Math.max(0, Math.trunc(msg.ogvStats.residentBytes)),
      };
      recordPeakOgvBytes(ogvLedgerStats.residentBytes);
    }
    if (msg.type === "closed") {
      return;
    }
    if (msg.type === "frame") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      if (Number.isFinite(msg.residentBytes)) {
        entry.residentBytes = Math.max(0, Math.trunc(msg.residentBytes));
        recordPeakOgvBytes(sumOpenEntryResidentBytes());
      }
      onFrame(entry.pictureId, msg.width >>> 0, msg.height >>> 0, msg.buffer);
    } else if (msg.type === "opened") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      if (Number.isFinite(msg.residentBytes)) {
        entry.residentBytes = Math.max(0, Math.trunc(msg.residentBytes));
        recordPeakOgvBytes(sumOpenEntryResidentBytes());
      }
      entry.hasAudio = Boolean(msg.hasAudio);
      entry.audioSampleRate = msg.audioSampleRate >>> 0;
      entry.audioGeneration = msg.generation | 0;
      entry.audioEnded = false;
      entry.audioInFlight = 0;
      if (entry.hasAudio && !entry.pcmStream) {
        entry.pcmStream = audio?.createPcmStream?.() || null;
        entry.pcmStream?.setVolume(entry.volume);
      }
      if (entry.hasAudio && !entry.paused && !globalPaused) {
        if (entry.pcmStream?.getState() === "running") {
          pumpOgvAudio(entry);
        } else {
          entry.audioNeedsSync = true;
        }
      }
    } else if (msg.type === "audio-reset") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      entry.audioGeneration = msg.generation | 0;
      entry.audioEnded = false;
      entry.audioInFlight = 0;
      entry.pcmStream?.stopSources();
      pumpOgvAudio(entry);
    } else if (msg.type === "audio-chunk") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      if ((msg.generation | 0) !== entry.audioGeneration) return;
      entry.audioInFlight = Math.max(0, entry.audioInFlight - 1);
      if (entry.paused || globalPaused || !entry.pcmStream) return;
      const scheduled = entry.pcmStream.scheduleInterleaved(
        msg.sampleRate >>> 0,
        new Float32Array(msg.pcm),
        entry.playbackRate,
        () => pumpOgvAudio(entry),
      );
      if (scheduled) {
        pumpOgvAudio(entry);
      } else {
        entry.audioNeedsSync = true;
      }
    } else if (msg.type === "audio-eof") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      if ((msg.generation | 0) !== entry.audioGeneration) return;
      entry.audioInFlight = 0;
      entry.audioEnded = true;
    } else if (msg.type === "need-chunk") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      ogvOptions.onVideoChunkRequest?.(
        entry.pictureId,
        Math.max(0, Math.floor(Number(msg.offset) || 0)),
        Math.max(1024, Math.floor(Number(msg.length) || 131072)),
        msg.generation | 0,
      );
    } else if (msg.type === "error") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      onError(
        entry.pictureId,
        String(msg.code || "UNSUPPORTED_VIDEO_CODEC"),
        String(msg.detail || `failed to decode ${entry.path}`),
      );
    }
  };

  const ensureOgvWorker = () => {
    if (ogvWorkerPromise) return ogvWorkerPromise;
    const pendingInit = (async () => {
      if (typeof Worker !== "function") {
        throw new Error("WOLF_OGV_WORKER_UNAVAILABLE");
      }
      let wasmModule = null;
      let wasmBytes = null;
      if (typeof ogvOptions.loadOgvDecoder === "function") {
        const raw = await ogvOptions.loadOgvDecoder();
        if (closed) throw new Error("WOLF_STOPPED");
        wasmBytes = toTransferableBuffer(raw);
        if (!wasmBytes || wasmBytes.byteLength === 0) {
          throw new Error("WOLF_OGV_WASM_EMPTY");
        }
      } else {
        const wasmUrl =
          typeof ogvOptions.ogvWasmURL === "string" && ogvOptions.ogvWasmURL.length > 0
            ? ogvOptions.ogvWasmURL
            : new URL("./wolf-ogv.wasm", import.meta.url).href;
        if (ogvOptions.assetLoader) {
          const compiled = await ogvOptions.assetLoader.compileWasm(wasmUrl, {
            phase: "ogv-wasm",
            asset: "wolf-ogv.wasm",
            errorPrefix: "WOLF_OGV_WASM",
          });
          if (closed) throw new Error("WOLF_STOPPED");
          wasmModule = compiled.module;
        } else {
          const response = await fetch(wasmUrl);
          if (!response.ok) throw new Error(`WOLF_OGV_WASM_HTTP_${response.status}`);
          wasmBytes = toTransferableBuffer(await response.arrayBuffer());
          if (!wasmBytes || wasmBytes.byteLength === 0) {
            throw new Error("WOLF_OGV_WASM_EMPTY");
          }
        }
      }

      let workerUrl =
        typeof ogvOptions.ogvWorkerURL === "string" && ogvOptions.ogvWorkerURL.length > 0
          ? ogvOptions.ogvWorkerURL
          : null;
      if (!workerUrl) {
        if (typeof OGV_WORKER_BUNDLED_SOURCE === "string" && OGV_WORKER_BUNDLED_SOURCE.length > 0) {
          ogvWorkerBlobURL = URL.createObjectURL(
            new Blob([OGV_WORKER_BUNDLED_SOURCE], {type: "text/javascript"}),
          );
          workerUrl = ogvWorkerBlobURL;
        } else {
          workerUrl = new URL("./ogv-worker.mjs", import.meta.url).href;
        }
      }

      const workerInstance = new Worker(workerUrl, {type: "module", name: "Retrom WOLF OGV"});
      await new Promise((resolve, reject) => {
        const onMsg = event => {
          const msg = event.data;
          if (!msg || typeof msg !== "object") return;
          if (msg.type === "ready") {
            workerInstance.removeEventListener("message", onMsg);
            workerInstance.removeEventListener("error", onErr);
            resolve();
          } else if (msg.type === "init-error") {
            workerInstance.removeEventListener("message", onMsg);
            workerInstance.removeEventListener("error", onErr);
            reject(new Error(String(msg.error || "WOLF_OGV_INIT_FAILED")));
          }
        };
        const onErr = event => {
          workerInstance.removeEventListener("message", onMsg);
          workerInstance.removeEventListener("error", onErr);
          reject(new Error(event?.message || "WOLF_OGV_WORKER_ERROR"));
        };
        workerInstance.addEventListener("message", onMsg);
        workerInstance.addEventListener("error", onErr);
        if (wasmModule) {
          workerInstance.postMessage({type: "init", wasmModule});
        } else {
          workerInstance.postMessage({type: "init", wasmBytes}, [wasmBytes]);
        }
      });

      if (closed) {
        workerInstance.terminate();
        throw new Error("WOLF_STOPPED");
      }
      workerInstance.onmessage = handleOgvWorkerMessage;
      ogvWorker = workerInstance;
      ogvOptions.onOgvLoaded?.();
      if (globalPaused) {
        ogvWorker.postMessage({type: "set-paused-all", paused: true});
      }
      return ogvWorker;
    })();
    ogvWorkerPromise = pendingInit;
    void pendingInit.catch(() => {
      if (ogvWorkerPromise === pendingInit) {
        ogvWorkerPromise = null;
      }
    });
    return pendingInit;
  };

  const cancelFrameLoop = entry => {
    if (entry.vfcHandle && typeof entry.video?.cancelVideoFrameCallback === "function") {
      try {
        entry.video.cancelVideoFrameCallback(entry.vfcHandle);
      } catch {}
    }
    entry.vfcHandle = 0;
    if (entry.rafHandle && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(entry.rafHandle);
    }
    entry.rafHandle = 0;
  };

  const tryPlay = entry => {
    if (closed || globalPaused || entry.paused || entry.closed || entry.errored || entry.video?.error) {
      return;
    }
    const result = entry.video.play?.();
    if (result && typeof result.catch === "function") {
      result.catch(err => {
        if (entry.closed || entry.errored || closed) return;
        if (err?.name === "NotAllowedError" && !entry.video.muted) {
          entry.autoplayMuted = true;
          entry.video.muted = true;
          const retry = entry.video.play?.();
          if (retry && typeof retry.catch === "function") {
            retry.catch(retryErr => {
              if (entry.closed || entry.errored || closed || retryErr?.name === "AbortError") return;
              onError(
                entry.pictureId,
                "VIDEO_PLAY_FAILED",
                `muted video playback failed for ${entry.path}: ${retryErr?.message || retryErr}`,
              );
            });
          }
          return;
        }
        if (err?.name === "AbortError") return;
        onError(
          entry.pictureId,
          "VIDEO_PLAY_FAILED",
          `video playback failed for ${entry.path}: ${err?.message || err}`,
        );
      });
    }
  };

  const captureFrame = entry => {
    if (closed || entry.closed || entry.errored) return;
    const video = entry.video;
    if (!video || video.error || video.readyState < 2) return;
    const rawW = video.videoWidth | 0;
    const rawH = video.videoHeight | 0;
    if (rawW <= 0 || rawH <= 0) return;
    const maxDim = Math.max(rawW, rawH);
    const scale = maxDim > MAX_VIDEO_FRAME_DIM ? MAX_VIDEO_FRAME_DIM / maxDim : 1;
    const width = Math.max(1, Math.round(rawW * scale));
    const height = Math.max(1, Math.round(rawH * scale));
    if (!entry.frameCanvas) {
      entry.frameCanvas = doc.createElement("canvas");
      entry.frameCtx = entry.frameCanvas.getContext("2d", {willReadFrequently: true});
    }
    if (!entry.frameCtx) return;
    if (entry.frameCanvas.width !== width) entry.frameCanvas.width = width;
    if (entry.frameCanvas.height !== height) entry.frameCanvas.height = height;
    try {
      entry.frameCtx.drawImage(video, 0, 0, width, height);
      const imageData = entry.frameCtx.getImageData(0, 0, width, height);
      const bytes = imageData.data;
      const buffer =
        bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
          ? bytes.buffer
          : bytes.slice().buffer;
      entry.captureErrorCount = 0;
      entry.lastCapturedTime = video.currentTime;
      onFrame(entry.pictureId, width, height, buffer);
    } catch (err) {
      entry.captureErrorCount = (entry.captureErrorCount || 0) + 1;
      if (entry.captureErrorCount === 1 || entry.captureErrorCount % 60 === 0) {
        onError(
          entry.pictureId,
          "VIDEO_FRAME_CAPTURE_ERROR",
          `video frame capture failed for ${entry.path} (count=${entry.captureErrorCount}): ${err?.message || err}`,
        );
      }
    }
  };

  const scheduleNextFrame = entry => {
    if (closed || entry.closed || entry.errored || entry.video?.error) return;
    const video = entry.video;
    if (typeof video.requestVideoFrameCallback === "function") {
      entry.vfcHandle = video.requestVideoFrameCallback(() => {
        entry.vfcHandle = 0;
        captureFrame(entry);
        scheduleNextFrame(entry);
      });
    } else if (typeof win.requestAnimationFrame === "function") {
      entry.rafHandle = win.requestAnimationFrame(() => {
        entry.rafHandle = 0;
        if (video.readyState >= 2 && video.currentTime !== entry.lastCapturedTime) {
          captureFrame(entry);
        }
        scheduleNextFrame(entry);
      });
    }
  };

  const closeOne = pictureId => {
    const entry = entries.get(pictureId);
    if (!entry) return;
    entries.delete(pictureId);
    entry.closed = true;
    if (entry.kind === "ogv") {
      activeOgvCount = Math.max(0, activeOgvCount - 1);
      entry.pendingBuffer = null;
      entry.pendingInitialChunk = null;
      try {
        entry.pcmStream?.dispose?.();
      } catch {}
      entry.pcmStream = null;
      if (entry.openedOnWorker && ogvWorker) {
        try {
          ogvWorker.postMessage({type: "close", pictureId});
        } catch {}
      }
      return;
    }
    cancelFrameLoop(entry);
    try {
      entry.video?.pause?.();
    } catch {}
    try {
      entry.disconnectAudio?.();
    } catch {}
    if (entry.video) {
      entry.video.onloadedmetadata = null;
      entry.video.onloadeddata = null;
      entry.video.onseeked = null;
      entry.video.onerror = null;
      if (typeof entry.video.removeAttribute === "function") {
        entry.video.removeAttribute("src");
      } else {
        entry.video.src = "";
      }
      try {
        entry.video.load?.();
      } catch {}
    }
    if (entry.url && typeof URL.revokeObjectURL === "function") {
      try {
        URL.revokeObjectURL(entry.url);
      } catch {}
    }
    entry.frameCanvas = null;
    entry.frameCtx = null;
  };

  return {
    open(pictureId, path, looping, buffer, vmTimeMs = undefined) {
      if (closed) return;
      closeOne(pictureId);
      if (isOggTheoraBuffer(path, buffer)) {
        const transferable = toTransferableBuffer(buffer);
        if (!transferable || transferable.byteLength === 0) {
          onError(pictureId, "OGV_EMPTY_BUFFER", `empty OGV video buffer for ${path}`);
          return;
        }
        const openVmTimeMs = Number.isFinite(vmTimeMs) ? vmTimeMs : undefined;
        const entry = {
          kind: "ogv",
          pictureId,
          path,
          looping: Boolean(looping),
          playbackRate: 1,
          volume: 1,
          pendingSeekMs: null,
          pendingBuffer: transferable,
          openVmTimeMs,
          paused: false,
          openedOnWorker: false,
          hasAudio: false,
          audioSampleRate: 0,
          audioGeneration: 0,
          audioInFlight: 0,
          audioEnded: false,
          audioNeedsSync: false,
          residentBytes: transferable.byteLength >>> 0,
          pcmStream: null,
          closed: false,
        };
        entries.set(pictureId, entry);
        activeOgvCount += 1;
        lastSyncedVmTimeMs = -1;
        void ensureOgvWorker().then(
          workerInstance => {
            if (entry.closed || closed || !entry.pendingBuffer) return;
            const buf = entry.pendingBuffer;
            entry.pendingBuffer = null;
            entry.openedOnWorker = true;
            const pendingSeekMs = entry.pendingSeekMs;
            entry.pendingSeekMs = null;
            const msg = {
              type: "open",
              pictureId,
              path,
              looping: entry.looping,
              paused: entry.paused,
              playbackRate: entry.playbackRate,
              pendingSeekMs,
              buffer: buf,
            };
            if (Number.isFinite(entry.openVmTimeMs)) {
              msg.vmTimeMs = entry.openVmTimeMs;
            }
            workerInstance.postMessage(msg, [buf]);
          },
          error => {
            if (entry.closed || closed) return;
            entry.pendingBuffer = null;
            onError(
              pictureId,
              "OGV_DECODER_LOAD_FAILED",
              `failed to load OGV decoder for ${path}: ${error?.message || error}`,
            );
          },
        );
        return;
      }
      if (typeof doc?.createElement !== "function" || typeof URL?.createObjectURL !== "function") {
        onError(pictureId, "VIDEO_HOST_UNAVAILABLE", "DOM video element unavailable");
        return;
      }
      const blob = new Blob([buffer], {type: videoMimeType(path)});
      const url = URL.createObjectURL(blob);
      const video = doc.createElement("video");
      video.playsInline = true;
      video.preload = "auto";
      video.loop = Boolean(looping);
      video.muted = false;
      video.src = url;
      let disconnectAudio = null;
      try {
        disconnectAudio = audio?.connectMediaElement?.(video) || null;
      } catch (err) {
        disconnectAudio = null;
        onError(
          pictureId,
          "VIDEO_AUDIO_ROUTE_ERROR",
          `failed to route video audio for ${path}: ${err?.message || err}`,
        );
      }
      const entry = {
        kind: "html",
        pictureId,
        path,
        url,
        video,
        disconnectAudio,
        frameCanvas: null,
        frameCtx: null,
        vfcHandle: 0,
        rafHandle: 0,
        lastCapturedTime: -1,
        playbackRate: 1,
        volume: 1,
        pendingSeekSec: null,
        paused: false,
        autoplayMuted: false,
        errored: false,
        closed: false,
      };
      const applyPendingMediaProps = () => {
        try {
          video.playbackRate = entry.playbackRate;
        } catch {}
        try {
          video.volume = entry.volume;
        } catch {}
        if (entry.pendingSeekSec !== null) {
          const targetSec = entry.pendingSeekSec;
          entry.pendingSeekSec = null;
          try {
            video.currentTime = targetSec;
          } catch {}
        }
      };
      video.onloadedmetadata = () => {
        if (entry.closed || entry.errored || closed || video.error) return;
        applyPendingMediaProps();
      };
      video.onloadeddata = () => {
        if (entry.closed || entry.errored || closed || video.error) return;
        applyPendingMediaProps();
        captureFrame(entry);
        tryPlay(entry);
      };
      video.onseeked = () => {
        if (entry.closed || entry.errored || closed || video.error) return;
        captureFrame(entry);
      };
      video.onerror = () => {
        if (entry.closed || entry.errored || closed) return;
        entry.errored = true;
        cancelFrameLoop(entry);
        try {
          video.pause?.();
        } catch {}
        const code = video.error?.code ?? 0;
        const msg = video.error?.message || `media error code ${code}`;
        onError(pictureId, "UNSUPPORTED_VIDEO_CODEC", `failed to decode ${path}: ${msg}`);
      };
      entries.set(pictureId, entry);
      scheduleNextFrame(entry);
      tryPlay(entry);
    },
    openStream(
      pictureId,
      path,
      looping,
      totalBytes,
      initialChunk,
      initialEof = false,
      vmTimeMs = undefined,
    ) {
      if (closed) return;
      closeOne(pictureId);
      const transferable = initialChunk ? toTransferableBuffer(initialChunk) : null;
      const openVmTimeMs = Number.isFinite(vmTimeMs) ? vmTimeMs : undefined;
      const entry = {
        kind: "ogv",
        streaming: true,
        pictureId,
        path,
        looping: Boolean(looping),
        totalBytes: Math.max(0, Math.floor(Number(totalBytes) || 0)),
        playbackRate: 1,
        volume: 1,
        pendingSeekMs: null,
        pendingBuffer: null,
        pendingInitialChunk: transferable,
        initialEof: Boolean(initialEof),
        openVmTimeMs,
        paused: false,
        openedOnWorker: false,
        hasAudio: false,
        audioSampleRate: 0,
        audioGeneration: 0,
        audioInFlight: 0,
        audioEnded: false,
        audioNeedsSync: false,
        pcmStream: null,
        closed: false,
      };
      entries.set(pictureId, entry);
      activeOgvCount += 1;
      lastSyncedVmTimeMs = -1;
      void ensureOgvWorker().then(
        workerInstance => {
          if (entry.closed || closed) return;
          const initBuf = entry.pendingInitialChunk;
          entry.pendingInitialChunk = null;
          entry.openedOnWorker = true;
          const pendingSeekMs = entry.pendingSeekMs;
          entry.pendingSeekMs = null;
          const msg = {
            type: "open-stream",
            pictureId,
            path,
            totalBytes: entry.totalBytes,
            looping: entry.looping,
            paused: entry.paused,
            playbackRate: entry.playbackRate,
            pendingSeekMs,
            initialChunk: initBuf,
            initialEof: entry.initialEof,
          };
          if (Number.isFinite(entry.openVmTimeMs)) {
            msg.vmTimeMs = entry.openVmTimeMs;
          }
          if (initBuf && initBuf.byteLength > 0) {
            workerInstance.postMessage(msg, [initBuf]);
          } else {
            workerInstance.postMessage(msg);
          }
        },
        error => {
          if (entry.closed || closed) return;
          entry.pendingInitialChunk = null;
          onError(
            pictureId,
            "OGV_DECODER_LOAD_FAILED",
            `failed to load OGV decoder for ${path}: ${error?.message || error}`,
          );
        },
      );
    },
    deliverChunk(pictureId, generation, offset, buffer, eof, error = null) {
      const entry = entries.get(pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv" || !entry.openedOnWorker || !ogvWorker) {
        return;
      }
      const transferable = buffer ? toTransferableBuffer(buffer) : null;
      const msg = {
        type: "stream-chunk",
        pictureId: entry.pictureId,
        generation: generation | 0,
        offset: Math.max(0, Math.floor(Number(offset) || 0)),
        buffer: transferable,
        eof: Boolean(eof),
        error: error ? String(error) : null,
      };
      if (transferable && transferable.byteLength > 0) {
        ogvWorker.postMessage(msg, [transferable]);
      } else {
        ogvWorker.postMessage(msg);
      }
    },
    closeOne,
    setPausedOne(pictureId, paused) {
      const entry = entries.get(pictureId);
      if (!entry || entry.closed) return;
      entry.paused = Boolean(paused);
      if (entry.kind === "ogv") {
        if (entry.paused || globalPaused) {
          entry.pcmStream?.stopSources();
          entry.audioInFlight = 0;
          entry.audioNeedsSync = true;
        }
        if (entry.openedOnWorker && ogvWorker) {
          ogvWorker.postMessage({type: "set-paused", pictureId, paused: entry.paused});
          if (!entry.paused && !globalPaused) {
            syncOgvAudio(entry);
          }
        }
        return;
      }
      if (entry.paused || globalPaused) {
        try {
          entry.video.pause?.();
        } catch {}
      } else {
        tryPlay(entry);
      }
    },
    setSpeedOne(pictureId, speedPct) {
      const entry = entries.get(pictureId);
      if (!entry || entry.closed) return;
      const pct = Number(speedPct);
      if (!Number.isFinite(pct) || pct <= 0) {
        entry.paused = true;
        if (entry.kind === "ogv") {
          entry.pcmStream?.stopSources();
          entry.audioInFlight = 0;
          entry.audioNeedsSync = true;
          if (entry.openedOnWorker && ogvWorker) {
            ogvWorker.postMessage({type: "set-paused", pictureId, paused: true});
          }
          return;
        }
        try {
          entry.video.pause?.();
        } catch {}
        return;
      }
      const rate = Math.max(0.0625, Math.min(16, pct * 0.01));
      entry.playbackRate = rate;
      entry.paused = false;
      if (entry.kind === "ogv") {
        if (entry.openedOnWorker && ogvWorker) {
          ogvWorker.postMessage({type: "set-speed", pictureId, playbackRate: rate});
          if (!globalPaused) {
            syncOgvAudio(entry);
          }
        }
        return;
      }
      try {
        entry.video.playbackRate = rate;
      } catch {}
      tryPlay(entry);
    },
    seekMsOne(pictureId, timeMs) {
      const entry = entries.get(pictureId);
      if (!entry || entry.closed) return;
      const ms = Number(timeMs);
      const safeMs = Math.max(0, Number.isFinite(ms) ? ms : 0);
      if (entry.kind === "ogv") {
        if (entry.openedOnWorker && ogvWorker) {
          entry.pendingSeekMs = null;
          entry.pcmStream?.stopSources();
          entry.audioInFlight = 0;
          ogvWorker.postMessage({type: "seek", pictureId, timeMs: safeMs});
        } else {
          entry.pendingSeekMs = safeMs;
        }
        return;
      }
      const sec = safeMs / 1000;
      if (entry.video.readyState >= 1) {
        entry.pendingSeekSec = null;
        try {
          entry.video.currentTime = sec;
        } catch {}
        if (entry.video.readyState >= 2) {
          captureFrame(entry);
        }
      } else {
        entry.pendingSeekSec = sec;
      }
    },
    setVolumeOne(pictureId, volumePct) {
      const entry = entries.get(pictureId);
      if (!entry || entry.closed) return;
      const raw = Number(volumePct);
      const v = Math.max(0, Math.min(100, Number.isFinite(raw) ? raw : 0));
      const gain = Math.max(0, Math.min(1, 1 - Math.pow((100 - v) / 100, 3)));
      entry.volume = gain;
      if (entry.kind === "ogv") {
        entry.pcmStream?.setVolume(gain);
        return;
      }
      try {
        entry.video.volume = gain;
      } catch {}
    },
    setPausedAll(paused) {
      globalPaused = Boolean(paused);
      if (ogvWorker) {
        try {
          ogvWorker.postMessage({type: "set-paused-all", paused: globalPaused});
        } catch {}
      }
      for (const entry of entries.values()) {
        if (entry.closed) continue;
        if (entry.kind === "ogv") {
          if (globalPaused || entry.paused) {
            entry.pcmStream?.stopSources();
            entry.audioInFlight = 0;
            entry.audioNeedsSync = true;
          } else {
            syncOgvAudio(entry);
          }
          continue;
        }
        if (globalPaused || entry.paused) {
          try {
            entry.video.pause?.();
          } catch {}
        } else {
          tryPlay(entry);
        }
      }
    },
    onUserGesture() {
      if (closed || globalPaused) return;
      for (const entry of entries.values()) {
        if (entry.closed || entry.paused) continue;
        if (entry.kind === "ogv") {
          if (entry.hasAudio && entry.audioNeedsSync && entry.pcmStream?.getState() === "running") {
            syncOgvAudio(entry);
          }
          continue;
        }
        if (entry.autoplayMuted) {
          entry.autoplayMuted = false;
          entry.video.muted = false;
        }
        if (entry.video.paused && !entry.video.ended) {
          tryPlay(entry);
        }
      }
    },
    syncVmClock(vmTimeMs) {
      if (
        closed ||
        activeOgvCount <= 0 ||
        !ogvWorker ||
        !Number.isFinite(vmTimeMs) ||
        vmTimeMs === lastSyncedVmTimeMs
      ) {
        return;
      }
      lastSyncedVmTimeMs = vmTimeMs;
      try {
        ogvWorker.postMessage({type: "vm-clock", vmTimeMs});
      } catch {}
    },
    getVideoStats() {
      let htmlStreams = 0;
      let ogvStreams = 0;
      let fallbackResidentBytes = 0;
      for (const entry of entries.values()) {
        if (entry.closed) continue;
        if (entry.kind === "ogv") {
          ogvStreams += 1;
        } else {
          htmlStreams += 1;
        }
        if (Number.isFinite(entry.residentBytes) && entry.residentBytes > 0) {
          fallbackResidentBytes += Math.trunc(entry.residentBytes);
        }
      }
      const residentBytes = ogvLedgerStats ? ogvLedgerStats.residentBytes : fallbackResidentBytes;
      recordPeakOgvBytes(residentBytes);
      if (ogvLedgerStats) {
        return {
          activeStreams: htmlStreams + Math.max(ogvStreams, ogvLedgerStats.activeStreams),
          residentBytes,
          peakResidentBytes: peakOgvResidentBytes,
        };
      }
      return {
        activeStreams: htmlStreams + ogvStreams,
        residentBytes,
        peakResidentBytes: peakOgvResidentBytes,
      };
    },
    closeAll() {
      closed = true;
      ogvLedgerStats = null;
      for (const id of [...entries.keys()]) {
        closeOne(id);
      }
      if (ogvWorker) {
        try {
          ogvWorker.postMessage({type: "close-all"});
        } catch {}
        try {
          ogvWorker.terminate();
        } catch {}
        ogvWorker = null;
      }
      ogvWorkerPromise = null;
      if (ogvWorkerBlobURL && typeof URL.revokeObjectURL === "function") {
        try {
          URL.revokeObjectURL(ogvWorkerBlobURL);
        } catch {}
        ogvWorkerBlobURL = null;
      }
    },
  };
}

export async function create(config) {
  const {canvas, files, readFile, onFailure, onExit, onSize, onStuck} = config || {};
  if (!canvas || !Array.isArray(files) || typeof readFile !== "function") {
    throw new Error("WOLF_CONFIG_INVALID");
  }
  if (
    !globalThis.crossOriginIsolated ||
    typeof SharedArrayBuffer !== "function" ||
    typeof OffscreenCanvas !== "function" ||
    typeof Worker !== "function"
  ) {
    throw new Error("WOLF_ISOLATION_REQUIRED");
  }

  const shared = new SharedArrayBuffer(SAB_HEADER_BYTES + SAB_PAYLOAD_BYTES);
  const sabState = new Int32Array(shared, 0, 4);
  const sabData = new Uint8Array(shared, SAB_HEADER_BYTES);

  let worker = null;
  let audio = null;
  let audioUnlocker = null;
  let videoController = null;
  let disposeInput = null;
  let virtualKeys = null;
  let dialogs = null;
  let diagnosticsHud = null;
  let cursorController = createCanvasCursorController(canvas);
  const emitDiagnosticEvent = diag => {
    const code = String(diag?.code || "DIAGNOSTIC");
    const detail = String(diag?.detail || "");
    const severity = diag?.severity ? String(diag.severity) : undefined;
    try {
      if (severity === "cosmetic" || severity === "info") {
        console.info(`[wolf-web] ${code}:`, detail);
      } else {
        console.warn(`[wolf-web] ${code}:`, detail);
      }
    } catch {}
    config.onDiagnostic?.(severity ? {code, detail, severity} : {code, detail});
  };
  const assetLoader = createAssetLoader({
    assetCache: config.assetCache,
    assetCacheVersion: config.assetCacheVersion,
    onLoadProgress: config.onLoadProgress,
    onDiagnostic: emitDiagnosticEvent,
  });
  const readDevicePixelRatio = () =>
    Number(canvas.ownerDocument?.defaultView?.devicePixelRatio ?? globalThis.devicePixelRatio ?? 1) || 1;
  const viewportManager = createViewportManager(canvas, {
    scalingMode: config.scalingMode,
    maxDevicePixelRatio: config.maxDevicePixelRatio,
    lockLandscapeOnFullscreen: config.lockLandscapeOnFullscreen,
    fullscreenTarget: config.fullscreenTarget,
    onLayout: layout => {
      notify("viewport-layout", {
        effectiveDpr: layout.effectiveDpr,
        backingWidth: layout.backingWidth,
        backingHeight: layout.backingHeight,
      });
      try {
        config.onLayout?.(layout);
      } catch {}
    },
  });
  let closing = null;
  let stopped = false;
  let exited = false;
  let pausedState = false;
  let desiredPaused = false;
  let lifecycleChain = Promise.resolve();
  let readyState = false;
  let nextId = 0;
  let frames = 0;
  let exitOnStart = false;
  let backend = "software2d";
  let status = {progress: false, revision: "0", changed: false};
  let size = {width: canvas.width || 640, height: canvas.height || 480};
  let fontRequested = false;
  let fontLoaded = false;
  let fallbackFontLoaded = false;
  let soundfontRequested = false;
  let soundfontLoaded = false;
  let ogvDecoderLoaded = false;
  let untransferredPorts = [];
  const pending = new Map();
  const stuckListeners = new Set();
  if (typeof onStuck === "function") {
    stuckListeners.add(onStuck);
  }

  const command = (type, values = {}) =>
    new Promise((resolve, reject) => {
      if (stopped) {
        reject(new Error("WOLF_STOPPED"));
        return;
      }
      const id = ++nextId;
      pending.set(id, {resolve, reject});
      worker.postMessage({type, id, ...values});
    });

  const enqueueLifecycle = fn => {
    const run = lifecycleChain.then(fn, fn);
    lifecycleChain = run.then(() => {}, () => {});
    return run;
  };

  const notify = (type, values = {}) => {
    if (stopped || !worker) return false;
    if (type === "input") {
      if (!readyState || exited) return false;
      if (pausedState && values?.input?.kind !== "release") return false;
    }
    worker.postMessage({type, ...values});
    return true;
  };

  const close = reason =>
    (closing ??= (async () => {
      const rejectError =
        reason instanceof Error
          ? reason
          : reason && typeof reason === "object" && typeof reason.message === "string"
            ? reason
            : new Error(reason ? String(reason) : "WOLF_STOPPED");
      stopped = true;
      applyGamepadHaptics(canvas.ownerDocument?.defaultView || globalThis, ["Stop"], config.onDiagnostic);
      cursorController.restore();
      diagnosticsHud?.dispose();
      viewportManager.dispose();
      dialogs?.close();
      videoController?.closeAll();
      virtualKeys?.dispose();
      disposeInput?.();
      for (const port of untransferredPorts) {
        try {
          port.close();
        } catch {}
      }
      untransferredPorts = [];
      Atomics.store(sabState, 0, SAB_STATE_ABORT);
      Atomics.notify(sabState, 0);
      try {
        worker?.postMessage({type: "close"});
      } catch {}
      worker?.terminate();
      for (const {reject} of pending.values()) {
        reject(rejectError);
      }
      pending.clear();
      await audio?.close();
    })());

  const reportFailure = error => {
    if (!stopped) {
      onFailure?.(error);
      void close(error).catch(err => onFailure?.(err));
    }
  };

  try {
    const workerURL = config.workerURL || new URL("./wolf-worker.mjs", import.meta.url).href;
    const audioWorkletURL =
      config.audioWorkletURL || new URL("./audio-worklet.mjs", import.meta.url).href;

    worker = new Worker(workerURL, {type: "module", name: "Retrom WOLF"});
    worker.onerror = event => reportFailure(new Error(event.message || "WOLF_WORKER_ERROR"));

    dialogs = createDialogController(canvas, (dialogId, text) => {
      cursorController.setModalOpen(false);
      notify("text-input-answer", {dialogId, text});
    });

    const exportDiagnosticReport = async () => {
      if (stopped) throw new Error("WOLF_STOPPED");
      const workerSnap = await command("export-diagnostic-report");
      const video = videoController?.getVideoStats?.() || {
        activeStreams: 0,
        residentBytes: 0,
        peakResidentBytes: 0,
      };
      const capabilities = probeBrowserCapabilities(canvas.ownerDocument?.defaultView || globalThis);
      return sanitizeDiagnosticReport({
        ...workerSnap,
        video,
        capabilities,
        generatedAt: new Date().toISOString(),
      });
    };

    let hudUserToggledBeforeReady = false;
    diagnosticsHud = createDiagnosticsHud(canvas, {
      shortcut: config.debugHudShortcut ?? null,
      isDialogOpen: () => Boolean(dialogs?.isOpen()),
      exportReport: exportDiagnosticReport,
      onVisibilityChange: visible => {
        if (readyState && !stopped) {
          notify("set-debug-hud", {visible});
        } else if (!readyState) {
          hudUserToggledBeforeReady = true;
        }
      },
    });

    const ready = new Promise((resolve, reject) => {
      pending.set(0, {resolve, reject});
      worker.onmessage = async event => {
        const message = event.data;
        if (stopped || !message) return;
        if (message.type === "size") {
          size = {width: message.width, height: message.height};
          viewportManager.applyLayout(size);
          onSize?.(message.width, message.height);
        } else if (message.type === "load-progress") {
          try {
            config.onLoadProgress?.({
              phase: message.phase,
              asset: message.asset,
              loadedBytes: message.loadedBytes,
              totalBytes: message.totalBytes,
              fromCache: Boolean(message.fromCache),
            });
          } catch {}
        } else if (message.type === "cursor") {
          cursorController.setGameVisible(message.visible);
        } else if (message.type === "read") {
          const reqId = (message.requestId | 0) & SAB_REQ_ID_MASK;
          if (reqId === 0) return;
          const expectedReqWord = packSabWord(reqId, SAB_STATE_REQUEST);
          const writingWord = packSabWord(reqId, SAB_STATE_WRITING);
          const readyWord = packSabWord(reqId, SAB_STATE_READY);
          const errorWord = packSabWord(reqId, SAB_STATE_ERROR);
          let enteredWriting = false;
          try {
            const file = files[message.file];
            if (
              !file ||
              !Number.isSafeInteger(message.offset) ||
              message.offset < 0 ||
              !Number.isSafeInteger(message.length) ||
              message.length < 1 ||
              message.length > sabData.length ||
              message.offset + message.length > file.sizeBytes
            ) {
              throw new Error("WOLF_READ_INVALID");
            }
            const rawBytes = await readFile(file.path, message.offset, message.length);
            if (stopped || Atomics.load(sabState, 2) !== reqId) return;
            const bytes =
              rawBytes instanceof Uint8Array
                ? rawBytes
                : ArrayBuffer.isView(rawBytes) && rawBytes.BYTES_PER_ELEMENT === 1
                  ? new Uint8Array(rawBytes.buffer, rawBytes.byteOffset, rawBytes.byteLength)
                  : null;
            if (!bytes || bytes.length !== message.length) {
              throw new Error("WOLF_READ_LENGTH_MISMATCH");
            }
            if (Atomics.compareExchange(sabState, 0, expectedReqWord, writingWord) !== expectedReqWord) {
              return;
            }
            enteredWriting = true;
            sabData.set(bytes);
            Atomics.store(sabState, 1, bytes.length);
            if (Atomics.compareExchange(sabState, 0, writingWord, readyWord) === writingWord) {
              Atomics.notify(sabState, 0);
            }
          } catch (error) {
            if (stopped) return;
            let claimed = false;
            if (enteredWriting) {
              claimed =
                Atomics.compareExchange(sabState, 0, writingWord, errorWord) === writingWord;
            } else if (Atomics.load(sabState, 2) === reqId) {
              claimed =
                Atomics.compareExchange(sabState, 0, expectedReqWord, errorWord) === expectedReqWord;
            }
            if (claimed) {
              Atomics.notify(sabState, 0);
              reportFailure(error);
            } else {
              try {
                console.warn("[wolf-web] ignored stale SAB read error:", error);
              } catch {}
            }
          }
        } else if (message.type === "started" || message.type === "status") {
          frames = message.frames;
          if (Number.isFinite(message.vmTimeMs)) {
            videoController?.syncVmClock?.(message.vmTimeMs);
          }
          status = {
            progress: Boolean(message.progress),
            revision: String(message.revision ?? "0"),
            changed: Boolean(message.changed),
          };
          if (message.type === "started") {
            if (typeof message.backend === "string") backend = message.backend;
            if (typeof message.fontLoaded === "boolean") fontLoaded = message.fontLoaded;
            if (typeof message.fallbackFontLoaded === "boolean") {
              fallbackFontLoaded = message.fallbackFontLoaded;
            }
            exitOnStart = Boolean(message.exitRequested);
            pending.get(0)?.resolve();
            pending.delete(0);
          }
        } else if (message.type === "result") {
          const call = pending.get(message.id);
          pending.delete(message.id);
          if (message.error) call?.reject(new Error(message.error));
          else call?.resolve(message.value);
        } else if (message.type === "failure") {
          reportFailure(new Error(message.error));
        } else if (message.type === "exit") {
          exited = true;
          audio?.setActive(false);
          applyGamepadHaptics(
            canvas.ownerDocument?.defaultView || globalThis,
            ["Stop"],
            config.onDiagnostic,
          );
          disposeInput?.release();
          virtualKeys?.release();
          videoController?.closeAll();
          onExit?.();
        } else if (message.type === "haptic") {
          applyGamepadHaptics(
            canvas.ownerDocument?.defaultView || globalThis,
            message.commands,
            config.onDiagnostic,
          );
        } else if (message.type === "video-open") {
          if (message.streamMode) {
            videoController?.openStream(
              message.pictureId | 0,
              message.path,
              Boolean(message.looping),
              Number(message.totalBytes) || 0,
              message.initialChunk,
              Boolean(message.initialEof),
              Number.isFinite(message.vmTimeMs) ? message.vmTimeMs : undefined,
            );
          } else {
            videoController?.open(
              message.pictureId | 0,
              message.path,
              Boolean(message.looping),
              message.buffer,
              Number.isFinite(message.vmTimeMs) ? message.vmTimeMs : undefined,
            );
          }
        } else if (message.type === "video-chunk-res") {
          videoController?.deliverChunk(
            message.pictureId | 0,
            message.generation | 0,
            Number(message.offset) || 0,
            message.buffer,
            Boolean(message.eof),
            message.error,
          );
        } else if (message.type === "video-close") {
          videoController?.closeOne(message.pictureId | 0);
        } else if (message.type === "video-pause") {
          videoController?.setPausedOne(message.pictureId | 0, Boolean(message.paused));
        } else if (message.type === "video-speed") {
          videoController?.setSpeedOne(message.pictureId | 0, Number(message.speedPct));
        } else if (message.type === "video-seek-ms") {
          videoController?.seekMsOne(message.pictureId | 0, Number(message.timeMs));
        } else if (message.type === "video-volume") {
          videoController?.setVolumeOne(message.pictureId | 0, Number(message.volumePct));
        } else if (message.type === "need-font") {
          if (fontRequested || stopped) return;
          fontRequested = true;
          void (async () => {
            try {
              let raw = null;
              if (typeof config.loadFont === "function") {
                raw = await config.loadFont();
              } else if (typeof config.fontURL === "string" && config.fontURL.length > 0) {
                raw = await assetLoader.fetchArrayBuffer(config.fontURL, {
                  phase: "font",
                  asset: "font.ttf",
                  errorPrefix: "WOLF_FONT",
                });
              }
              if (stopped || !worker) return;
              const buffer = toTransferableBuffer(raw);
              if (!buffer || buffer.byteLength === 0) {
                throw new Error("WOLF_FONT_EMPTY");
              }
              worker.postMessage({type: "font", buffer}, [buffer]);
            } catch (error) {
              if (!stopped && worker) {
                worker.postMessage({
                  type: "font-error",
                  error: String(error?.message || error || "WOLF_FONT_LOAD_FAILED"),
                });
              }
            }
          })();
        } else if (message.type === "font-loaded") {
          fontLoaded = true;
          fallbackFontLoaded = true;
        } else if (message.type === "need-soundfont") {
          if (soundfontRequested || stopped) return;
          soundfontRequested = true;
          void (async () => {
            try {
              let raw = null;
              if (typeof config.loadSoundfont === "function") {
                raw = await config.loadSoundfont();
              } else if (typeof config.soundfontURL === "string" && config.soundfontURL.length > 0) {
                raw = await assetLoader.fetchArrayBuffer(config.soundfontURL, {
                  phase: "soundfont",
                  asset: "soundfont.sf2",
                  errorPrefix: "WOLF_SOUNDFONT",
                });
              }
              if (stopped || !worker) return;
              const buffer = toTransferableBuffer(raw);
              if (!buffer || buffer.byteLength === 0) {
                throw new Error("WOLF_SOUNDFONT_EMPTY");
              }
              worker.postMessage({type: "soundfont", buffer}, [buffer]);
            } catch (error) {
              const detail = String(error?.message || error || "WOLF_SOUNDFONT_LOAD_FAILED");
              try {
                console.warn(`[wolf-web] soundfont unavailable (${detail}); continuing with NullMidiSynth`);
              } catch {}
              config.onDiagnostic?.({code: "WOLF_SOUNDFONT_LOAD_ERROR", detail});
              if (!stopped && worker) {
                worker.postMessage({type: "soundfont-error", error: detail});
              }
            }
          })();
        } else if (message.type === "soundfont-loaded") {
          soundfontLoaded = true;
        } else if (message.type === "telemetry") {
          const video = videoController?.getVideoStats?.() || {
            activeStreams: 0,
            residentBytes: 0,
            peakResidentBytes: 0,
          };
          diagnosticsHud?.update({...message.snapshot, video});
        } else if (message.type === "diagnostic") {
          emitDiagnosticEvent(message);
        } else if (message.type === "stuck") {
          const reports = Array.isArray(message.reports) ? message.reports : [];
          for (const report of reports) {
            if (!report || typeof report !== "object") continue;
            try {
              console.warn(report.summary || "[STUCK]", report);
            } catch {}
            for (const listener of stuckListeners) {
              try {
                listener(report);
              } catch {}
            }
            if (typeof CustomEvent === "function" && typeof canvas.dispatchEvent === "function") {
              try {
                canvas.dispatchEvent(new CustomEvent("wolf-stuck", {detail: report}));
              } catch {}
            }
          }
        } else if (message.type === "text-input") {
          disposeInput?.release();
          virtualKeys?.release();
          cursorController.setModalOpen(true);
          dialogs.openTextInputDialog(message.dialog);
        }
      };
    });
    void ready.catch(() => {});

    const overlayRoots = normalizeOverlayRoots(config.overlayRoots);
    const textHook = copyTextHookBuffer(config.textHook);
    const [overlayFont, directSync] = await Promise.all([
      readOverlayFont(files, readFile, config.overlayFontPath),
      openDirectSyncGroups(config, files, overlayRoots),
    ]);

    untransferredPorts = directSync.syncGroups.map(group => group.port).filter(Boolean);
    audio = await openAudio(audioWorkletURL);
    audioUnlocker = createAudioUnlocker(audio, () => videoController?.onUserGesture());
    videoController = createVideoController(
      canvas,
      audio,
      (pictureId, width, height, buffer) => {
        if (!stopped && worker) {
          worker.postMessage({type: "video-frame", pictureId, width, height, buffer}, [buffer]);
        }
      },
      (pictureId, code, detail) => {
        notify("video-error", {pictureId, code, detail});
      },
      {
        loadOgvDecoder: config.loadOgvDecoder,
        ogvWasmURL: config.ogvWasmURL,
        ogvWorkerURL: config.ogvWorkerURL,
        assetLoader,
        onOgvLoaded: () => {
          ogvDecoderLoaded = true;
        },
        onVideoChunkRequest: (pictureId, offset, length, generation) => {
          notify("video-chunk-req", {pictureId, offset, length, generation});
        },
      },
    );
    const onUserGesture = () => {
      if (stopped || exited || pausedState) return;
      void audioUnlocker.tryUnlock();
      videoController?.onUserGesture();
    };
    const explicitScaling = config.scalingMode !== undefined && config.scalingMode !== null;
    disposeInput = attachInput(
      canvas,
      input => notify("input", {input}),
      onUserGesture,
      () => size,
      () => dialogs.isOpen(),
      () => pausedState || exited,
      {
        mapClientPointToLogical,
        createPointerMoveCoalescer,
        mergeConnectedGamepadsSources,
        getPointerOptions: () => {
          if (!explicitScaling && !viewportManager.isFullscreen()) return null;
          return {
            scalingMode: viewportManager.getScalingMode() === "stretch" ? "stretch" : "fit",
          };
        },
      },
    );
    virtualKeys = createVirtualKeyOverlay(
      canvas,
      input => notify("input", {input}),
      onUserGesture,
      config.virtualKeys ?? "auto",
    );

    const offscreen = canvas.transferControlToOffscreen();
    const transfer = [
      offscreen,
      ...(overlayFont ? [overlayFont] : []),
      ...(textHook ? [textHook] : []),
      audio.port,
      ...untransferredPorts,
    ];
    untransferredPorts = [];
    const initialGamepad = disposeInput?.captureInitialGamepad?.() || null;

    worker.postMessage(
      {
        type: "start",
        files,
        canvas: offscreen,
        shared,
        wasmURL: config.wasmURL || new URL("./wolf_bg.wasm", import.meta.url).href,
        wasmGlueURL: config.wasmGlueURL,
        assetCache: config.assetCache,
        assetCacheVersion: config.assetCacheVersion,
        hasLoadProgress: typeof config.onLoadProgress === "function",
        devicePixelRatio: readDevicePixelRatio(),
        maxDevicePixelRatio: config.maxDevicePixelRatio,
        identity: config.identity,
        restore: config.restore,
        textEncoding: config.textEncoding || "auto",
        executionMode: config.executionMode || "compat",
        renderer: config.renderer || "auto",
        width: size.width,
        height: size.height,
        overlayRoots,
        overlayFont,
        ...(textHook ? {textHook} : {}),
        syncClientURL: directSync.syncClientURL,
        syncGroups: directSync.syncGroups,
        canLoadFont:
          typeof config.loadFont === "function" ||
          (typeof config.fontURL === "string" && config.fontURL.length > 0),
        canLoadSoundfont:
          typeof config.loadSoundfont === "function" ||
          (typeof config.soundfontURL === "string" && config.soundfontURL.length > 0),
        sampleRate: audio.sampleRate,
        audioSab: audio.audioSab,
        audioPort: audio.port,
        sabTimeoutMs: config.sabTimeoutMs,
        sabWaitSliceMs: config.sabWaitSliceMs,
        debugHud: Boolean(config.debugHud),
        ...(initialGamepad ? {initialGamepad} : {}),
      },
      transfer,
    );

    await ready;
    readyState = true;
    const workerHudInitial = Boolean(config.debugHud);
    if (!stopped && !exitOnStart) {
      if (workerHudInitial && !hudUserToggledBeforeReady) {
        diagnosticsHud?.setVisible(true, {notify: false});
      } else if (Boolean(diagnosticsHud?.isVisible()) !== workerHudInitial) {
        notify("set-debug-hud", {visible: Boolean(diagnosticsHud?.isVisible())});
      }
    }
    if (exitOnStart) {
      exited = true;
      audio?.setActive(false);
    } else if (!stopped && !exited && !pausedState) {
      disposeInput?.syncGamepads?.();
    }

    return {
      frames: () => frames,
      status: () => ({...status}),
      size: () => ({...size}),
      backend: () => backend,
      fontLoaded: () => fontLoaded,
      fallbackFontLoaded: () => fallbackFontLoaded,
      soundfontLoaded: () => soundfontLoaded,
      ogvDecoderLoaded: () => ogvDecoderLoaded,
      export: () => command("export"),
      exportNativeSave: async (options = null) => {
        const payload = await command(
          "export-native-save",
          options != null && typeof options === "object" ? {options} : {},
        );
        const data = String(payload?.data || "");
        const binary = data ? atob(data) : "";
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i += 1) {
          bytes[i] = binary.charCodeAt(i);
        }
        return {
          bytes,
          data,
          byteLength: Number(payload?.byteLength ?? bytes.byteLength),
          midEventLossyWarning: Boolean(payload?.midEventLossyWarning),
          filename: String(payload?.filename || "SaveData01.sav"),
        };
      },
      acknowledge: revision => {
        const rev = String(revision);
        if (status.revision === rev) {
          status = {...status, changed: false};
        }
        notify("acknowledge", {revision: rev});
      },
      screenshot: (options = null) =>
        command("screenshot", options != null && typeof options === "object" ? {options} : {}),
      pause: () => {
        if (stopped) return Promise.resolve();
        desiredPaused = true;
        pausedState = true;
        disposeInput?.release();
        virtualKeys?.release();
        cursorController.setPaused(true);
        videoController?.setPausedAll(true);
        return enqueueLifecycle(async () => {
          if (stopped || !desiredPaused) return;
          audio.resetRing();
          await command("pause");
          if (stopped || !desiredPaused) return;
          await audio.pause();
        });
      },
      resume: () => {
        if (stopped || exited) return Promise.resolve();
        desiredPaused = false;
        return enqueueLifecycle(async () => {
          if (stopped || exited || desiredPaused) return;
          await command("resume");
          if (stopped || exited || desiredPaused) return;
          pausedState = false;
          await audioUnlocker.tryUnlock();
          if (stopped || exited || desiredPaused) return;
          videoController?.setPausedAll(false);
          cursorController.setPaused(false);
          disposeInput?.syncGamepads?.();
        });
      },
      volume: value => {
        audio.volume(value);
        notify("volume", {value: Math.max(0, Math.min(1, Number(value) || 0))});
      },
      onStuck: listener => {
        if (typeof listener !== "function") return () => {};
        stuckListeners.add(listener);
        return () => {
          stuckListeners.delete(listener);
        };
      },
      enterFullscreen: () => viewportManager.enterFullscreen(),
      exitFullscreen: () => viewportManager.exitFullscreen(),
      toggleFullscreen: () => viewportManager.toggleFullscreen(),
      isFullscreen: () => viewportManager.isFullscreen(),
      setDebugHudVisible: visible => {
        if (!stopped) diagnosticsHud?.setVisible(Boolean(visible));
      },
      isDebugHudVisible: () => Boolean(diagnosticsHud?.isVisible()),
      exportDiagnosticReport,
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}

globalThis.retromWolf = Object.freeze({abi, create});
