// Retrom browser host entry module for wolf-web (`wolf-host-v1` ABI).
// All game bytes arrive on demand through Retrom's bounded Content I/O reader.

import {createDialogController} from "./dialogs.mjs";

export const abi = "wolf-host-v1";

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

const AUDIO_SAB_BYTES = 64 * 1024;
const AUDIO_CTRL_BYTES = 64;
const AUDIO_CTRL_RESET_GEN = 2;
const AUDIO_CTRL_ACTIVE = 5;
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

// Fallback DOM KeyboardEvent.key -> DirectInput scan code when synthetic/IME/virtual
// keyboard events omit `event.code`.
const KEY_FALLBACK_MAP = Object.freeze({
  Escape: 0x01,
  Backspace: 0x0E,
  Tab: 0x0F,
  Enter: 0x1C,
  Control: 0x1D,
  Shift: 0x2A,
  Alt: 0x38,
  " ": 0x39,
  Spacebar: 0x39,
  ArrowUp: 0xC8,
  ArrowLeft: 0xCB,
  ArrowRight: 0xCD,
  ArrowDown: 0xD0,
  Home: 0xC7,
  PageUp: 0xC9,
  End: 0xCF,
  PageDown: 0xD1,
  Insert: 0xD2,
  Delete: 0xD3,
});

function resolveDikCode(event) {
  if (event.code && DIK_MAP[event.code] !== undefined) {
    return DIK_MAP[event.code];
  }
  if (event.key && KEY_FALLBACK_MAP[event.key] !== undefined) {
    return KEY_FALLBACK_MAP[event.key];
  }
  if (typeof event.key === "string" && event.key.length === 1) {
    const ch = event.key.toUpperCase();
    if (ch >= "A" && ch <= "Z") return DIK_MAP[`Key${ch}`];
    if (ch >= "0" && ch <= "9") return DIK_MAP[`Digit${ch}`];
  }
  return undefined;
}

function parseCssPx(value) {
  const n = Number.parseFloat(value);
  return Number.isFinite(n) && n > 0 ? n : 0;
}

function parseObjectPositionAxis(token, freeSpace) {
  if (!token) return freeSpace * 0.5;
  const trimmed = token.trim().toLowerCase();
  if (trimmed === "left" || trimmed === "top") return 0;
  if (trimmed === "center") return freeSpace * 0.5;
  if (trimmed === "right" || trimmed === "bottom") return freeSpace;
  if (trimmed.endsWith("%")) {
    const pct = Number.parseFloat(trimmed);
    return Number.isFinite(pct) ? (freeSpace * pct) / 100 : freeSpace * 0.5;
  }
  const px = Number.parseFloat(trimmed);
  return Number.isFinite(px) ? px : freeSpace * 0.5;
}

/**
 * Map DOM client pointer coordinates to logical WOLF game coordinates while accurately
 * accounting for CSS border, padding, CSS transforms, `object-fit` (`contain`, `cover`,
 * `scale-down`, `none`, `fill`), and `object-position` letterboxing/pillarboxing.
 */
export function mapClientPointToLogical(
  clientX,
  clientY,
  rect,
  logicalSize,
  style = null,
  layoutSize = null,
) {
  const w = Math.max(Number(logicalSize?.width) || 1, 1);
  const h = Math.max(Number(logicalSize?.height) || 1, 1);
  const rectLeft = Number(rect?.left) || 0;
  const rectTop = Number(rect?.top) || 0;
  const rectW = Math.max(Number(rect?.width) || 0, 0);
  const rectH = Math.max(Number(rect?.height) || 0, 0);
  if (rectW <= 0 || rectH <= 0) {
    return {x: 0, y: 0, inside: false};
  }

  const scaleX =
    layoutSize && Number(layoutSize.width) > 0 ? rectW / Number(layoutSize.width) : 1;
  const scaleY =
    layoutSize && Number(layoutSize.height) > 0 ? rectH / Number(layoutSize.height) : 1;

  const borderLeft = parseCssPx(style?.borderLeftWidth) * scaleX;
  const borderRight = parseCssPx(style?.borderRightWidth) * scaleX;
  const borderTop = parseCssPx(style?.borderTopWidth) * scaleY;
  const borderBottom = parseCssPx(style?.borderBottomWidth) * scaleY;
  const padLeft = parseCssPx(style?.paddingLeft) * scaleX;
  const padRight = parseCssPx(style?.paddingRight) * scaleX;
  const padTop = parseCssPx(style?.paddingTop) * scaleY;
  const padBottom = parseCssPx(style?.paddingBottom) * scaleY;

  const boxLeft = rectLeft + borderLeft + padLeft;
  const boxTop = rectTop + borderTop + padTop;
  const boxW = Math.max(rectW - borderLeft - borderRight - padLeft - padRight, 0);
  const boxH = Math.max(rectH - borderTop - borderBottom - padTop - padBottom, 0);
  if (boxW <= 0 || boxH <= 0) {
    return {x: 0, y: 0, inside: false};
  }

  const objectFit = String(style?.objectFit || "fill").trim().toLowerCase();
  let drawnW = boxW;
  let drawnH = boxH;
  if (objectFit === "contain" || (objectFit === "scale-down" && (w > boxW || h > boxH))) {
    const scale = Math.min(boxW / w, boxH / h);
    drawnW = w * scale;
    drawnH = h * scale;
  } else if (objectFit === "cover") {
    const scale = Math.max(boxW / w, boxH / h);
    drawnW = w * scale;
    drawnH = h * scale;
  } else if (objectFit === "none" || objectFit === "scale-down") {
    drawnW = w;
    drawnH = h;
  }

  const posParts = String(style?.objectPosition || "50% 50%").trim().split(/\s+/);
  const offsetX =
    objectFit === "fill" ? 0 : parseObjectPositionAxis(posParts[0] || "50%", boxW - drawnW);
  const offsetY =
    objectFit === "fill"
      ? 0
      : parseObjectPositionAxis(posParts[1] || posParts[0] || "50%", boxH - drawnH);

  const contentLeft = boxLeft + offsetX;
  const contentTop = boxTop + offsetY;
  const relX = clientX - contentLeft;
  const relY = clientY - contentTop;

  const insideBox =
    clientX >= boxLeft &&
    clientX < boxLeft + boxW &&
    clientY >= boxTop &&
    clientY < boxTop + boxH;
  const insideDrawn = relX >= 0 && relX < drawnW && relY >= 0 && relY < drawnH;
  const inside = insideBox && insideDrawn;

  const rawX = (relX * w) / Math.max(drawnW, 1e-6);
  const rawY = (relY * h) / Math.max(drawnH, 1e-6);
  const x = Math.min(Math.max(rawX, 0), Math.max(w - 1, 0));
  const y = Math.min(Math.max(rawY, 0), Math.max(h - 1, 0));
  return {x, y, inside};
}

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
    const audioSab = new SharedArrayBuffer(AUDIO_SAB_BYTES);
    const audioCtrl = new Int32Array(audioSab, 0, AUDIO_CTRL_BYTES / 4);
    // Keep inactive until the worker finishes WASM boot and pre-fills the ring so startup
    // never accumulates false underruns while the AudioContext is already running.
    Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
    node.port.postMessage({audioSab, port: channel.port1}, [channel.port1]);
    return {
      port: channel.port2,
      audioSab,
      sampleRate: context.sampleRate,
      state: () => context.state,
      resume: () => context.resume(),
      setActive: active => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, active ? 1 : 0);
      },
      resetRing: () => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
        const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
        node.port.postMessage({type: "reset", resetGen});
      },
      pause: async () => {
        if (Atomics.load(audioCtrl, AUDIO_CTRL_ACTIVE) !== 0) {
          Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
          const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
          node.port.postMessage({type: "reset", resetGen});
        }
        try {
          await context.suspend();
        } catch {}
      },
      volume: value => {
        const clamped = Math.max(0, Math.min(1, Number(value) || 0));
        gain.gain.value = clamped;
      },
      connectMediaElement: el => {
        if (typeof context.createMediaElementSource !== "function") {
          return () => {};
        }
        const source = context.createMediaElementSource(el);
        source.connect(gain);
        return () => {
          try {
            source.disconnect();
          } catch {}
        };
      },
      createPcmStream: () => {
        if (
          typeof context.createGain !== "function" ||
          typeof context.createBuffer !== "function" ||
          typeof context.createBufferSource !== "function"
        ) {
          return null;
        }
        const streamGain = context.createGain();
        streamGain.gain.value = 1;
        streamGain.connect(gain);
        const activeSources = new Set();
        let nextStartTime = 0;
        let disposed = false;
        const stopSources = () => {
          for (const src of activeSources) {
            src.onended = null;
            try {
              src.stop();
            } catch {}
            try {
              src.disconnect();
            } catch {}
          }
          activeSources.clear();
          nextStartTime = 0;
        };
        return {
          setVolume: value => {
            if (!disposed) {
              streamGain.gain.value = Math.max(0, Math.min(1, Number(value) || 0));
            }
          },
          getState: () => (disposed ? "closed" : context.state),
          bufferedSec: () => {
            if (disposed || nextStartTime <= 0) return 0;
            return Math.max(0, nextStartTime - context.currentTime);
          },
          scheduleInterleaved: (sampleRate, pcm, playbackRate, onEnded) => {
            if (disposed || context.state !== "running") return false;
            const frames = (pcm.length / 2) | 0;
            if (frames <= 0 || !sampleRate) return false;
            const rate = Math.max(0.0625, Math.min(16, Number(playbackRate) || 1));
            const audioBuf = context.createBuffer(2, frames, sampleRate);
            const ch0 = audioBuf.getChannelData(0);
            const ch1 = audioBuf.getChannelData(1);
            for (let i = 0; i < frames; i += 1) {
              ch0[i] = pcm[i * 2];
              ch1[i] = pcm[i * 2 + 1];
            }
            const src = context.createBufferSource();
            src.buffer = audioBuf;
            src.playbackRate.value = rate;
            src.connect(streamGain);
            const now = context.currentTime;
            const startAt = nextStartTime > now + 0.005 ? nextStartTime : now + 0.02;
            src.start(startAt);
            nextStartTime = startAt + frames / sampleRate / rate;
            activeSources.add(src);
            src.onended = () => {
              activeSources.delete(src);
              try {
                src.disconnect();
              } catch {}
              if (!disposed) onEnded?.();
            };
            return true;
          },
          stopSources,
          dispose: () => {
            if (disposed) return;
            disposed = true;
            stopSources();
            try {
              streamGain.disconnect();
            } catch {}
          },
        };
      },
      close: async () => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
        const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
        try {
          node.port.postMessage({type: "reset", resetGen});
        } catch {}
        node.disconnect();
        gain.disconnect();
        try {
          channel.port2.close();
        } catch {}
        try {
          await context.close();
        } catch {}
      },
    };
  } catch (error) {
    try {
      await context.close();
    } catch {}
    throw error;
  }
}

/**
 * Non-fatal WebAudio unlock coordinator (#110).
 * Swallows autoplay/policy rejections from `AudioContext.resume()` so the session
 * stays alive muted and retries automatically on the next user gesture.
 */
export function createAudioUnlocker(audio, onUnlocked, onWarn) {
  let inFlight = null;
  let warned = false;
  return {
    tryUnlock() {
      if (!audio) {
        onUnlocked?.();
        return Promise.resolve(true);
      }
      if (typeof audio.state === "function" && audio.state() === "running") {
        onUnlocked?.();
        return Promise.resolve(true);
      }
      if (inFlight) return inFlight;
      inFlight = Promise.resolve()
        .then(() => audio.resume())
        .then(() => {
          inFlight = null;
          onUnlocked?.();
          return true;
        })
        .catch(error => {
          inFlight = null;
          if (!warned) {
            warned = true;
            if (typeof onWarn === "function") {
              onWarn(error);
            } else {
              try {
                console.warn("[wolf-web] audio unlock deferred:", error);
              } catch {}
            }
          }
          return false;
        });
      return inFlight;
    },
  };
}

// W3C Standard Gamepad button index (0..=11) -> WOLF pad_buttons bit (4..=15, codes 301..=312).
// Matches native WOLF RPG Editor's DxLib XInput mapping (Buttons[0..=9] -> PAD_INPUT_1..=10,
// plus GetJoypadXInputState LeftTrigger/RightTrigger -> PAD_INPUT_11/12 = bits 14/15):
//   0: A / Cross          -> WOLF 301 (bit  4)    6: LT / L2          -> WOLF 311 (bit 14)
//   1: B / Circle         -> WOLF 302 (bit  5)    7: RT / R2          -> WOLF 312 (bit 15)
//   2: X / Square         -> WOLF 303 (bit  6)    8: Back / Select    -> WOLF 307 (bit 10)
//   3: Y / Triangle       -> WOLF 304 (bit  7)    9: Start / Menu     -> WOLF 308 (bit 11)
//   4: LB / L1            -> WOLF 305 (bit  8)   10: L3 (Left Stick)  -> WOLF 309 (bit 12)
//   5: RB / R1            -> WOLF 306 (bit  9)   11: R3 (Right Stick) -> WOLF 310 (bit 13)
const STANDARD_GAMEPAD_TO_WOLF_BIT = [4, 5, 6, 7, 8, 9, 14, 15, 10, 11, 12, 13];

function normalizeAnalogAxis(raw) {
  const value = Number.isFinite(raw) ? Math.max(-1, Math.min(1, raw)) : 0;
  if (Math.abs(value) < 0.02) return 0;
  return Math.round(value * 1000);
}

export function mapStandardGamepadSources(pad) {
  if (!pad || !pad.connected) {
    return {connected: false, dpad: 0, povDpad: 0, lstickDpad: 0, buttons: 0, lx: 0, ly: 0, rx: 0, ry: 0};
  }
  const pressed = idx => {
    const b = pad.buttons?.[idx];
    return Boolean(b && (b.pressed || (b.value ?? 0) >= 0.5));
  };
  const ax0 = pad.axes?.[0] ?? 0;
  const ax1 = pad.axes?.[1] ?? 0;
  const ax2 = pad.axes?.[2] ?? 0;
  const ax3 = pad.axes?.[3] ?? 0;
  const lx = normalizeAnalogAxis(ax0);
  const ly = normalizeAnalogAxis(ax1);
  const rx = normalizeAnalogAxis(ax2);
  const ry = normalizeAnalogAxis(ax3);
  let povDpad = 0;
  if (pressed(12)) povDpad |= 0x01; // up
  if (pressed(13)) povDpad |= 0x02; // down
  if (pressed(14)) povDpad |= 0x04; // left
  if (pressed(15)) povDpad |= 0x08; // right
  let lstickDpad = 0;
  if (ax1 < -GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x01; // up
  if (ax1 > GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x02; // down
  if (ax0 < -GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x04; // left
  if (ax0 > GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x08; // right
  const dpad = povDpad | lstickDpad;
  // Strictly single-button single-target bijection: W3C buttons 0..=11 map 1:1 onto
  // WOLF pad codes 301..=312 (bits 4..=15) following native DxLib XInput order.
  // D-pad buttons 12..=15 exclusively drive `povDpad`/`dpad` above (no dual mapping).
  let buttons = 0;
  const count = Math.min(STANDARD_GAMEPAD_TO_WOLF_BIT.length, pad.buttons?.length ?? 0);
  for (let i = 0; i < count; i += 1) {
    if (pressed(i)) {
      buttons |= 1 << STANDARD_GAMEPAD_TO_WOLF_BIT[i];
    }
  }
  return {connected: true, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
}

export function mapStandardGamepad(pad) {
  const {connected, dpad, buttons} = mapStandardGamepadSources(pad);
  return {connected, dpad, buttons};
}

export function mergeConnectedGamepadsSources(pads) {
  let connected = false;
  let dpad = 0;
  let povDpad = 0;
  let lstickDpad = 0;
  let buttons = 0;
  let lx = 0;
  let ly = 0;
  let rx = 0;
  let ry = 0;
  if (!pads) {
    return {connected, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
  }
  for (const pad of pads) {
    if (!pad || !pad.connected) continue;
    const mapped = mapStandardGamepadSources(pad);
    if (!mapped.connected) continue;
    connected = true;
    dpad |= mapped.dpad;
    povDpad |= mapped.povDpad;
    lstickDpad |= mapped.lstickDpad;
    buttons |= mapped.buttons;
    if (Math.abs(mapped.lx) > Math.abs(lx)) lx = mapped.lx;
    if (Math.abs(mapped.ly) > Math.abs(ly)) ly = mapped.ly;
    if (Math.abs(mapped.rx) > Math.abs(rx)) rx = mapped.rx;
    if (Math.abs(mapped.ry) > Math.abs(ry)) ry = mapped.ry;
  }
  return {connected, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
}

export function mergeConnectedGamepads(pads) {
  const {connected, dpad, buttons} = mergeConnectedGamepadsSources(pads);
  return {connected, dpad, buttons};
}

export function createPointerMoveCoalescer(win, onFlush) {
  let pending = null;
  let rafId = 0;
  const flush = () => {
    rafId = 0;
    const next = pending;
    pending = null;
    if (next !== null) {
      onFlush(next);
    }
  };
  return {
    schedule(sample) {
      pending = sample;
      if (typeof win?.requestAnimationFrame === "function") {
        if (!rafId) {
          rafId = win.requestAnimationFrame(flush);
        }
      } else {
        flush();
      }
    },
    cancel() {
      pending = null;
      if (rafId && typeof win?.cancelAnimationFrame === "function") {
        win.cancelAnimationFrame(rafId);
        rafId = 0;
      }
    },
    flushNow() {
      if (rafId && typeof win?.cancelAnimationFrame === "function") {
        win.cancelAnimationFrame(rafId);
        rafId = 0;
      }
      flush();
    },
  };
}

export function createCanvasCursorController(canvas) {
  let gameVisible = true;
  let modalOpen = false;
  let paused = false;
  const apply = () => {
    if (!canvas?.style) return;
    canvas.style.cursor = paused || modalOpen || gameVisible ? "" : "none";
  };
  return {
    setGameVisible(visible) {
      gameVisible = Boolean(visible);
      apply();
    },
    setModalOpen(open) {
      modalOpen = Boolean(open);
      apply();
    },
    setPaused(nextPaused) {
      paused = Boolean(nextPaused);
      apply();
    },
    restore() {
      gameVisible = true;
      modalOpen = false;
      paused = false;
      apply();
    },
    isHidden() {
      return !(paused || modalOpen || gameVisible);
    },
  };
}

export function createVirtualKeyOverlay(canvas, send, gesture, mode = "auto") {
  const noop = {release() {}, dispose() {}, isMounted: () => false};
  if (mode === false || mode === "off" || !canvas) return noop;
  const doc = canvas.ownerDocument || null;
  const win = doc?.defaultView || globalThis;
  if (!doc || typeof doc.createElement !== "function" || !doc.body) return noop;
  if (mode !== true && mode !== "on") {
    if (typeof doc.querySelector === "function" && doc.querySelector("[data-retrom-touch-gamepad]")) {
      return noop;
    }
    const nav = win?.navigator || globalThis.navigator;
    const hasTouch =
      (nav && Number(nav.maxTouchPoints) > 0) ||
      Boolean(typeof win?.matchMedia === "function" && win.matchMedia("(pointer: coarse)")?.matches);
    if (!hasTouch) return noop;
  }

  const root = doc.createElement("div");
  root.setAttribute("data-wolf-virtual-keys", "1");
  root.style.cssText =
    "position:fixed;inset:0;pointer-events:none;z-index:2147483640;touch-action:none;user-select:none;-webkit-user-select:none;";

  const padLayer = doc.createElement("div");
  padLayer.style.cssText = "position:absolute;inset:0;pointer-events:none;";

  const toggleBtn = doc.createElement("button");
  toggleBtn.type = "button";
  toggleBtn.textContent = "Keys";
  toggleBtn.setAttribute("aria-label", "Toggle virtual keys");
  toggleBtn.style.cssText =
    "position:absolute;top:10px;right:10px;pointer-events:auto;touch-action:none;padding:6px 10px;border-radius:8px;border:1px solid rgba(255,255,255,.35);background:rgba(16,18,24,.65);color:#fff;font:600 12px/1 system-ui,sans-serif;opacity:.85;";

  const heldPointers = new Map(); // pointerId -> dik
  const dikRefCount = new Map(); // dik -> count
  const bindings = [];
  let visible = true;

  const setKeyDown = (dik, down) => {
    const prev = dikRefCount.get(dik) || 0;
    if (down) {
      if (prev === 0 && send({kind: "key", code: dik, down: true}) === false) {
        return false;
      }
      dikRefCount.set(dik, prev + 1);
      return true;
    }
    const next = Math.max(0, prev - 1);
    if (next === 0) dikRefCount.delete(dik);
    else dikRefCount.set(dik, next);
    if (prev > 0 && next === 0) send({kind: "key", code: dik, down: false});
    return true;
  };

  const release = () => {
    const activeDiks = [...dikRefCount.keys()];
    heldPointers.clear();
    dikRefCount.clear();
    for (const dik of activeDiks) {
      send({kind: "key", code: dik, down: false});
    }
  };

  const makeBtn = (label, dik, extraCss) => {
    const btn = doc.createElement("button");
    btn.type = "button";
    btn.textContent = label;
    btn.setAttribute("data-wolf-vkey", String(dik));
    btn.style.cssText =
      `position:absolute;pointer-events:auto;touch-action:none;user-select:none;-webkit-user-select:none;border-radius:12px;border:1px solid rgba(255,255,255,.35);background:rgba(16,18,24,.58);color:#fff;font:700 14px/1 system-ui,sans-serif;display:flex;align-items:center;justify-content:center;${extraCss}`;
    const onDown = event => {
      event.preventDefault();
      event.stopPropagation();
      gesture?.();
      if (heldPointers.has(event.pointerId)) return;
      if (setKeyDown(dik, true) !== false) {
        heldPointers.set(event.pointerId, dik);
      }
    };
    const onUp = event => {
      const held = heldPointers.get(event.pointerId);
      if (held === undefined) return;
      heldPointers.delete(event.pointerId);
      setKeyDown(held, false);
    };
    for (const [name, fn] of [
      ["pointerdown", onDown],
      ["pointerup", onUp],
      ["pointercancel", onUp],
      ["pointerleave", onUp],
    ]) {
      btn.addEventListener(name, fn);
      bindings.push(() => btn.removeEventListener(name, fn));
    }
    return btn;
  };

  const dpad = doc.createElement("div");
  dpad.style.cssText = "position:absolute;left:14px;bottom:14px;width:150px;height:150px;pointer-events:none;";
  dpad.append(
    makeBtn("▲", 0xC8, "left:50px;top:0;width:50px;height:50px;"),
    makeBtn("▼", 0xD0, "left:50px;top:100px;width:50px;height:50px;"),
    makeBtn("◀", 0xCB, "left:0;top:50px;width:50px;height:50px;"),
    makeBtn("▶", 0xCD, "left:100px;top:50px;width:50px;height:50px;"),
  );

  const actions = doc.createElement("div");
  actions.style.cssText = "position:absolute;right:14px;bottom:14px;width:154px;height:112px;pointer-events:none;";
  actions.append(
    makeBtn("Z", 0x2C, "right:0;bottom:0;width:62px;height:62px;border-radius:50%;"),
    makeBtn("X", 0x2D, "right:76px;bottom:12px;width:56px;height:56px;border-radius:50%;"),
    makeBtn("Shift", 0x2A, "right:10px;top:0;width:64px;height:36px;"),
  );

  const onToggle = event => {
    event.preventDefault();
    event.stopPropagation();
    visible = !visible;
    padLayer.style.display = visible ? "" : "none";
    if (!visible) release();
  };
  toggleBtn.addEventListener("pointerdown", onToggle);
  bindings.push(() => toggleBtn.removeEventListener("pointerdown", onToggle));

  padLayer.append(dpad, actions);
  root.append(padLayer, toggleBtn);
  doc.body.append(root);

  return {
    release,
    isMounted: () => Boolean(root.parentNode),
    dispose() {
      release();
      for (const remove of bindings) remove();
      root.remove();
    },
  };
}

function attachInput(canvas, send, gesture, getSize, isDialogOpen, isPaused = () => false) {
  const bindings = [];
  const doc = canvas.ownerDocument || null;
  const win = doc?.defaultView || globalThis;
  const listen = (target, name, handler, options) => {
    target.addEventListener(name, handler, options);
    bindings.push(() => target.removeEventListener(name, handler, options));
  };

  // Prevent browser pinch-zoom/scroll gestures from hijacking touch gameplay (#109).
  const hasStyle = Boolean(canvas?.style);
  const prevTouchAction = hasStyle ? canvas.style.touchAction : undefined;
  if (hasStyle) {
    canvas.style.touchAction = "none";
  }

  if (typeof canvas.tabIndex === "number" && canvas.tabIndex < 0) {
    canvas.tabIndex = 0;
  }
  const isBlocked = () => isDialogOpen() || Boolean(isPaused?.());
  const focusCanvas = () => {
    if (!isBlocked() && typeof canvas.focus === "function") {
      try {
        canvas.focus({preventScroll: true});
      } catch {
        canvas.focus();
      }
    }
  };
  focusCanvas();

  const heldKeys = new Map();
  const activeTouches = new Map(); // pointerId -> {id, x, y}
  let pointerX = 0;
  let pointerY = 0;
  let pointerButtons = 0;
  let pointerInside = false;
  let lastSentPointer = null;
  let gamepadRaf = 0;
  let lastGamepadConnected = false;
  let lastGamepadDpad = 0;
  let lastGamepadPovDpad = 0;
  let lastGamepadLstickDpad = 0;
  let lastGamepadButtons = 0;
  let lastGamepadLx = 0;
  let lastGamepadLy = 0;
  let lastGamepadRx = 0;
  let lastGamepadRy = 0;

  const sendTouches = () => {
    const count = Math.min(activeTouches.size, 10);
    const packed = new Float32Array(count * 3);
    let idx = 0;
    for (const point of activeTouches.values()) {
      if (idx >= count) break;
      packed[idx * 3] = point.id;
      packed[idx * 3 + 1] = point.x;
      packed[idx * 3 + 2] = point.y;
      idx += 1;
    }
    send({kind: "touches", packed});
  };

  const toLogicalPoint = event => {
    const rect = canvas.getBoundingClientRect();
    const style = typeof win.getComputedStyle === "function" ? win.getComputedStyle(canvas) : null;
    const layoutSize =
      typeof canvas.offsetWidth === "number" &&
      canvas.offsetWidth > 0 &&
      typeof canvas.offsetHeight === "number" &&
      canvas.offsetHeight > 0
        ? {width: canvas.offsetWidth, height: canvas.offsetHeight}
        : null;
    return mapClientPointToLogical(
      event.clientX,
      event.clientY,
      rect,
      getSize(),
      style,
      layoutSize,
    );
  };

  const pointerMaskFromDom = domButtons => {
    let mask = 0;
    if (domButtons & 1) mask |= 1; // left
    if (domButtons & 2) mask |= 2; // right
    if (domButtons & 4) mask |= 4; // middle
    return mask;
  };

  const pointerBitFromButton = button => {
    if (button === 0) return 1; // left
    if (button === 2) return 2; // right
    if (button === 1) return 4; // middle
    return 0;
  };

  const sendPointer = (wheel = 0) => {
    const delivered = send({
      kind: "pointer",
      x: pointerX,
      y: pointerY,
      buttons: pointerButtons,
      wheel,
      inside: pointerInside,
    });
    if (delivered !== false) {
      lastSentPointer = {
        x: pointerX,
        y: pointerY,
        buttons: pointerButtons,
        inside: pointerInside,
      };
    }
  };

  const moveCoalescer = createPointerMoveCoalescer(win, sample => {
    if (isBlocked()) return;
    const mapped = toLogicalPoint(sample);
    pointerX = mapped.x;
    pointerY = mapped.y;
    pointerInside = mapped.inside;
    const domMask = pointerMaskFromDom(sample.buttons);
    pointerButtons = mapped.inside ? domMask : pointerButtons & domMask;
    if (
      lastSentPointer &&
      lastSentPointer.x === pointerX &&
      lastSentPointer.y === pointerY &&
      lastSentPointer.buttons === pointerButtons &&
      lastSentPointer.inside === pointerInside
    ) {
      return;
    }
    sendPointer(0);
  });

  listen(canvas, "contextmenu", event => event.preventDefault());

  listen(canvas, "pointermove", event => {
    if (isBlocked()) return;
    if (event.pointerType === "touch" && activeTouches.has(event.pointerId)) {
      const mapped = toLogicalPoint(event);
      const existing = activeTouches.get(event.pointerId);
      existing.x = mapped.x;
      existing.y = mapped.y;
      sendTouches();
    }
    moveCoalescer.schedule({
      clientX: event.clientX,
      clientY: event.clientY,
      buttons: event.buttons,
    });
  });

  listen(canvas, "pointerdown", event => {
    if (isBlocked()) return;
    moveCoalescer.cancel();
    event.preventDefault();
    gesture();
    focusCanvas();
    const mapped = toLogicalPoint(event);
    pointerX = mapped.x;
    pointerY = mapped.y;
    pointerInside = mapped.inside;
    if (mapped.inside) {
      if (event.isTrusted && typeof canvas.setPointerCapture === "function") {
        try {
          canvas.setPointerCapture(event.pointerId);
        } catch {}
      }
      if (event.pointerType === "touch") {
        activeTouches.set(event.pointerId, {
          id: (Number(event.pointerId) >>> 0) & 0x7fffffff,
          x: mapped.x,
          y: mapped.y,
        });
        sendTouches();
      }
      let mask = pointerMaskFromDom(event.buttons);
      if (mask === 0 && typeof event.button === "number") {
        mask = pointerBitFromButton(event.button);
      }
      pointerButtons = mask;
    } else {
      pointerButtons = 0;
    }
    sendPointer(0);
  });

  listen(canvas, "pointerup", event => {
    if (isBlocked()) return;
    moveCoalescer.cancel();
    if (activeTouches.delete(event.pointerId)) {
      sendTouches();
    }
    const mapped = toLogicalPoint(event);
    pointerX = mapped.x;
    pointerY = mapped.y;
    pointerInside = mapped.inside;
    let mask = pointerMaskFromDom(event.buttons);
    if (typeof event.button === "number") {
      mask &= ~pointerBitFromButton(event.button);
    }
    pointerButtons = mask;
    sendPointer(0);
  });

  listen(canvas, "pointerleave", event => {
    if (!event.buttons && !isBlocked()) {
      moveCoalescer.cancel();
      pointerInside = false;
      pointerButtons = 0;
      sendPointer(0);
    }
  });

  listen(canvas, "wheel", event => {
    if (isBlocked()) return;
    moveCoalescer.cancel();
    const mapped = toLogicalPoint(event);
    pointerX = mapped.x;
    pointerY = mapped.y;
    pointerInside = mapped.inside;
    if (!mapped.inside) return;
    event.preventDefault();
    sendPointer(-Math.sign(event.deltaY));
  }, {passive: false});

  listen(win, "keydown", event => {
    if (event.defaultPrevented || isBlocked() || event.isComposing || event.metaKey) return;
    const dik = resolveDikCode(event);
    if (dik === undefined) return;
    event.preventDefault();
    gesture();
    if (doc && doc.activeElement !== canvas) {
      focusCanvas();
    }
    const keyId = event.code || event.key;
    if (event.repeat || heldKeys.has(keyId)) return;
    if (send({kind: "key", code: dik, down: true}) !== false) {
      heldKeys.set(keyId, dik);
    }
  });

  listen(win, "keyup", event => {
    const keyId = event.code || event.key;
    const dik = heldKeys.get(keyId);
    heldKeys.delete(keyId);
    if (dik !== undefined && ![...heldKeys.values()].includes(dik)) {
      send({kind: "key", code: dik, down: false});
    }
  });

  const release = () => {
    moveCoalescer.cancel();
    heldKeys.clear();
    activeTouches.clear();
    pointerButtons = 0;
    lastSentPointer = null;
    if (send({kind: "release"}) !== false) {
      lastGamepadDpad = 0;
      lastGamepadPovDpad = 0;
      lastGamepadLstickDpad = 0;
      lastGamepadButtons = 0;
      lastGamepadLx = 0;
      lastGamepadLy = 0;
      lastGamepadRx = 0;
      lastGamepadRy = 0;
    }
  };

  listen(canvas, "pointercancel", release);
  listen(win, "blur", release);
  if (doc) {
    listen(doc, "visibilitychange", () => {
      if (doc.hidden) release();
    });
  }

  let disposed = false;

  const readGamepadSnapshot = () => {
    const nav = win.navigator || globalThis.navigator;
    if (!nav || typeof nav.getGamepads !== "function") return null;
    const {connected, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry} =
      mergeConnectedGamepadsSources(nav.getGamepads());
    const encodedButtons =
      (buttons | ((povDpad & 0x0f) << 20) | ((lstickDpad & 0x0f) << 24)) >>> 0;
    return {
      connected,
      dpad,
      povDpad,
      lstickDpad,
      rawButtons: buttons,
      encodedButtons,
      lx,
      ly,
      rx,
      ry,
    };
  };

  const latchGamepad = snap => {
    lastGamepadConnected = snap.connected;
    lastGamepadDpad = snap.dpad;
    lastGamepadPovDpad = snap.povDpad;
    lastGamepadLstickDpad = snap.lstickDpad;
    lastGamepadButtons = snap.rawButtons;
    lastGamepadLx = snap.lx;
    lastGamepadLy = snap.ly;
    lastGamepadRx = snap.rx;
    lastGamepadRy = snap.ry;
  };

  const captureInitialGamepad = () => {
    if (disposed || isBlocked()) return null;
    const snap = readGamepadSnapshot();
    if (!snap || !snap.connected) return null;
    latchGamepad(snap);
    return {
      kind: "gamepad",
      connected: snap.connected,
      dpad: snap.dpad,
      povDpad: snap.povDpad,
      lstickDpad: snap.lstickDpad,
      buttons: snap.encodedButtons,
      lx: snap.lx,
      ly: snap.ly,
      rx: snap.rx,
      ry: snap.ry,
    };
  };

  // Standard Gamepad API polling (independent of keyboard & pointer state).
  const syncGamepads = () => {
    if (disposed || isBlocked()) return;
    const snap = readGamepadSnapshot();
    if (!snap) return;
    if (
      snap.connected !== lastGamepadConnected ||
      snap.dpad !== lastGamepadDpad ||
      snap.povDpad !== lastGamepadPovDpad ||
      snap.lstickDpad !== lastGamepadLstickDpad ||
      snap.rawButtons !== lastGamepadButtons ||
      snap.lx !== lastGamepadLx ||
      snap.ly !== lastGamepadLy ||
      snap.rx !== lastGamepadRx ||
      snap.ry !== lastGamepadRy
    ) {
      const delivered = send({
        kind: "gamepad",
        connected: snap.connected,
        dpad: snap.dpad,
        povDpad: snap.povDpad,
        lstickDpad: snap.lstickDpad,
        buttons: snap.encodedButtons,
        lx: snap.lx,
        ly: snap.ly,
        rx: snap.rx,
        ry: snap.ry,
      });
      if (delivered !== false) {
        latchGamepad(snap);
        if (
          snap.dpad ||
          snap.rawButtons ||
          Math.abs(snap.lx) >= 200 ||
          Math.abs(snap.ly) >= 200 ||
          Math.abs(snap.rx) >= 200 ||
          Math.abs(snap.ry) >= 200
        ) {
          gesture();
        }
      }
    }
  };

  const pollGamepads = () => {
    gamepadRaf = 0;
    if (disposed) return;
    const nav = win.navigator || globalThis.navigator;
    if (nav && typeof nav.getGamepads === "function") {
      syncGamepads();
      if (!disposed && typeof win.requestAnimationFrame === "function") {
        gamepadRaf = win.requestAnimationFrame(pollGamepads);
      }
    }
  };

  if (typeof win.requestAnimationFrame === "function") {
    gamepadRaf = win.requestAnimationFrame(pollGamepads);
  }

  const dispose = () => {
    disposed = true;
    moveCoalescer.cancel();
    if (gamepadRaf && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(gamepadRaf);
      gamepadRaf = 0;
    }
    release();
    for (const remove of bindings) remove();
    if (hasStyle) {
      canvas.style.touchAction = prevTouchAction ?? "";
    }
  };
  dispose.release = release;
  dispose.captureInitialGamepad = captureInitialGamepad;
  dispose.syncGamepads = syncGamepads;
  return dispose;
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
    if (msg.type === "frame") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
      onFrame(entry.pictureId, msg.width >>> 0, msg.height >>> 0, msg.buffer);
    } else if (msg.type === "opened") {
      const entry = entries.get(msg.pictureId | 0);
      if (!entry || entry.closed || entry.kind !== "ogv") return;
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
      let raw = null;
      if (typeof ogvOptions.loadOgvDecoder === "function") {
        raw = await ogvOptions.loadOgvDecoder();
      } else {
        const wasmUrl =
          typeof ogvOptions.ogvWasmURL === "string" && ogvOptions.ogvWasmURL.length > 0
            ? ogvOptions.ogvWasmURL
            : new URL("./wolf-ogv.wasm", import.meta.url).href;
        const response = await fetch(wasmUrl);
        if (!response.ok) throw new Error(`WOLF_OGV_WASM_HTTP_${response.status}`);
        raw = await response.arrayBuffer();
      }
      if (closed) throw new Error("WOLF_STOPPED");
      const wasmBytes = toTransferableBuffer(raw);
      if (!wasmBytes || wasmBytes.byteLength === 0) {
        throw new Error("WOLF_OGV_WASM_EMPTY");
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
        workerInstance.postMessage({type: "init", wasmBytes}, [wasmBytes]);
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

  const tryPlay = entry => {
    if (closed || globalPaused || entry.paused || entry.closed) return;
    const result = entry.video.play?.();
    if (result && typeof result.catch === "function") {
      result.catch(err => {
        if (entry.closed || closed) return;
        if (err?.name === "NotAllowedError" && !entry.video.muted) {
          entry.autoplayMuted = true;
          entry.video.muted = true;
          const retry = entry.video.play?.();
          if (retry && typeof retry.catch === "function") {
            retry.catch(retryErr => {
              if (entry.closed || closed || retryErr?.name === "AbortError") return;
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
    if (closed || entry.closed) return;
    const video = entry.video;
    if (!video || video.readyState < 2) return;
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
    if (closed || entry.closed) return;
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
    if (entry.vfcHandle && typeof entry.video?.cancelVideoFrameCallback === "function") {
      try {
        entry.video.cancelVideoFrameCallback(entry.vfcHandle);
      } catch {}
    }
    if (entry.rafHandle && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(entry.rafHandle);
    }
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
        if (entry.closed || closed) return;
        applyPendingMediaProps();
      };
      video.onloadeddata = () => {
        if (entry.closed || closed) return;
        applyPendingMediaProps();
        captureFrame(entry);
        tryPlay(entry);
      };
      video.onseeked = () => {
        if (entry.closed || closed) return;
        captureFrame(entry);
      };
      video.onerror = () => {
        if (entry.closed || closed) return;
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
    closeAll() {
      closed = true;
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

function toTransferableBuffer(raw) {
  if (
    raw instanceof ArrayBuffer ||
    Object.prototype.toString.call(raw) === "[object ArrayBuffer]"
  ) {
    return raw;
  }
  if (ArrayBuffer.isView(raw)) {
    return raw.byteOffset === 0 && raw.byteLength === raw.buffer.byteLength
      ? raw.buffer
      : raw.buffer.slice(raw.byteOffset, raw.byteOffset + raw.byteLength);
  }
  return null;
}

export function applyGamepadHaptics(win, commands, onDiagnostic = null) {
  if (!Array.isArray(commands) || commands.length === 0) return;
  const nav = win?.navigator || globalThis.navigator;
  if (!nav || typeof nav.getGamepads !== "function") return;
  const pads = Array.from(nav.getGamepads() || []).filter(p => p && p.connected !== false);
  if (pads.length === 0) return;
  const reportError = (op, err) => {
    if (err?.name === "NotSupportedError" || err?.name === "AbortError") return;
    onDiagnostic?.({
      code: "WOLF_HAPTIC_ERROR",
      detail: `gamepad haptic ${op} failed: ${err?.message || err}`,
    });
  };
  for (const cmd of commands) {
    if (cmd === "Stop") {
      for (const pad of pads) {
        const actuator = pad.vibrationActuator;
        if (!actuator) continue;
        try {
          const res =
            typeof actuator.reset === "function"
              ? actuator.reset()
              : typeof actuator.playEffect === "function"
                ? actuator.playEffect("dual-rumble", {
                    startDelay: 0,
                    duration: 0,
                    strongMagnitude: 0,
                    weakMagnitude: 0,
                  })
                : null;
          if (res && typeof res.catch === "function") {
            res.catch(err => reportError("reset", err));
          }
        } catch (err) {
          reportError("reset", err);
        }
      }
    } else if (cmd && typeof cmd === "object" && cmd.Rumble) {
      const power = Number(cmd.Rumble.power) || 0;
      const duration = Math.max(0, Math.min(60000, Number(cmd.Rumble.duration_ms) || 0));
      const magnitude = Math.max(0, Math.min(1, power / 1000));
      for (const pad of pads) {
        const actuator = pad.vibrationActuator;
        if (!actuator || typeof actuator.playEffect !== "function") continue;
        try {
          const res = actuator.playEffect("dual-rumble", {
            startDelay: 0,
            duration,
            strongMagnitude: magnitude,
            weakMagnitude: magnitude,
          });
          if (res && typeof res.catch === "function") {
            res.catch(err => reportError("playEffect", err));
          }
        } catch (err) {
          reportError("playEffect", err);
        }
      }
    }
  }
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
  let cursorController = createCanvasCursorController(canvas);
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
    if (stopped) return false;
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

    const ready = new Promise((resolve, reject) => {
      pending.set(0, {resolve, reject});
      worker.onmessage = async event => {
        const message = event.data;
        if (stopped || !message) return;
        if (message.type === "size") {
          size = {width: message.width, height: message.height};
          canvas.style.aspectRatio = `${message.width} / ${message.height}`;
          onSize?.(message.width, message.height);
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
                const response = await fetch(config.fontURL);
                if (!response.ok) throw new Error("WOLF_FONT_LOAD_FAILED");
                raw = await response.arrayBuffer();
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
                const response = await fetch(config.soundfontURL);
                if (!response.ok) throw new Error(`WOLF_SOUNDFONT_HTTP_${response.status}`);
                raw = await response.arrayBuffer();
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
        } else if (message.type === "diagnostic") {
          try {
            console.warn(`[wolf-web] ${message.code || "DIAGNOSTIC"}:`, message.detail || "");
          } catch {}
          config.onDiagnostic?.({
            code: String(message.code || "DIAGNOSTIC"),
            detail: String(message.detail || ""),
          });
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
    disposeInput = attachInput(
      canvas,
      input => notify("input", {input}),
      onUserGesture,
      () => size,
      () => dialogs.isOpen(),
      () => pausedState || exited,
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
        ...(initialGamepad ? {initialGamepad} : {}),
      },
      transfer,
    );

    await ready;
    readyState = true;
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
      acknowledge: revision => {
        const rev = String(revision);
        if (status.revision === rev) {
          status = {...status, changed: false};
        }
        notify("acknowledge", {revision: rev});
      },
      screenshot: () => command("screenshot"),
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
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}

globalThis.retromWolf = Object.freeze({abi, create});
