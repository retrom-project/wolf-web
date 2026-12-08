// Retrom wolf-web dedicated Worker (`wolf-host-v1`).
// Bridges synchronous SharedArrayBuffer Content I/O reads, 60 Hz frame pacing,
// input queues, AudioWorklet PCM streaming, and GAME_SAVE snapshot export/ack.

const FRAME_MS = 1000 / 60;
const SAB_STATE_IDLE = 0;
const SAB_STATE_REQUEST = 1;
const SAB_STATE_READY = 2;
const SAB_STATE_ERROR = -1;
const SAB_STATE_ABORT = -2;

let session = null;
let canvas = null;
let sabState = null;
let sabData = null;
let audioPort = null;
let stopped = false;
let paused = false;
let frames = 0;
let lastWidth = 0;
let lastHeight = 0;
let lastCursorVisible = true;
let loopHandle = 0;
let loopUsesRaf = false;
let nextTickMs = 0;
let syncReaders = [];
const syncByFile = new Map();
let canLoadSoundfont = false;
let soundfontLoadState = "idle"; // "idle" | "requested" | "loaded" | "failed"

const post = message => globalThis.postMessage(message);

function closeSyncReaders() {
  for (const reader of syncReaders) {
    try {
      reader.close();
    } catch {}
  }
  syncReaders = [];
  syncByFile.clear();
}

function clearLoop() {
  if (!loopHandle) return;
  if (loopUsesRaf && typeof globalThis.cancelAnimationFrame === "function") {
    globalThis.cancelAnimationFrame(loopHandle);
  } else {
    clearTimeout(loopHandle);
  }
  loopHandle = 0;
  loopUsesRaf = false;
}

/**
 * Synchronous random-access byte reader called from `wolf_web::JsSabRangeReader`.
 * Uses Retrom direct sync-group readers when available, otherwise performs chunked
 * SharedArrayBuffer + Atomics.wait handshakes with the main thread.
 */
globalThis.wolfReadAt = (fileId, offset, out) => {
  const direct = syncByFile.get(fileId);
  if (direct) {
    return direct.reader.readInto(direct.fileId, offset, out);
  }
  if (!sabState || !sabData) {
    throw new Error("WOLF_SAB_UNINITIALIZED");
  }
  for (let copied = 0; copied < out.length;) {
    if (Atomics.load(sabState, 0) === SAB_STATE_ABORT) {
      throw new Error("WOLF_READ_ABORTED");
    }
    const length = Math.min(out.length - copied, sabData.length);
    Atomics.store(sabState, 1, 0);
    Atomics.store(sabState, 0, SAB_STATE_REQUEST);
    post({type: "read", file: fileId, offset: offset + copied, length});
    while (Atomics.load(sabState, 0) === SAB_STATE_REQUEST) {
      Atomics.wait(sabState, 0, SAB_STATE_REQUEST);
    }
    const status = Atomics.load(sabState, 0);
    const received = Atomics.load(sabState, 1);
    if (status === SAB_STATE_ABORT) {
      throw new Error("WOLF_READ_ABORTED");
    }
    if (status !== SAB_STATE_READY || received < 0 || received > length) {
      throw new Error("WOLF_READ_FAILED");
    }
    if (received === 0) {
      Atomics.store(sabState, 0, SAB_STATE_IDLE);
      return copied;
    }
    out.set(sabData.subarray(0, received), copied);
    copied += received;
    Atomics.store(sabState, 0, SAB_STATE_IDLE);
    if (received < length) {
      return copied;
    }
  }
  return out.length;
};

async function attachSyncReaders(message) {
  if (!message.syncClientURL || !Array.isArray(message.syncGroups) || !message.syncGroups.length) {
    return;
  }
  const {createSyncGroupContentReader} = await import(/* @vite-ignore */ message.syncClientURL);
  const indexByPath = new Map(message.files.map((file, index) => [file.path, index]));
  for (const group of message.syncGroups) {
    const reader = createSyncGroupContentReader({
      files: group.files.map(({fileId, objectKey, sizeBytes}) => ({fileId, objectKey, sizeBytes})),
      port: group.port,
      buffer: group.buffer,
      sessionId: group.sessionId,
      channelId: group.channelId,
      epoch: group.epoch,
      l1BudgetBytes: group.l1BudgetBytes,
    });
    syncReaders.push(reader);
    for (const entry of group.files) {
      const index = indexByPath.get(entry.path);
      if (index !== undefined) {
        syncByFile.set(index, {reader, fileId: entry.fileId});
      }
    }
  }
}

async function loadWasmModule(message) {
  if (typeof globalThis.__wolfBundledWasmInit === "function") {
    await globalThis.__wolfBundledWasmInit({module_or_path: message.wasmURL});
    return {
      default: globalThis.__wolfBundledWasmInit,
      WolfWebSession: globalThis.__wolfBundledWolfWebSession,
    };
  }
  const glueURL = message.wasmGlueURL || new URL("./pkg/wolf_web.js", import.meta.url).href;
  const wasmExports = await import(/* @vite-ignore */ glueURL);
  const initFn = wasmExports.default;
  if (typeof initFn !== "function" || typeof wasmExports.WolfWebSession !== "function") {
    throw new Error("WOLF_WASM_BINDINGS_INVALID");
  }
  await initFn({module_or_path: message.wasmURL});
  return wasmExports;
}

function readSaveStatus() {
  if (!session) {
    return {progress: false, revision: "0", changed: false};
  }
  return JSON.parse(session.save_status_json());
}

function syncViewport() {
  if (!session) return;
  const width = session.viewport_width();
  const height = session.viewport_height();
  if (width > 0 && height > 0 && (width !== lastWidth || height !== lastHeight)) {
    lastWidth = width;
    lastHeight = height;
    post({type: "size", width, height});
  }
}

function syncCursorVisibility() {
  if (!session || typeof session.cursor_visible !== "function") return;
  const visible = Boolean(session.cursor_visible());
  if (visible !== lastCursorVisible) {
    lastCursorVisible = visible;
    post({type: "cursor", visible});
  }
}

function pollPendingDialogs() {
  if (!session) return;
  const pendingJson = session.poll_text_input_json();
  if (pendingJson) {
    post({type: "text-input", dialog: JSON.parse(pendingJson)});
  }
}

function maybeLazyLoadSoundfont() {
  if (
    stopped ||
    !session ||
    !canLoadSoundfont ||
    soundfontLoadState !== "idle" ||
    !session.needs_soundfont()
  ) {
    return;
  }
  soundfontLoadState = "requested";
  post({type: "need-soundfont"});
}

function fail(error) {
  if (stopped) return;
  stopped = true;
  clearLoop();
  closeSyncReaders();
  try {
    session?.close();
    session?.free();
  } catch {}
  session = null;
  post({type: "failure", error: String(error?.stack || error)});
}

function scheduleNextTick(now) {
  if (stopped || paused) return;
  clearLoop();
  if (typeof globalThis.requestAnimationFrame === "function") {
    loopUsesRaf = true;
    loopHandle = globalThis.requestAnimationFrame(ts => {
      loopHandle = 0;
      tick(ts);
    });
  } else {
    const delay = Math.max(0, nextTickMs - now);
    loopUsesRaf = false;
    loopHandle = setTimeout(() => {
      loopHandle = 0;
      tick(performance.now());
    }, delay);
  }
}

function handleExitRequested() {
  if (stopped) return;
  stopped = true;
  clearLoop();
  closeSyncReaders();
  post({type: "status", ...readSaveStatus(), frames});
  post({type: "exit"});
}

function tick(now) {
  if (stopped || paused || !session) return;
  if (!nextTickMs || now - nextTickMs > FRAME_MS * 4) {
    nextTickMs = now + FRAME_MS;
  } else if (now < nextTickMs - 1) {
    scheduleNextTick(now);
    return;
  } else {
    nextTickMs += FRAME_MS;
  }

  try {
    const nextFrames = Number(session.step_frame(now));
    frames = nextFrames > frames ? nextFrames : frames + 1;
    syncViewport();
    syncCursorVisibility();
    pollPendingDialogs();
    maybeLazyLoadSoundfont();
    if (session.exit_requested()) {
      handleExitRequested();
      return;
    }
    post({type: "status", ...readSaveStatus(), frames});
  } catch (error) {
    fail(error);
    return;
  }

  scheduleNextTick(performance.now());
}

function applyInputEvent(input) {
  if (!session || stopped || !input) return;
  switch (input.kind) {
    case "key":
      session.set_key(input.code, Boolean(input.down));
      break;
    case "pointer":
      session.set_pointer(
        input.x,
        input.y,
        input.buttons | 0,
        input.wheel | 0,
        Boolean(input.inside),
      );
      break;
    case "gamepad":
      session.set_gamepad(
        Boolean(input.connected),
        input.dpad | 0,
        input.buttons >>> 0,
      );
      break;
    case "release":
      session.release_input();
      break;
    default:
      break;
  }
}

async function captureScreenshot() {
  if (!session) throw new Error("WOLF_SCREENSHOT_UNAVAILABLE");
  // Always encode deterministically from the engine's last rendered scene in Rust.
  // Async `OffscreenCanvas.convertToBlob()` on WebGL2/WebGPU surfaces with
  // `preserveDrawingBuffer: false` reads cleared/black backbuffers between RAF frames.
  const pngBytes = session.screenshot_png();
  return new Blob([pngBytes], {type: "image/png"});
}

async function start(message) {
  sabState = new Int32Array(message.shared, 0, 4);
  sabData = new Uint8Array(message.shared, 16);
  canvas = message.canvas;

  const [wasmExports] = await Promise.all([
    loadWasmModule(message),
    attachSyncReaders(message),
  ]);

  const restoreJson = message.restore ? JSON.stringify(message.restore) : null;
  session = new wasmExports.WolfWebSession(
    String(message.identity || "default"),
    Math.round(message.sampleRate || 48000),
    restoreJson,
  );

  // Register generic fallback font without pinning slot 0 so bundled Game.dat fonts take precedence.
  if (message.font && message.font.byteLength > 0) {
    session.register_font(new Uint8Array(message.font), undefined);
    message.font = null;
  }
  canLoadSoundfont = Boolean(message.canLoadSoundfont);
  soundfontLoadState = "idle";
  if (message.soundfont && message.soundfont.byteLength > 0) {
    session.load_soundfont(new Uint8Array(message.soundfont));
    message.soundfont = null;
    soundfontLoadState = "loaded";
  }

  const manifestEntries = Array.isArray(message.files)
    ? message.files.map(file => ({path: file.path, sizeBytes: file.sizeBytes}))
    : [];
  const overlayRootsJson = Array.isArray(message.overlayRoots)
    ? JSON.stringify(message.overlayRoots)
    : null;
  const mountSummaryJson = session.mount_sab_files(
    JSON.stringify(manifestEntries),
    overlayRootsJson,
  );

  // Pin explicit Retrom patch overlay font to slot 0 so it always wins over Game.dat's base font.
  if (message.overlayFont && message.overlayFont.byteLength > 0) {
    session.register_font(new Uint8Array(message.overlayFont), 0);
    message.overlayFont = null;
  }

  let bootSummary = null;
  if (session.has_game_dat()) {
    bootSummary = JSON.parse(session.boot_game(message.executionMode || "compat"));
  }

  const initialWidth =
    (typeof session.backing_width === "function" ? session.backing_width() : 0) ||
    session.viewport_width() ||
    message.width ||
    640;
  const initialHeight =
    (typeof session.backing_height === "function" ? session.backing_height() : 0) ||
    session.viewport_height() ||
    message.height ||
    480;
  const backend = await session.attach_canvas(
    canvas,
    initialWidth,
    initialHeight,
    message.renderer || "auto",
  );
  syncViewport();

  if (message.audioPort) {
    audioPort = message.audioPort;
    audioPort.onmessage = event => {
      if (stopped || !session) return;
      const requestedFrames = Number(event.data);
      if (!Number.isInteger(requestedFrames) || requestedFrames <= 0 || requestedFrames > 16384) {
        return;
      }
      try {
        const chunk = new Float32Array(requestedFrames * 2);
        session.render_audio(chunk);
        audioPort.postMessage(chunk, [chunk.buffer]);
      } catch (error) {
        fail(error);
      }
    };
  }

  const firstFrames = Number(session.step_frame(performance.now()));
  frames = firstFrames > frames ? firstFrames : frames + 1;
  syncViewport();
  syncCursorVisibility();
  pollPendingDialogs();
  maybeLazyLoadSoundfont();

  post({
    type: "started",
    backend,
    mountSummary: JSON.parse(mountSummaryJson),
    bootSummary,
    ...readSaveStatus(),
    frames,
  });

  if (session.exit_requested()) {
    handleExitRequested();
    return;
  }

  if (!stopped && !paused) {
    nextTickMs = performance.now() + FRAME_MS;
    scheduleNextTick(performance.now());
  }
}

globalThis.onmessage = async event => {
  const message = event.data;
  if (!message) return;
  try {
    if (message.type === "start") {
      await start(message);
      return;
    }
    let value;
    switch (message.type) {
      case "input":
        applyInputEvent(message.input);
        break;
      case "pause":
        paused = true;
        nextTickMs = 0;
        clearLoop();
        session?.set_paused(true);
        break;
      case "resume":
        if (!stopped && paused) {
          paused = false;
          session?.set_paused(false);
          nextTickMs = 0;
          tick(performance.now());
        }
        break;
      case "volume":
        if (session && Number.isFinite(message.value)) {
          session.set_volume(Math.max(0, Math.min(1, message.value)));
        }
        break;
      case "export": {
        if (!session) throw new Error("WOLF_STOPPED");
        value = JSON.parse(session.export_save_json());
        break;
      }
      case "acknowledge":
        if (session) {
          session.acknowledge_save(String(message.revision));
          post({type: "status", ...readSaveStatus(), frames});
        }
        break;
      case "screenshot":
        value = await captureScreenshot();
        break;
      case "soundfont":
        if (session && !stopped && message.buffer && message.buffer.byteLength > 0) {
          try {
            session.load_soundfont(new Uint8Array(message.buffer));
            soundfontLoadState = "loaded";
            post({type: "soundfont-loaded"});
          } catch {
            soundfontLoadState = "failed";
          } finally {
            message.buffer = null;
          }
        }
        break;
      case "text-input-answer":
        session?.submit_text_input(
          message.dialogId >>> 0,
          typeof message.text === "string" ? message.text : null,
        );
        break;
      case "close":
        stopped = true;
        clearLoop();
        closeSyncReaders();
        if (audioPort) {
          try {
            audioPort.close();
          } catch {}
          audioPort = null;
        }
        if (session) {
          session.close();
          session.free();
          session = null;
        }
        break;
      default:
        throw new Error(`WOLF_COMMAND_INVALID: ${message.type}`);
    }
    if (message.id) {
      post({type: "result", id: message.id, value});
    }
  } catch (error) {
    if (message.id) {
      post({type: "result", id: message.id, error: String(error?.message || error)});
    } else {
      fail(error);
    }
  }
};
