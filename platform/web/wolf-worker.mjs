// Retrom wolf-web dedicated Worker (`wolf-host-v1`).
// Top-level session lifecycle state machine (start / pause / resume / close / tick)
// and message router delegating I/O, audio streaming, assets, and host commands to pure-ESM helpers.

import {createSabContentIo} from "./worker/sab-content-io.mjs";
import {createAudioRingPump} from "./worker/audio-ring-pump.mjs";
import {createHostCommandDispatcher} from "./worker/host-command-dispatch.mjs";
import {createWorkerTelemetry} from "./worker/telemetry.mjs";
import {applyViewportLayout, createLazyAssetBridge, mountAndValidateGameFiles, negotiateRendererPreference, resolveBootViewport, resolveTargetFps} from "./worker/asset-bootstrap.mjs";
import {createAssetLoader} from "./host/asset-loader.mjs";

const DEFAULT_TARGET_FPS = 60;

let session = null;
let canvas = null;
let stopped = false;
let attachInFlight = false;
const deferredDuringAttach = [];
let paused = false;
let frames = 0;
let loopHandle = 0;
let loopUsesRaf = false;
let frameMs = 1000 / DEFAULT_TARGET_FPS;
let nextTickMs = 0;

const post = (message, transfer) =>
  transfer ? globalThis.postMessage(message, transfer) : globalThis.postMessage(message);

const hostDispatch = createHostCommandDispatcher({post});
const audioPump = createAudioRingPump({emitDiagnostic: hostDispatch.emitDiagnostic});
const sabIo = createSabContentIo({post});
const assetBridge = createLazyAssetBridge({post, emitDiagnostic: hostDispatch.emitDiagnostic});
const telemetry = createWorkerTelemetry({post, getSession: () => session, getAudioStats: () => audioPump.getRingStats()});

// Synchronous random-access byte reader called from `wolf_web::JsSabRangeReader`.
globalThis.wolfReadAt = (fileId, offset, out) => sabIo.readAt(fileId, offset, out);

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

async function loadWasmModule(message) {
  let moduleOrPath = message.wasmURL;
  if (typeof globalThis.fetch === "function" && typeof globalThis.WebAssembly?.compile === "function" && typeof message.wasmURL === "string" && message.wasmURL.length > 0) {
    const loader = createAssetLoader({
      assetCache: message.assetCache,
      assetCacheVersion: message.assetCacheVersion,
      onLoadProgress: message.hasLoadProgress ? ev => post({type: "load-progress", ...ev}) : null,
      onDiagnostic: d => hostDispatch.emitDiagnostic(d.code, d.detail, d.severity),
    });
    moduleOrPath = (
      await loader.compileWasm(message.wasmURL, {phase: "wasm", asset: "wolf_bg.wasm", errorPrefix: "WOLF_WASM"})
    ).module;
  }
  if (typeof globalThis.__wolfBundledWasmInit === "function") {
    await globalThis.__wolfBundledWasmInit({module_or_path: moduleOrPath});
    return {default: globalThis.__wolfBundledWasmInit, WolfWebSession: globalThis.__wolfBundledWolfWebSession};
  }
  const glueURL = message.wasmGlueURL || new URL("./pkg/wolf_web.js", import.meta.url).href;
  const wasmExports = await import(/* @vite-ignore */ glueURL);
  if (typeof wasmExports.default !== "function" || typeof wasmExports.WolfWebSession !== "function") {
    throw new Error("WOLF_WASM_BINDINGS_INVALID");
  }
  await wasmExports.default({module_or_path: moduleOrPath});
  return wasmExports;
}

function rejectDeferredDuringAttach(reason = "WOLF_STOPPED") {
  while (deferredDuringAttach.length > 0) {
    const pending = deferredDuringAttach.shift();
    if (pending?.id) post({type: "result", id: pending.id, error: reason});
  }
}

function disposeSession() {
  if (!session || attachInFlight) return;
  const active = session;
  session = null;
  try { active.close(); } catch {}
  try { active.free(); } catch {}
}

function fail(error) {
  if (stopped) {
    rejectDeferredDuringAttach();
    disposeSession();
    return;
  }
  stopped = true;
  telemetry.close();
  audioPump.setActive(false);
  clearLoop();
  sabIo.closeSyncReaders();
  assetBridge.rejectPendingFontWaiter(new Error("WOLF_STOPPED"));
  rejectDeferredDuringAttach();
  disposeSession();
  const panicText = typeof globalThis.__wolfLastPanic === "string" ? globalThis.__wolfLastPanic : "";
  const baseText = String(error?.stack || error);
  post({type: "failure", error: panicText && !baseText.includes(panicText) ? `${panicText}\n${baseText}` : baseText});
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
  telemetry.close();
  audioPump.setActive(false);
  clearLoop();
  sabIo.closeSyncReaders();
  post({type: "status", ...hostDispatch.readSaveStatus(session), frames});
  post({type: "exit"});
}

function postStatus() {
  post({
    type: "status",
    ...hostDispatch.readSaveStatus(session),
    frames,
    vmTimeMs: Math.round(frames * frameMs),
  });
}

function stepAndDispatch(now, {pumpAudio = false} = {}) {
  const startMs = performance.now();
  const nextFrames = Number(session.step_frame(now));
  frames = nextFrames > frames ? nextFrames : frames + 1;
  if (pumpAudio) {
    audioPump.pumpAudioRing(session, {stopped, paused});
  }
  hostDispatch.dispatchPostTick(session, Math.round(frames * frameMs));
  assetBridge.pollLazyRequests(session, stopped);
  const endMs = performance.now();
  telemetry.recordFrame(endMs, Math.max(0, endMs - startMs));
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
    stepAndDispatch(now, {pumpAudio: true});
    if (session.exit_requested()) {
      handleExitRequested();
      return;
    }
    postStatus();
  } catch (error) {
    fail(error);
    return;
  }
  scheduleNextTick(performance.now());
}

function closeStartPorts(message) {
  try { message?.audioPort?.close?.(); } catch {}
  for (const g of message?.syncGroups || []) { try { g?.port?.close?.(); } catch {} }
}
function closeStart(message) { closeSession(); closeStartPorts(message); }

async function start(message) {
  if (stopped) { closeStart(message); return; }
  sabIo.configure({shared: message.shared, sabTimeoutMs: message.sabTimeoutMs, sabWaitSliceMs: message.sabWaitSliceMs});
  canvas = message.canvas;

  const [wasmExports] = await Promise.all([loadWasmModule(message), sabIo.attachSyncReaders(message)]);
  if (stopped) { closeStart(message); return; }

  const restoreJson = message.restore ? JSON.stringify(message.restore) : null;
  session = new wasmExports.WolfWebSession(String(message.identity || "default"), Math.round(message.sampleRate || 48000), restoreJson);
  assetBridge.configureFromStart(session, message);

  const mountSummary = mountAndValidateGameFiles(session, message);

  await assetBridge.ensurePreBootFonts(session);
  if (stopped || !session) { closeStart(message); return; }

  const bootSummary = JSON.parse(session.boot_game(message.executionMode || "compat"));
  frameMs = 1000 / resolveTargetFps(session, DEFAULT_TARGET_FPS);
  const fontFaceCount = typeof session.font_face_count === "function" ? Number(session.font_face_count()) : -1;
  if (fontFaceCount === 0) {
    console.warn("[wolf-web] MISSING_FONT: no fonts loaded (neither bundled VFS fonts nor host fallback font); UI text will render blank.");
  }

  const {initialWidth, initialHeight} = resolveBootViewport(session, message);
  const requestedRenderer = await negotiateRendererPreference(message.renderer, hostDispatch.emitDiagnostic);
  if (stopped || !session) { closeStart(message); return; }

  let backend;
  attachInFlight = true;
  try {
    backend = await session.attach_canvas(canvas, initialWidth, initialHeight, requestedRenderer);
  } finally {
    attachInFlight = false;
  }
  if (stopped || !session) { closeStart(message); return; }
  hostDispatch.syncViewport(session);

  audioPump.attach({audioSab: message.audioSab, audioPort: message.audioPort, onWake: () => audioPump.pumpAudioRing(session, {stopped, paused})});
  if (message.initialGamepad) hostDispatch.applyInputEvent(session, message.initialGamepad, {stopped, paused});

  stepAndDispatch(performance.now());

  // Pre-fill the audio ring while AUDIO_CTRL_ACTIVE is still 0, then enable playback so
  // the AudioWorklet starts consuming immediately with zero startup underruns.
  const exitImmediate = session.exit_requested();
  if (!exitImmediate) {
    audioPump.pumpAudioRing(session, {allowInactive: true, stopped, paused});
    if (!stopped && !paused) audioPump.setActive(true);
  }

  const finalFontFaceCount = typeof session.font_face_count === "function" ? Number(session.font_face_count()) : 0;
  post({
    type: "started",
    backend,
    mountSummary,
    bootSummary,
    exitRequested: exitImmediate,
    fontLoaded: finalFontFaceCount > 0,
    fallbackFontLoaded: assetBridge.isFallbackFontLoaded(session),
    ...hostDispatch.readSaveStatus(session),
    frames,
    vmTimeMs: Math.round(frames * frameMs),
  });

  if (exitImmediate) { handleExitRequested(); }
  if (message.debugHud && !stopped) telemetry.setEnabled(true);
  while (deferredDuringAttach.length > 0) {
    await handleMessage(deferredDuringAttach.shift());
  }
  if (!stopped && !paused) {
    nextTickMs = performance.now() + frameMs;
    scheduleNextTick(performance.now());
  }
}

function resumeSession() {
  if (stopped || !paused) return;
  paused = false;
  audioPump.resetErrorBackoff();
  session?.set_paused(false);
  audioPump.syncAudioResetGen();
  if (session) {
    try {
      stepAndDispatch(performance.now());
      if (session.exit_requested()) {
        handleExitRequested();
        return;
      }
      postStatus();
    } catch (error) {
      fail(error);
      return;
    }
  }
  audioPump.pumpAudioRing(session, {allowInactive: true, stopped, paused});
  if (!stopped && !paused) {
    audioPump.setActive(true);
  }
  nextTickMs = performance.now() + frameMs;
  scheduleNextTick(performance.now());
}

function closeSession() {
  stopped = true;
  telemetry.close();
  clearLoop();
  sabIo.closeSyncReaders();
  assetBridge.rejectPendingFontWaiter(new Error("WOLF_STOPPED"));
  audioPump.close();
  rejectDeferredDuringAttach();
  disposeSession();
}

async function handleMessage(message) {
  if (!message) return;
  if (attachInFlight && message.type !== "close") {
    if (message.type === "start") { closeStartPorts(message); if (message.id) post({type: "result", id: message.id, error: "WOLF_START_IN_FLIGHT"}); return; }
    deferredDuringAttach.push(message);
    return;
  }
  try {
    if (message.type === "start") {
      try { await start(message); } catch (error) { closeStartPorts(message); throw error; }
      return;
    }
    let value;
    switch (message.type) {
      case "input":
        hostDispatch.applyInputEvent(session, message.input, {stopped, paused});
        break;
      case "pause":
        if (stopped) break;
        paused = true;
        nextTickMs = 0;
        clearLoop();
        audioPump.setActive(false);
        audioPump.syncAudioResetGen();
        session?.set_paused(true);
        hostDispatch.dispatchHapticCommands(session);
        break;
      case "resume":
        resumeSession();
        break;
      case "volume":
        if (!stopped && session && Number.isFinite(message.value)) {
          session.set_volume(Math.max(0, Math.min(1, message.value)));
        }
        break;
      case "export":
        if (!session) throw new Error("WOLF_STOPPED");
        value = JSON.parse(session.export_save_json());
        break;
      case "export-native-save":
        value = hostDispatch.exportNativeSave(session, message.options);
        break;
      case "acknowledge":
        if (!stopped && session) {
          session.acknowledge_save(String(message.revision));
          postStatus();
        }
        break;
      case "screenshot":
        value = await hostDispatch.captureScreenshot(session, message.options);
        break;
      case "font": assetBridge.handleFontPayload(session, message, stopped); break;
      case "font-error": assetBridge.handleFontError(message); break;
      case "soundfont": assetBridge.handleSoundfontPayload(session, message, stopped); break;
      case "soundfont-error": assetBridge.handleSoundfontError(message); break;
      case "text-input-answer": hostDispatch.submitTextInput(session, message.dialogId, message.text); break;
      case "video-frame": hostDispatch.handleVideoFrame(session, message, stopped); break;
      case "video-error": hostDispatch.handleVideoError(session, message, stopped); break;
      case "viewport-layout": if (!stopped) applyViewportLayout(session, message); break;
      case "video-chunk-req": hostDispatch.handleVideoChunkRequest(session, message, stopped); break;
      case "set-debug-hud": telemetry.setEnabled(Boolean(message.visible)); break;
      case "export-diagnostic-report":
        if (!session) throw new Error("WOLF_STOPPED");
        value = telemetry.buildSnapshot(session);
        break;
      case "close": closeSession(); break;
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
}

globalThis.onmessage = event => handleMessage(event.data);
