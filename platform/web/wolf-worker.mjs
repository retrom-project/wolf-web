// Retrom wolf-web dedicated Worker (`wolf-host-v1`).
// Bridges synchronous SharedArrayBuffer Content I/O reads, 60 Hz frame pacing,
// input queues, AudioWorklet PCM streaming, and GAME_SAVE snapshot export/ack.

const DEFAULT_TARGET_FPS = 60;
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
let frameMs = 1000 / DEFAULT_TARGET_FPS;
let nextTickMs = 0;
let syncReaders = [];
const syncByFile = new Map();
let canLoadFont = false;
let fontLoadState = "idle"; // "idle" | "requested" | "loaded" | "failed"
let pendingFontWaiter = null;
let canLoadSoundfont = false;
let soundfontLoadState = "idle"; // "idle" | "requested" | "loaded" | "failed"

const post = (message, transfer) =>
  transfer ? globalThis.postMessage(message, transfer) : globalThis.postMessage(message);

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

function dispatchStuckReports() {
  if (!session || typeof session.take_stuck_reports_json !== "function") return;
  const raw = session.take_stuck_reports_json();
  if (!raw) return;
  try {
    const reports = JSON.parse(raw);
    if (Array.isArray(reports) && reports.length > 0) {
      post({type: "stuck", reports});
    }
  } catch {}
}

function dispatchVideoCommands() {
  if (!session || typeof session.take_video_commands_json !== "function") return;
  const raw = session.take_video_commands_json();
  if (!raw) return;
  let commands;
  try {
    commands = JSON.parse(raw);
  } catch {
    return;
  }
  if (!Array.isArray(commands)) return;
  for (const cmd of commands) {
    if (!cmd || typeof cmd !== "object") continue;
    if (cmd.Open) {
      const {picture_id, path, looping} = cmd.Open;
      try {
        const bytes = session.read_vfs_file(String(path));
        const buffer =
          bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
            ? bytes.buffer
            : bytes.slice().buffer;
        post(
          {
            type: "video-open",
            pictureId: picture_id | 0,
            path: String(path),
            looping: Boolean(looping),
            vmTimeMs: Math.round(frames * frameMs),
            buffer,
          },
          [buffer],
        );
      } catch (error) {
        session.report_video_error?.(
          picture_id | 0,
          "VIDEO_READ_FAILED",
          String(error?.message || error),
        );
      }
    } else if (cmd.Close) {
      post({type: "video-close", pictureId: cmd.Close.picture_id | 0});
    } else if (cmd.SetPaused) {
      post({
        type: "video-pause",
        pictureId: cmd.SetPaused.picture_id | 0,
        paused: Boolean(cmd.SetPaused.paused),
      });
    } else if (cmd.SetSpeed) {
      post({
        type: "video-speed",
        pictureId: cmd.SetSpeed.picture_id | 0,
        speedPct: Number(cmd.SetSpeed.speed_pct) | 0,
      });
    } else if (cmd.SeekMs) {
      post({
        type: "video-seek-ms",
        pictureId: cmd.SeekMs.picture_id | 0,
        timeMs: Math.max(0, Number(cmd.SeekMs.time_ms) || 0),
      });
    } else if (cmd.SetVolume) {
      post({
        type: "video-volume",
        pictureId: cmd.SetVolume.picture_id | 0,
        volumePct: Number(cmd.SetVolume.volume_pct) | 0,
      });
    }
  }
}

function rejectPendingFontWaiter(error) {
  if (!pendingFontWaiter) return;
  const waiter = pendingFontWaiter;
  pendingFontWaiter = null;
  waiter.reject(error);
}

function requestFallbackFontSync() {
  fontLoadState = "requested";
  return new Promise((resolve, reject) => {
    pendingFontWaiter = {resolve, reject};
    post({type: "need-font"});
  });
}

function maybeLazyLoadFont() {
  if (
    stopped ||
    !session ||
    !canLoadFont ||
    fontLoadState !== "idle" ||
    typeof session.needs_fallback_font !== "function" ||
    !session.needs_fallback_font()
  ) {
    return;
  }
  fontLoadState = "requested";
  post({type: "need-font"});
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
  rejectPendingFontWaiter(new Error("WOLF_STOPPED"));
  try {
    session?.close();
    session?.free();
  } catch {}
  session = null;
  const panicText =
    typeof globalThis.__wolfLastPanic === "string" && globalThis.__wolfLastPanic.length > 0
      ? globalThis.__wolfLastPanic
      : "";
  const baseText = String(error?.stack || error);
  const fullError =
    panicText && !baseText.includes(panicText) ? `${panicText}\n${baseText}` : baseText;
  post({type: "failure", error: fullError});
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
  if (!nextTickMs || now - nextTickMs > frameMs * 4) {
    nextTickMs = now + frameMs;
  } else if (now < nextTickMs - 1) {
    scheduleNextTick(now);
    return;
  } else {
    nextTickMs += frameMs;
  }

  try {
    const nextFrames = Number(session.step_frame(now));
    frames = nextFrames > frames ? nextFrames : frames + 1;
    syncViewport();
    syncCursorVisibility();
    pollPendingDialogs();
    dispatchVideoCommands();
    dispatchStuckReports();
    maybeLazyLoadFont();
    maybeLazyLoadSoundfont();
    if (session.exit_requested()) {
      handleExitRequested();
      return;
    }
    post({type: "status", ...readSaveStatus(), frames, vmTimeMs: Math.round(frames * frameMs)});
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
    case "touches":
      if (typeof session.set_touches === "function") {
        const flat =
          input.packed instanceof Float32Array
            ? input.packed
            : new Float32Array(Array.isArray(input.packed) ? input.packed : []);
        session.set_touches(flat);
      }
      break;
    case "gamepad": {
      let buttons = input.buttons >>> 0;
      if (typeof input.povDpad === "number") {
        buttons = ((buttons & ~(0x0f << 20)) | ((input.povDpad & 0x0f) << 20)) >>> 0;
      }
      if (typeof input.lstickDpad === "number") {
        buttons = ((buttons & ~(0x0f << 24)) | ((input.lstickDpad & 0x0f) << 24)) >>> 0;
      }
      session.set_gamepad(Boolean(input.connected), input.dpad | 0, buttons);
      if (typeof session.set_gamepad_sticks === "function") {
        session.set_gamepad_sticks(
          input.connected ? input.lx | 0 : 0,
          input.connected ? input.ly | 0 : 0,
          input.connected ? input.rx | 0 : 0,
          input.connected ? input.ry | 0 : 0,
        );
      }
      break;
    }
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

async function probeWebGpuHealth() {
  if (typeof navigator === "undefined" || !navigator.gpu) {
    return {ok: false, reason: "navigator.gpu unavailable"};
  }
  let device = null;
  try {
    const adapter = await navigator.gpu.requestAdapter({powerPreference: "high-performance"});
    if (!adapter) {
      return {ok: false, reason: "no WebGPU adapter"};
    }
    device = await adapter.requestDevice();
    let lostInfo = null;
    const lostPromise = device.lost.then(info => {
      lostInfo = info;
      return {lost: true, info};
    });
    const probeCanvas = new OffscreenCanvas(1, 1);
    const ctx = probeCanvas.getContext("webgpu");
    if (!ctx) {
      return {ok: false, reason: "OffscreenCanvas webgpu context returned null"};
    }
    const format = navigator.gpu.getPreferredCanvasFormat();
    ctx.configure({device, format});
    const tex = ctx.getCurrentTexture();
    const buf1 = device.createBuffer({
      size: 96,
      usage: GPUBufferUsage.UNIFORM,
      mappedAtCreation: true,
    });
    buf1.unmap();
    const enc = device.createCommandEncoder();
    const pass = enc.beginRenderPass({
      colorAttachments: [
        {
          view: tex.createView(),
          loadOp: "clear",
          storeOp: "store",
          clearValue: {r: 0, g: 0, b: 0, a: 1},
        },
      ],
    });
    pass.end();
    device.queue.submit([enc.finish()]);
    const workDone = device.queue.onSubmittedWorkDone().then(() => ({lost: false}));
    const timeout = new Promise((_, reject) =>
      setTimeout(() => reject(new Error("WebGPU probe timed out")), 2000),
    );
    const race = await Promise.race([workDone, lostPromise, timeout]);
    if (race?.lost || lostInfo) {
      const info = race?.info || lostInfo;
      return {
        ok: false,
        reason: `WebGPU device lost during probe (${info?.reason || "unknown"}: ${info?.message || ""})`,
      };
    }
    // Verify a post-submit mappedAtCreation buffer succeeds (catches headless Dawn/SwiftShader
    // drivers that asynchronously destroy the GPUDevice right after the first submit and then
    // throw RangeError inside wgpu's createBuffer unwrap).
    const buf2 = device.createBuffer({
      size: 96,
      usage: GPUBufferUsage.UNIFORM,
      mappedAtCreation: true,
    });
    buf2.unmap();
    buf1.destroy();
    buf2.destroy();
    if (lostInfo) {
      return {
        ok: false,
        reason: `WebGPU device lost after probe (${lostInfo.reason || "unknown"}: ${lostInfo.message || ""})`,
      };
    }
    return {ok: true, reason: null};
  } catch (error) {
    return {ok: false, reason: String(error?.message || error)};
  } finally {
    try {
      device?.destroy();
    } catch {}
  }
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

  // Optional legacy pre-loaded fallback font (for direct worker callers); normal host sessions
  // leave `message.font` unset and load `font.ttf` lazily on demand via `need-font`.
  canLoadFont = Boolean(message.canLoadFont);
  fontLoadState = "idle";
  pendingFontWaiter = null;
  if (message.font !== null && message.font !== undefined) {
    if (message.font.byteLength === 0) {
      throw new Error("WOLF_FONT_EMPTY");
    }
    session.register_font(new Uint8Array(message.font), undefined);
    message.font = null;
    fontLoadState = "loaded";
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

  if (!session.has_game_dat()) {
    if (
      typeof session.has_legacy_alpha_layout === "function" &&
      session.has_legacy_alpha_layout()
    ) {
      throw new Error(
        "WOLF_UNSUPPORTED_LEGACY_FORMAT: unsupported legacy WOLF RPG Editor alpha/pre-2.0 format (root Game.dat / BasicData/SysDataBaseBasic.dat; wolf-web supports WOLF 2.00-3.x)",
      );
    }
    throw new Error("WOLF_GAME_DATA_NOT_FOUND: BasicData/Game.dat not found in mounted files");
  }

  // Autoload game-bundled VFS fonts first so games with their own fonts (or an overlayFont)
  // boot immediately with 0 bytes downloaded for the 17.7 MB fallback `font.ttf`.
  if (typeof session.autoload_vfs_fonts === "function") {
    session.autoload_vfs_fonts();
  }
  const preBootFontFaces =
    typeof session.font_face_count === "function" ? Number(session.font_face_count()) : -1;
  if (preBootFontFaces === 0 && canLoadFont && fontLoadState === "idle") {
    await requestFallbackFontSync();
    if (stopped || !session) return;
  }

  const bootSummary = JSON.parse(session.boot_game(message.executionMode || "compat"));
  const rawTargetFps =
    typeof session.target_fps === "function" ? Number(session.target_fps()) : DEFAULT_TARGET_FPS;
  const targetFps =
    Number.isFinite(rawTargetFps) && rawTargetFps >= 15 && rawTargetFps <= 60
      ? rawTargetFps
      : DEFAULT_TARGET_FPS;
  frameMs = 1000 / targetFps;
  const fontFaceCount =
    typeof session.font_face_count === "function" ? Number(session.font_face_count()) : -1;
  if (fontFaceCount === 0) {
    console.warn(
      "[wolf-web] MISSING_FONT: no fonts loaded (neither bundled VFS fonts nor host fallback font); UI text will render blank.",
    );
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
  let requestedRenderer = String(message.renderer || "auto").trim().toLowerCase() || "auto";
  if (requestedRenderer === "auto" || requestedRenderer === "webgpu") {
    const gpuProbe = await probeWebGpuHealth();
    if (!gpuProbe.ok) {
      requestedRenderer = "webgl2";
    }
  }
  const backend = await session.attach_canvas(
    canvas,
    initialWidth,
    initialHeight,
    requestedRenderer,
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
  dispatchVideoCommands();
  maybeLazyLoadFont();
  maybeLazyLoadSoundfont();

  const finalFontFaceCount =
    typeof session.font_face_count === "function" ? Number(session.font_face_count()) : 0;
  const fallbackRegistered =
    typeof session.is_fallback_font_registered === "function"
      ? Boolean(session.is_fallback_font_registered())
      : fontLoadState === "loaded";
  post({
    type: "started",
    backend,
    mountSummary: JSON.parse(mountSummaryJson),
    bootSummary,
    fontLoaded: finalFontFaceCount > 0,
    fallbackFontLoaded: fallbackRegistered,
    ...readSaveStatus(),
    frames,
    vmTimeMs: Math.round(frames * frameMs),
  });

  if (session.exit_requested()) {
    handleExitRequested();
    return;
  }

  if (!stopped && !paused) {
    nextTickMs = performance.now() + frameMs;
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
          post({type: "status", ...readSaveStatus(), frames, vmTimeMs: Math.round(frames * frameMs)});
        }
        break;
      case "screenshot":
        value = await captureScreenshot();
        break;
      case "font":
        if (session && !stopped && message.buffer && message.buffer.byteLength > 0) {
          try {
            session.register_font(new Uint8Array(message.buffer), undefined);
            fontLoadState = "loaded";
            post({type: "font-loaded"});
            const waiter = pendingFontWaiter;
            pendingFontWaiter = null;
            waiter?.resolve();
          } catch (error) {
            fontLoadState = "failed";
            const waiter = pendingFontWaiter;
            pendingFontWaiter = null;
            if (waiter) {
              waiter.reject(error);
            }
          } finally {
            message.buffer = null;
          }
        } else {
          fontLoadState = "failed";
          rejectPendingFontWaiter(new Error("WOLF_FONT_EMPTY"));
        }
        break;
      case "font-error":
        fontLoadState = "failed";
        rejectPendingFontWaiter(new Error(String(message.error || "WOLF_FONT_LOAD_FAILED")));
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
      case "video-frame":
        if (
          session &&
          !stopped &&
          typeof session.upload_video_frame === "function" &&
          message.buffer &&
          message.buffer.byteLength > 0
        ) {
          try {
            session.upload_video_frame(
              message.pictureId | 0,
              message.width >>> 0,
              message.height >>> 0,
              new Uint8Array(message.buffer),
            );
          } catch {
            // Ignore transient frame upload errors (e.g. picture closed concurrently).
          } finally {
            message.buffer = null;
          }
        }
        break;
      case "video-error":
        if (session && !stopped && typeof session.report_video_error === "function") {
          session.report_video_error(
            message.pictureId | 0,
            String(message.code || "UNSUPPORTED_VIDEO_CODEC"),
            String(message.detail || "browser failed to decode video"),
          );
        }
        break;
      case "close":
        stopped = true;
        clearLoop();
        closeSyncReaders();
        rejectPendingFontWaiter(new Error("WOLF_STOPPED"));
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
