// Retrom browser host entry module for wolf-web (`wolf-host-v1` ABI).
// All game bytes arrive on demand through Retrom's bounded Content I/O reader.

import {createDialogController} from "./dialogs.mjs";

export const abi = "wolf-host-v1";

const SAB_HEADER_BYTES = 16;
const SAB_PAYLOAD_BYTES = 4 * 1024 * 1024;
const SAB_STATE_REQUEST = 1;
const SAB_STATE_READY = 2;
const SAB_STATE_ERROR = -1;
const SAB_STATE_ABORT = -2;
const SYNC_GROUP_MAX_FILES = 128;
const SYNC_MAX_GROUPS = 4;
const FONT_CHUNK_BYTES = 1024 * 1024;
const GAMEPAD_AXIS_DEADZONE = 0.35;

// DOM KeyboardEvent.code -> WOLF RPG Editor / DirectInput scan codes (0..=255).
const DIK_MAP = Object.freeze({
  Escape: 0x01,
  Digit1: 0x02,
  Digit2: 0x03,
  Digit3: 0x04,
  Digit4: 0x05,
  Digit5: 0x06,
  Digit6: 0x07,
  Digit7: 0x08,
  Digit8: 0x09,
  Digit9: 0x0A,
  Digit0: 0x0B,
  Minus: 0x0C,
  Equal: 0x0D,
  Backspace: 0x0E,
  Tab: 0x0F,
  KeyQ: 0x10,
  KeyW: 0x11,
  KeyE: 0x12,
  KeyR: 0x13,
  KeyT: 0x14,
  KeyY: 0x15,
  KeyU: 0x16,
  KeyI: 0x17,
  KeyO: 0x18,
  KeyP: 0x19,
  BracketLeft: 0x1A,
  BracketRight: 0x1B,
  Enter: 0x1C,
  ControlLeft: 0x1D,
  KeyA: 0x1E,
  KeyS: 0x1F,
  KeyD: 0x20,
  KeyF: 0x21,
  KeyG: 0x22,
  KeyH: 0x23,
  KeyJ: 0x24,
  KeyK: 0x25,
  KeyL: 0x26,
  Semicolon: 0x27,
  Quote: 0x28,
  Backquote: 0x29,
  ShiftLeft: 0x2A,
  Backslash: 0x2B,
  KeyZ: 0x2C,
  KeyX: 0x2D,
  KeyC: 0x2E,
  KeyV: 0x2F,
  KeyB: 0x30,
  KeyN: 0x31,
  KeyM: 0x32,
  Comma: 0x33,
  Period: 0x34,
  Slash: 0x35,
  ShiftRight: 0x36,
  NumpadMultiply: 0x37,
  AltLeft: 0x38,
  Space: 0x39,
  F1: 0x3B,
  F2: 0x3C,
  F3: 0x3D,
  F4: 0x3E,
  F5: 0x3F,
  F6: 0x40,
  F7: 0x41,
  F8: 0x42,
  F9: 0x43,
  F10: 0x44,
  Numpad7: 0x47,
  Numpad8: 0x48,
  Numpad9: 0x49,
  NumpadSubtract: 0x4A,
  Numpad4: 0x4B,
  Numpad5: 0x4C,
  Numpad6: 0x4D,
  NumpadAdd: 0x4E,
  Numpad1: 0x4F,
  Numpad2: 0x50,
  Numpad3: 0x51,
  Numpad0: 0x52,
  NumpadDecimal: 0x53,
  F11: 0x57,
  F12: 0x58,
  NumpadEnter: 0x9C,
  ControlRight: 0x9D,
  NumpadDivide: 0xB5,
  AltRight: 0xB8,
  Home: 0xC7,
  ArrowUp: 0xC8,
  PageUp: 0xC9,
  ArrowLeft: 0xCB,
  ArrowRight: 0xCD,
  End: 0xCF,
  ArrowDown: 0xD0,
  PageDown: 0xD1,
  Insert: 0xD2,
  Delete: 0xD3,
});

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
  if (lower.endsWith(".wolf")) return 1;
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

async function openAudio(workletURL) {
  const AudioCtx = globalThis.AudioContext || globalThis.webkitAudioContext;
  if (typeof AudioCtx !== "function") {
    throw new Error("WOLF_AUDIO_UNSUPPORTED");
  }
  const context = new AudioCtx();
  const gain = context.createGain();
  try {
    await context.audioWorklet.addModule(workletURL);
    const node = new AudioWorkletNode(context, "wolf-output", {outputChannelCount: [2]});
    node.connect(gain);
    gain.connect(context.destination);
    const channel = new MessageChannel();
    node.port.postMessage({port: channel.port1}, [channel.port1]);
    return {
      port: channel.port2,
      sampleRate: context.sampleRate,
      resume: () => context.resume(),
      pause: async () => {
        node.port.postMessage({type: "reset"});
        await context.suspend();
      },
      volume: value => {
        const clamped = Math.max(0, Math.min(1, Number(value) || 0));
        gain.gain.value = clamped;
      },
      close: async () => {
        try {
          node.port.postMessage({type: "reset"});
        } catch {}
        node.disconnect();
        gain.disconnect();
        try {
          channel.port2.close();
        } catch {}
        await context.close();
      },
    };
  } catch (error) {
    await context.close();
    throw error;
  }
}

export function mapStandardGamepad(pad) {
  if (!pad || !pad.connected) {
    return {connected: false, dpad: 0, buttons: 0};
  }
  const pressed = idx => Boolean(pad.buttons?.[idx]?.pressed);
  const ax0 = pad.axes?.[0] ?? 0;
  const ax1 = pad.axes?.[1] ?? 0;
  let dpad = 0;
  if (pressed(12) || ax1 < -GAMEPAD_AXIS_DEADZONE) dpad |= 0x01; // up
  if (pressed(13) || ax1 > GAMEPAD_AXIS_DEADZONE) dpad |= 0x02; // down
  if (pressed(14) || ax0 < -GAMEPAD_AXIS_DEADZONE) dpad |= 0x04; // left
  if (pressed(15) || ax0 > GAMEPAD_AXIS_DEADZONE) dpad |= 0x08; // right
  // Strictly single-button single-target: standard face/shoulder/system buttons 0..=11
  // map 1:1 to WOLF pad buttons 301..=312 (A=301 confirm, B=302 cancel, X=303 sub).
  // D-pad buttons 12..=15 exclusively drive `dpad` above (no dual mapping).
  let buttons = 0;
  const count = Math.min(12, pad.buttons?.length ?? 0);
  for (let i = 0; i < count; i += 1) {
    if (pressed(i)) {
      buttons |= 1 << (i + 4);
    }
  }
  return {connected: true, dpad, buttons};
}

function attachInput(canvas, send, gesture, getSize, isDialogOpen) {
  const bindings = [];
  const win = canvas.ownerDocument?.defaultView || globalThis;
  const listen = (target, name, handler, options) => {
    target.addEventListener(name, handler, options);
    bindings.push(() => target.removeEventListener(name, handler, options));
  };

  const heldKeys = new Map();
  let pointerX = 0;
  let pointerY = 0;
  let pointerButtons = 0;
  let pointerInside = false;
  let gamepadRaf = 0;
  let lastGamepadConnected = false;
  let lastGamepadDpad = 0;
  let lastGamepadButtons = 0;

  const toLogicalPoint = event => {
    const rect = canvas.getBoundingClientRect();
    const dims = getSize();
    const w = Math.max(dims.width || 1, 1);
    const h = Math.max(dims.height || 1, 1);
    const x = ((event.clientX - rect.left) * w) / Math.max(rect.width, 1);
    const y = ((event.clientY - rect.top) * h) / Math.max(rect.height, 1);
    return [
      Math.min(Math.max(x, 0), Math.max(w - 1, 0)),
      Math.min(Math.max(y, 0), Math.max(h - 1, 0)),
    ];
  };

  const pointerMaskFromDom = domButtons => {
    let mask = 0;
    if (domButtons & 1) mask |= 1; // left
    if (domButtons & 2) mask |= 2; // right
    if (domButtons & 4) mask |= 4; // middle
    return mask;
  };

  const sendPointer = (wheel = 0) => {
    send({
      kind: "pointer",
      x: pointerX,
      y: pointerY,
      buttons: pointerButtons,
      wheel,
      inside: pointerInside,
    });
  };

  listen(canvas, "contextmenu", event => event.preventDefault());

  listen(canvas, "pointermove", event => {
    if (isDialogOpen()) return;
    [pointerX, pointerY] = toLogicalPoint(event);
    pointerInside = true;
    pointerButtons = pointerMaskFromDom(event.buttons);
    sendPointer(0);
  });

  listen(canvas, "pointerdown", event => {
    if (isDialogOpen()) return;
    event.preventDefault();
    gesture();
    if (typeof canvas.focus === "function") {
      canvas.focus({preventScroll: true});
    }
    if (event.isTrusted && typeof canvas.setPointerCapture === "function") {
      try {
        canvas.setPointerCapture(event.pointerId);
      } catch {}
    }
    [pointerX, pointerY] = toLogicalPoint(event);
    pointerInside = true;
    pointerButtons = pointerMaskFromDom(event.buttons);
    sendPointer(0);
  });

  listen(canvas, "pointerup", event => {
    if (isDialogOpen()) return;
    [pointerX, pointerY] = toLogicalPoint(event);
    pointerButtons = pointerMaskFromDom(event.buttons);
    sendPointer(0);
  });

  listen(canvas, "pointerleave", event => {
    if (!event.buttons) {
      pointerInside = false;
      pointerButtons = 0;
      sendPointer(0);
    }
  });

  listen(canvas, "wheel", event => {
    if (isDialogOpen()) return;
    event.preventDefault();
    [pointerX, pointerY] = toLogicalPoint(event);
    pointerInside = true;
    sendPointer(-Math.sign(event.deltaY));
  }, {passive: false});

  listen(win, "keydown", event => {
    if (isDialogOpen() || event.isComposing || event.metaKey) return;
    const dik = DIK_MAP[event.code];
    if (dik === undefined) return;
    event.preventDefault();
    gesture();
    if (event.repeat || heldKeys.has(event.code)) return;
    heldKeys.set(event.code, dik);
    send({kind: "key", code: dik, down: true});
  });

  listen(win, "keyup", event => {
    const dik = heldKeys.get(event.code);
    heldKeys.delete(event.code);
    if (dik !== undefined && ![...heldKeys.values()].includes(dik)) {
      send({kind: "key", code: dik, down: false});
    }
  });

  const release = () => {
    heldKeys.clear();
    pointerButtons = 0;
    lastGamepadDpad = 0;
    lastGamepadButtons = 0;
    send({kind: "release"});
  };

  listen(canvas, "pointercancel", release);
  listen(win, "blur", release);

  // Standard Gamepad API polling (independent of keyboard & pointer state).
  const pollGamepads = () => {
    gamepadRaf = 0;
    if (typeof navigator !== "undefined" && typeof navigator.getGamepads === "function") {
      if (!isDialogOpen()) {
        const pads = navigator.getGamepads() || [];
        let connected = false;
        let dpad = 0;
        let buttons = 0;
        for (const pad of pads) {
          if (!pad || !pad.connected) continue;
          const mapped = mapStandardGamepad(pad);
          connected = mapped.connected;
          dpad = mapped.dpad;
          buttons = mapped.buttons;
          break;
        }
        if (
          connected !== lastGamepadConnected ||
          dpad !== lastGamepadDpad ||
          buttons !== lastGamepadButtons
        ) {
          lastGamepadConnected = connected;
          lastGamepadDpad = dpad;
          lastGamepadButtons = buttons;
          if (dpad || buttons) gesture();
          send({kind: "gamepad", connected, dpad, buttons});
        }
      }
      if (typeof win.requestAnimationFrame === "function") {
        gamepadRaf = win.requestAnimationFrame(pollGamepads);
      }
    }
  };

  if (typeof win.requestAnimationFrame === "function") {
    gamepadRaf = win.requestAnimationFrame(pollGamepads);
  }

  const dispose = () => {
    if (gamepadRaf && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(gamepadRaf);
      gamepadRaf = 0;
    }
    release();
    for (const remove of bindings) remove();
  };
  dispose.release = release;
  return dispose;
}

export async function create(config) {
  const {canvas, files, readFile, onFailure, onExit, onSize} = config || {};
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
  let disposeInput = null;
  let dialogs = null;
  let closing = null;
  let stopped = false;
  let readyState = false;
  let nextId = 0;
  let frames = 0;
  let backend = "software2d";
  let status = {progress: false, revision: "0", changed: false};
  let size = {width: canvas.width || 640, height: canvas.height || 480};
  let soundfontRequested = false;
  let soundfontLoaded = false;
  let untransferredPorts = [];
  const pending = new Map();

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

  const notify = (type, values = {}) => {
    if (!stopped && (type !== "input" || readyState)) {
      worker.postMessage({type, ...values});
    }
  };

  const close = () =>
    (closing ??= (async () => {
      stopped = true;
      dialogs?.close();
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
        reject(new Error("WOLF_STOPPED"));
      }
      pending.clear();
      await audio?.close();
    })());

  const reportFailure = error => {
    if (!stopped) {
      onFailure?.(error);
      void close().catch(err => onFailure?.(err));
    }
  };

  try {
    const workerURL = config.workerURL || new URL("./wolf-worker.mjs", import.meta.url).href;
    const audioWorkletURL =
      config.audioWorkletURL || new URL("./audio-worklet.mjs", import.meta.url).href;

    worker = new Worker(workerURL, {type: "module", name: "Retrom WOLF"});
    worker.onerror = event => reportFailure(new Error(event.message || "WOLF_WORKER_ERROR"));

    dialogs = createDialogController(canvas, (dialogId, text) => {
      notify("text-input-answer", {dialogId, text});
    });

    const ready = new Promise((resolve, reject) => {
      pending.set(0, {resolve, reject});
      worker.onmessage = async event => {
        const message = event.data;
        if (stopped || !message) return;
        if (message.type === "size") {
          size = {width: message.width, height: message.height};
          canvas.style.aspectRatio = `${message.width} / ${message.height}`;
          onSize?.(message.width, message.height);
        } else if (message.type === "read") {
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
            const bytes = await readFile(file.path, message.offset, message.length);
            if (stopped || Atomics.load(sabState, 0) !== SAB_STATE_REQUEST) return;
            if (!(bytes instanceof Uint8Array) || bytes.length !== message.length) {
              throw new Error("WOLF_READ_LENGTH_MISMATCH");
            }
            sabData.set(bytes);
            Atomics.store(sabState, 1, bytes.length);
            Atomics.store(sabState, 0, SAB_STATE_READY);
            Atomics.notify(sabState, 0);
          } catch (error) {
            Atomics.store(sabState, 0, SAB_STATE_ERROR);
            Atomics.notify(sabState, 0);
            reportFailure(error);
          }
        } else if (message.type === "started" || message.type === "status") {
          frames = message.frames;
          status = {
            progress: Boolean(message.progress),
            revision: String(message.revision ?? "0"),
            changed: Boolean(message.changed),
          };
          if (message.type === "started") {
            if (typeof message.backend === "string") backend = message.backend;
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
          onExit?.();
        } else if (message.type === "need-soundfont") {
          if (soundfontRequested || stopped) return;
          soundfontRequested = true;
          void (async () => {
            try {
              let raw = null;
              if (typeof config.loadSoundfont === "function") {
                raw = await config.loadSoundfont();
              } else if (typeof config.soundfontURL === "string" && config.soundfontURL.length > 0) {
                const response = await fetch(config.soundfontURL);
                if (!response.ok) throw new Error(`WOLF_SOUNDFONT_HTTP_${response.status}`);
                raw = await response.arrayBuffer();
              }
              if (stopped || !worker || !raw) return;
              let buffer;
              if (raw instanceof ArrayBuffer) {
                buffer = raw;
              } else if (ArrayBuffer.isView(raw)) {
                buffer =
                  raw.byteOffset === 0 && raw.byteLength === raw.buffer.byteLength
                    ? raw.buffer
                    : raw.buffer.slice(raw.byteOffset, raw.byteOffset + raw.byteLength);
              } else {
                return;
              }
              worker.postMessage({type: "soundfont", buffer}, [buffer]);
            } catch {
              // Graceful silent fallback via NullMidiSynth; never crash gameplay on missing SF2.
            }
          })();
        } else if (message.type === "soundfont-loaded") {
          soundfontLoaded = true;
        } else if (message.type === "text-input") {
          disposeInput?.release();
          dialogs.openTextInputDialog(message.dialog);
        }
      };
    });
    void ready.catch(() => {});

    const overlayRoots = normalizeOverlayRoots(config.overlayRoots);
    const fontPromise = config.fontURL
      ? fetch(config.fontURL).then(response => {
          if (!response.ok) throw new Error("WOLF_FONT_LOAD_FAILED");
          return response.arrayBuffer();
        })
      : Promise.resolve(null);

    const [font, overlayFont, directSync] = await Promise.all([
      fontPromise,
      readOverlayFont(files, readFile, config.overlayFontPath),
      openDirectSyncGroups(config, files, overlayRoots),
    ]);

    untransferredPorts = directSync.syncGroups.map(group => group.port).filter(Boolean);
    audio = await openAudio(audioWorkletURL);
    disposeInput = attachInput(
      canvas,
      input => notify("input", {input}),
      () => audio.resume().catch(reportFailure),
      () => size,
      () => dialogs.isOpen(),
    );

    const offscreen = canvas.transferControlToOffscreen();
    const transfer = [
      offscreen,
      ...(font ? [font] : []),
      ...(overlayFont ? [overlayFont] : []),
      audio.port,
      ...untransferredPorts,
    ];
    untransferredPorts = [];

    worker.postMessage(
      {
        type: "start",
        files,
        canvas: offscreen,
        shared,
        wasmURL: config.wasmURL || new URL("./wolf_bg.wasm", import.meta.url).href,
        wasmGlueURL: config.wasmGlueURL,
        identity: config.identity,
        restore: config.restore,
        textEncoding: config.textEncoding || "auto",
        executionMode: config.executionMode || "compat",
        renderer: config.renderer || "auto",
        width: size.width,
        height: size.height,
        overlayRoots,
        overlayFont,
        syncClientURL: directSync.syncClientURL,
        syncGroups: directSync.syncGroups,
        font,
        canLoadSoundfont:
          typeof config.loadSoundfont === "function" ||
          (typeof config.soundfontURL === "string" && config.soundfontURL.length > 0),
        sampleRate: audio.sampleRate,
        audioPort: audio.port,
      },
      transfer,
    );

    await ready;
    readyState = true;

    return {
      frames: () => frames,
      status: () => ({...status}),
      size: () => ({...size}),
      backend: () => backend,
      soundfontLoaded: () => soundfontLoaded,
      export: () => command("export"),
      acknowledge: revision => {
        const rev = String(revision);
        if (status.revision === rev) {
          status = {...status, changed: false};
        }
        notify("acknowledge", {revision: rev});
      },
      screenshot: () => command("screenshot"),
      pause: async () => {
        disposeInput?.release();
        await command("pause");
        await audio.pause();
      },
      resume: async () => {
        await command("resume");
        await audio.resume();
      },
      volume: value => {
        audio.volume(value);
        notify("volume", {value: Math.max(0, Math.min(1, Number(value) || 0))});
      },
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}

globalThis.retromWolf = Object.freeze({abi, create});
