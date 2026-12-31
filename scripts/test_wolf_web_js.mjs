import test from "node:test";
import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFile, readdir} from "node:fs/promises";
import {join} from "node:path";
import {gunzipSync} from "node:zlib";

import {
  DIAGNOSTIC_REPORT_SCHEMA_VERSION,
  abi,
  applyGamepadHaptics,
  create,
  createAudioUnlocker,
  createCanvasCursorController,
  createDiagnosticsHud,
  createPointerMoveCoalescer,
  createVirtualKeyOverlay,
  isOggTheoraBuffer,
  mapClientPointToLogical,
  mapStandardGamepad,
  matchesHudShortcut,
  mergeConnectedGamepads,
  parseHudShortcut,
  probeBrowserCapabilities,
  sanitizeDiagnosticReport,
} from "../platform/web/wolf.mjs";
import {createDialogController} from "../platform/web/dialogs.mjs";
import {
  SAB_STATE_ABORT,
  SAB_STATE_ERROR,
  SAB_STATE_IDLE,
  SAB_STATE_READY,
  SAB_STATE_REQUEST,
  SAB_STATE_WRITING,
  SAB_WRITING_GRACE_MS,
  createSabContentIo,
  packSabWord,
} from "../platform/web/worker/sab-content-io.mjs";
import {
  AUDIO_CHUNK_FRAMES,
  AUDIO_CTRL_ACK_GEN,
  AUDIO_CTRL_ACTIVE,
  AUDIO_CTRL_CONSUMED_GEN,
  AUDIO_CTRL_READ_POS,
  AUDIO_CTRL_RESET_BASE,
  AUDIO_CTRL_RESET_GEN,
  AUDIO_CTRL_UNDERRUNS,
  AUDIO_CTRL_WRITE_POS,
  AUDIO_ERROR_BACKOFF_MS,
  AUDIO_ERROR_DIAG_INTERVAL_MS,
  AUDIO_RING_FRAMES,
  AUDIO_SAB_BYTES,
  AUDIO_TARGET_FRAMES,
  createAudioRingPump,
} from "../platform/web/worker/audio-ring-pump.mjs";
import {
  PERF_WINDOW_FRAMES,
  TELEMETRY_PUSH_INTERVAL_MS,
  createWorkerTelemetry,
} from "../platform/web/worker/telemetry.mjs";
import {
  VIDEO_FRAME_DIAG_INTERVAL_MS,
  createHostCommandDispatcher,
} from "../platform/web/worker/host-command-dispatch.mjs";
import {
  applyViewportLayout,
  createLazyAssetBridge,
  negotiateRendererPreference,
  resolveBootViewport,
} from "../platform/web/worker/asset-bootstrap.mjs";
import {
  createAssetLoader,
  isCacheableHttpUrl,
  readResponseBytesWithProgress,
} from "../platform/web/host/asset-loader.mjs";
import {
  clampDevicePixelRatio,
  computeCanvasViewportLayout,
  createViewportManager,
} from "../platform/web/host/viewport-manager.mjs";

async function loadInlinedWorkerSource(urlString = "file:///wolf-worker.mjs") {
  const raw = await readFile(new URL("../platform/web/wolf-worker.mjs", import.meta.url), "utf8");
  const importRe = /^[ \t]*import\s*\{([^}]*)\}\s*from\s*(["'])(\.\/(?:worker|host)\/[A-Za-z0-9_-]+\.mjs)\2\s*;?[ \t]*$/gm;
  const exportDeclRe = /^[ \t]*export[ \t]+((?:async[ \t]+)?function\*?[ \t]+|const[ \t]+|let[ \t]+|var[ \t]+|class[ \t]+)([A-Za-z_$][A-Za-z0-9_$]*)\b/gm;
  const matches = [...raw.matchAll(importRe)];
  assert.ok(matches.length > 0, "wolf-worker.mjs must import split ./worker/*.mjs helpers");
  let out = raw;
  for (const m of matches) {
    const parts = m[1].split(",").map(s => s.trim());
    if (parts.length && parts[parts.length - 1] === "") parts.pop();
    const specifiers = parts.map(part => {
      const sm = /^([A-Za-z_$][A-Za-z0-9_$]*)(?:\s+as\s+([A-Za-z_$][A-Za-z0-9_$]*))?$/.exec(part);
      assert.ok(sm, `invalid import specifier: ${part}`);
      return [sm[1], sm[2] || sm[1]];
    });
    const rel = m[3];
    const helperSrc = await readFile(
      new URL(`../platform/web/${rel.slice(2)}`, import.meta.url),
      "utf8",
    );
    const stripped = helperSrc.replace(exportDeclRe, "$1$2");
    assert.equal(
      /^[ \t]*(?:import(?:\s|\{|\*|["'])|export(?:\s|\{|\*))/m.test(stripped),
      false,
      `unexpected residual module syntax in ${rel}`,
    );
    const returnNames = [...new Set(specifiers.map(([orig]) => orig))].join(", ");
    const destructure = specifiers.map(([orig, local]) => (orig === local ? orig : `${orig}: ${local}`)).join(", ");
    const block = `const {${destructure}} = (() => {\n${stripped.trimEnd()}\n  return {${returnNames}};\n})();`;
    out = out.replace(m[0], () => block);
  }
  assert.equal(
    /^[ \t]*(?:import(?:\s|\{|\*|["'])|export(?:\s|\{|\*))/m.test(out),
    false,
    "inlined wolf-worker.mjs must contain zero static import/export statements",
  );
  return out.replaceAll("import.meta.url", JSON.stringify(urlString));
}

function makePad({connected = true, pressed = [], values = {}, axes = [0, 0]} = {}) {
  const buttons = Array.from({length: 16}, (_, idx) => ({
    pressed: pressed.includes(idx),
    value: values[idx] ?? (pressed.includes(idx) ? 1 : 0),
  }));
  return {connected, buttons, axes};
}

function tarHeader(path, size) {
  const header = Buffer.alloc(512);
  const pathBytes = Buffer.from(path, "utf8");
  assert.ok(pathBytes.length <= 100);
  pathBytes.copy(header, 0);
  Buffer.from(`${(0o644).toString(8).padStart(7, "0")}\0`, "ascii").copy(header, 100);
  Buffer.from("0000000\0", "ascii").copy(header, 108);
  Buffer.from("0000000\0", "ascii").copy(header, 116);
  Buffer.from(`${size.toString(8).padStart(11, "0")}\0`, "ascii").copy(header, 124);
  Buffer.from("00000000000\0", "ascii").copy(header, 136);
  header.fill(0x20, 148, 156);
  header[156] = 0x30;
  Buffer.from("ustar\0", "ascii").copy(header, 257);
  Buffer.from("00", "ascii").copy(header, 263);
  const checksum = header.reduce((sum, b) => sum + b, 0);
  Buffer.from(`${checksum.toString(8).padStart(6, "0")}\0 `, "ascii").copy(header, 148);
  return header;
}

function readStrictDeterministicTarGz(gzBytes) {
  assert.equal(gzBytes[4], 0);
  assert.equal(gzBytes[5], 0);
  assert.equal(gzBytes[6], 0);
  assert.equal(gzBytes[7], 0);
  assert.equal(gzBytes[9], 255);
  const tar = gunzipSync(gzBytes);
  const entries = new Map();
  let offset = 0;
  let prev = null;
  while (offset + 512 <= tar.length) {
    const hdr = tar.subarray(offset, offset + 512);
    if (hdr.every(b => b === 0)) {
      const rem = tar.length - offset;
      assert.ok(rem >= 1024 && rem % 512 === 0);
      assert.ok(tar.subarray(offset).every(b => b === 0));
      break;
    }
    const nameEnd = hdr.indexOf(0);
    const name = hdr.subarray(0, nameEnd === -1 ? 100 : nameEnd).toString("utf8");
    const sizeEnd = hdr.subarray(124, 136).indexOf(0);
    const size = Number.parseInt(hdr.subarray(124, 124 + sizeEnd).toString("ascii").trim(), 8);
    assert.equal(Buffer.compare(tarHeader(name, size), hdr), 0, `strict header mismatch for ${name}`);
    if (prev !== null) {
      assert.ok(Buffer.compare(Buffer.from(prev), Buffer.from(name)) < 0, `unsorted tar entry ${name}`);
    }
    prev = name;
    const start = offset + 512;
    entries.set(name, Buffer.from(tar.subarray(start, start + size)));
    offset = start + size + ((512 - (size % 512)) % 512);
  }
  return entries;
}

test("wolf-host-v1 exports abi, create, and global registration", () => {
  assert.equal(abi, "wolf-host-v1");
  assert.equal(typeof create, "function");
  assert.equal(globalThis.retromWolf.abi, "wolf-host-v1");
  assert.equal(globalThis.retromWolf.create, create);
});

test("standard gamepad mapping is strictly single-button single-target with zero dual mapping", () => {
  assert.deepEqual(mapStandardGamepad(null), {connected: false, dpad: 0, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({connected: false, pressed: [0, 12]})), {
    connected: false,
    dpad: 0,
    buttons: 0,
  });

  // D-pad buttons 12..15 must ONLY set dpad mask bits 0..3 and NEVER set face/pad button bits!
  assert.deepEqual(mapStandardGamepad(makePad({pressed: [12]})), {connected: true, dpad: 0x01, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({pressed: [13]})), {connected: true, dpad: 0x02, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({pressed: [14]})), {connected: true, dpad: 0x04, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({pressed: [15]})), {connected: true, dpad: 0x08, buttons: 0});

  // Strictly single-button single-target bijection matching native DxLib XInput -> WOLF 301..=312:
  //   0..5 -> 301..306 (A, B, X, Y, LB, RB)
  //   6 -> 311 (LT), 7 -> 312 (RT), 8 -> 307 (Select/Back), 9 -> 308 (Start), 10 -> 309 (L3), 11 -> 310 (R3)
  const expectedWolfCode = [301, 302, 303, 304, 305, 306, 311, 312, 307, 308, 309, 310];
  const seenMasks = new Set();
  for (let i = 0; i < expectedWolfCode.length; i += 1) {
    const bit = expectedWolfCode[i] - 297;
    const expectedMask = 1 << bit;
    assert.deepEqual(mapStandardGamepad(makePad({pressed: [i]})), {
      connected: true,
      dpad: 0,
      buttons: expectedMask,
    });
    seenMasks.add(expectedMask);
  }
  assert.equal(seenMasks.size, 12, "all 12 standard buttons must map to 12 distinct WOLF bits");

  // Explicit regression assertions for Select/Start/L3/R3/LT/RT placement:
  assert.equal(mapStandardGamepad(makePad({pressed: [8]})).buttons, 1 << (307 - 297)); // Select -> 307
  assert.equal(mapStandardGamepad(makePad({pressed: [9]})).buttons, 1 << (308 - 297)); // Start  -> 308
  assert.equal(mapStandardGamepad(makePad({pressed: [10]})).buttons, 1 << (309 - 297)); // L3    -> 309
  assert.equal(mapStandardGamepad(makePad({pressed: [11]})).buttons, 1 << (310 - 297)); // R3    -> 310
  assert.equal(mapStandardGamepad(makePad({pressed: [6]})).buttons, 1 << (311 - 297)); // LT     -> 311
  assert.equal(mapStandardGamepad(makePad({pressed: [7]})).buttons, 1 << (312 - 297)); // RT     -> 312

  // Left stick respects deadzone (0.35) and drives dpad only.
  assert.deepEqual(mapStandardGamepad(makePad({axes: [0.2, -0.2]})), {connected: true, dpad: 0, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({axes: [0.8, -0.8]})), {
    connected: true,
    dpad: 0x01 | 0x08,
    buttons: 0,
  });

  // Analog triggers (L2=6 -> WOLF 311 bit 14, R2=7 -> WOLF 312 bit 15) register via value >= 0.5
  // even when the browser/HID driver leaves `pressed: false`.
  assert.deepEqual(mapStandardGamepad(makePad({values: {6: 0.49, 7: 0.25}})), {
    connected: true,
    dpad: 0,
    buttons: 0,
  });
  assert.deepEqual(mapStandardGamepad(makePad({values: {6: 0.5, 7: 0.85}})), {
    connected: true,
    dpad: 0,
    buttons: (1 << 14) | (1 << 15),
  });
});

test("mergeConnectedGamepads merges all connected slots instead of stopping at idle slot 0", () => {
  assert.deepEqual(mergeConnectedGamepads(null), {connected: false, dpad: 0, buttons: 0});
  assert.deepEqual(mergeConnectedGamepads([null, makePad({connected: false, pressed: [0]})]), {
    connected: false,
    dpad: 0,
    buttons: 0,
  });

  // Idle/dummy HID pad in slot 0 must not mask an active pad in slot 1 (A=301 bit 4, RT=312 bit 15).
  const idleSlot0 = makePad({connected: true});
  const activeSlot1 = makePad({connected: true, pressed: [0, 14], values: {7: 0.9}});
  assert.deepEqual(mergeConnectedGamepads([idleSlot0, activeSlot1]), {
    connected: true,
    dpad: 0x04,
    buttons: (1 << 4) | (1 << 15),
  });

  // Multiple connected pads OR cleanly while skipping disconnected/null entries.
  const padA = makePad({connected: true, pressed: [1, 8, 12]}); // B=302 (bit 5), Select=307 (bit 10)
  const disconnected = makePad({connected: false, pressed: [2, 13]});
  const padB = makePad({connected: true, pressed: [3, 9, 15]}); // Y=304 (bit 7), Start=308 (bit 11)
  assert.deepEqual(mergeConnectedGamepads([null, padA, disconnected, padB]), {
    connected: true,
    dpad: 0x01 | 0x08,
    buttons: (1 << 5) | (1 << 7) | (1 << 10) | (1 << 11),
  });
});

test("mapClientPointToLogical handles fill, letterboxed/pillarboxed object-fit:contain, cover, border/padding, and transforms", () => {
  // Fill scaling
  assert.deepEqual(
    mapClientPointToLogical(740, 530, {left: 100, top: 50, width: 1280, height: 960}, {width: 640, height: 480}),
    {x: 320, y: 240, inside: true},
  );

  // Pillarboxed 4:3 (640x480) inside 16:9 (1280x720) with object-fit:contain -> drawn 960x720 @ x=[160..1120)
  const contain = {objectFit: "contain", objectPosition: "50% 50%"};
  const wideRect = {left: 0, top: 0, width: 1280, height: 720};
  assert.equal(mapClientPointToLogical(80, 360, wideRect, {width: 640, height: 480}, contain).inside, false);
  assert.equal(mapClientPointToLogical(1200, 360, wideRect, {width: 640, height: 480}, contain).inside, false);
  assert.deepEqual(mapClientPointToLogical(160, 0, wideRect, {width: 640, height: 480}, contain), {
    x: 0,
    y: 0,
    inside: true,
  });
  assert.deepEqual(mapClientPointToLogical(640, 360, wideRect, {width: 640, height: 480}, contain), {
    x: 320,
    y: 240,
    inside: true,
  });

  // Letterboxed 16:9 (1280x720) inside 1:1 (800x800) -> drawn 800x450 @ y=[195..645)
  const squareRect = {left: 10, top: 20, width: 800, height: 800};
  assert.equal(mapClientPointToLogical(410, 100, squareRect, {width: 1280, height: 720}, contain).inside, false);
  assert.deepEqual(mapClientPointToLogical(410, 420, squareRect, {width: 1280, height: 720}, contain), {
    x: 640,
    y: 360,
    inside: true,
  });

  // Border + padding + 2x CSS transform
  const styled = {
    borderLeftWidth: "10px",
    borderRightWidth: "10px",
    borderTopWidth: "10px",
    borderBottomWidth: "10px",
    paddingLeft: "10px",
    paddingRight: "10px",
    paddingTop: "10px",
    paddingBottom: "10px",
    objectFit: "fill",
  };
  assert.equal(
    mapClientPointToLogical(20, 20, {left: 0, top: 0, width: 680, height: 520}, {width: 300, height: 220}, styled, {
      width: 340,
      height: 260,
    }).inside,
    false,
  );
  assert.deepEqual(
    mapClientPointToLogical(340, 260, {left: 0, top: 0, width: 680, height: 520}, {width: 300, height: 220}, styled, {
      width: 340,
      height: 260,
    }),
    {x: 150, y: 110, inside: true},
  );

  // Retrom frame-surface.ts letterboxed/pillarboxed absolute positioning across 1024x576, 640x480, 320x240
  const retrom1024 = {left: 0, top: 40, width: 1280, height: 720}; // 16:9 inside 1280x800
  assert.deepEqual(mapClientPointToLogical(256, 200, retrom1024, {width: 1024, height: 576}), {
    x: 204.8,
    y: 128,
    inside: true,
  });
  assert.deepEqual(mapClientPointToLogical(640, 400, retrom1024, {width: 1024, height: 576}), {
    x: 512,
    y: 288,
    inside: true,
  });
  assert.deepEqual(mapClientPointToLogical(1024, 600, retrom1024, {width: 1024, height: 576}), {
    x: 819.2,
    y: 448,
    inside: true,
  });
  assert.equal(mapClientPointToLogical(640, 20, retrom1024, {width: 1024, height: 576}).inside, false);

  const retrom640 = {left: 160, top: 0, width: 960, height: 720}; // 4:3 inside 1280x720
  assert.deepEqual(mapClientPointToLogical(640, 360, retrom640, {width: 640, height: 480}), {
    x: 320,
    y: 240,
    inside: true,
  });
  assert.deepEqual(mapClientPointToLogical(640, 360, retrom640, {width: 320, height: 240}), {
    x: 160,
    y: 120,
    inside: true,
  });
});

test("createPointerMoveCoalescer collapses high-frequency moves to 1 per rAF and cancels cleanly on discrete events", () => {
  const scheduled = new Map();
  let nextId = 1;
  const fakeWin = {
    requestAnimationFrame(cb) {
      const id = nextId++;
      scheduled.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      scheduled.delete(id);
    },
  };
  const flushed = [];
  const coalescer = createPointerMoveCoalescer(fakeWin, sample => flushed.push(sample));

  // 20 rapid pointermove events within a single frame -> only 1 rAF scheduled, latest sample delivered
  for (let i = 1; i <= 20; i += 1) {
    coalescer.schedule({clientX: i * 10, clientY: i * 5, buttons: 0});
  }
  assert.equal(scheduled.size, 1);
  assert.equal(flushed.length, 0);
  for (const cb of [...scheduled.values()]) cb();
  scheduled.clear();
  assert.deepEqual(flushed, [{clientX: 200, clientY: 100, buttons: 0}]);

  // Discrete pointerdown/pointerup calls cancel() so stale pending hover cannot clobber the click
  coalescer.schedule({clientX: 50, clientY: 60, buttons: 0});
  assert.equal(scheduled.size, 1);
  coalescer.cancel();
  assert.equal(scheduled.size, 0);
  assert.equal(flushed.length, 1);

  // Without requestAnimationFrame, samples flush synchronously
  const syncFlushed = [];
  const syncCoalescer = createPointerMoveCoalescer({}, sample => syncFlushed.push(sample));
  syncCoalescer.schedule({clientX: 12, clientY: 34, buttons: 1});
  assert.deepEqual(syncFlushed, [{clientX: 12, clientY: 34, buttons: 1}]);
});

test("createCanvasCursorController honors Sys[74] visibility and restores cursor on modal, pause, and close", () => {
  const canvas = {style: {cursor: ""}};
  const ctrl = createCanvasCursorController(canvas);
  assert.equal(canvas.style.cursor, "");
  assert.equal(ctrl.isHidden(), false);

  // Game sets Sys[74] = 0 -> hides OS cursor
  ctrl.setGameVisible(false);
  assert.equal(canvas.style.cursor, "none");
  assert.equal(ctrl.isHidden(), true);

  // Modal text-input dialog opens -> OS cursor restored, then re-hidden on close
  ctrl.setModalOpen(true);
  assert.equal(canvas.style.cursor, "");
  assert.equal(ctrl.isHidden(), false);
  ctrl.setModalOpen(false);
  assert.equal(canvas.style.cursor, "none");

  // Pause -> OS cursor restored, resume -> re-hidden
  ctrl.setPaused(true);
  assert.equal(canvas.style.cursor, "");
  ctrl.setPaused(false);
  assert.equal(canvas.style.cursor, "none");

  // Session close -> permanently restored
  ctrl.restore();
  assert.equal(canvas.style.cursor, "");
  assert.equal(ctrl.isHidden(), false);

  // Game sets Sys[74] = 1 -> OS cursor visible
  ctrl.setGameVisible(false);
  ctrl.setGameVisible(true);
  assert.equal(canvas.style.cursor, "");
});

async function withMockHostEnv(workerBehavior, fn) {
  const prev = {
    crossOriginIsolated: globalThis.crossOriginIsolated,
    Worker: globalThis.Worker,
    OffscreenCanvas: globalThis.OffscreenCanvas,
    AudioContext: globalThis.AudioContext,
    AudioWorkletNode: globalThis.AudioWorkletNode,
    fetch: globalThis.fetch,
  };
  const postedToWorker = [];
  let fetchCalls = 0;

  class MockOffscreenCanvas {}
  class MockWorker {
    constructor(url, opts) {
      this.url = url;
      this.opts = opts;
      this.onmessage = null;
      this.onerror = null;
      this.terminated = false;
      this._listeners = new Map();
    }
    addEventListener(type, fn) {
      if (!this._listeners.has(type)) this._listeners.set(type, new Set());
      this._listeners.get(type).add(fn);
    }
    removeEventListener(type, fn) {
      this._listeners.get(type)?.delete(fn);
    }
    emit(data) {
      if (!this.terminated) {
        const event = {data};
        this.onmessage?.(event);
        for (const fn of [...(this._listeners.get("message") || [])]) fn(event);
      }
    }
    postMessage(msg, transfer) {
      postedToWorker.push({worker: this, msg, transfer});
      queueMicrotask(() => workerBehavior(this, msg));
    }
    terminate() {
      this.terminated = true;
    }
  }
  class MockAudioContext {
    constructor() {
      this.sampleRate = 48000;
      this.destination = {};
      this.audioWorklet = {addModule: async () => {}};
    }
    createGain() {
      return {gain: {value: 1}, connect() {}, disconnect() {}};
    }
    async resume() {}
    async suspend() {}
    async close() {}
  }
  class MockAudioWorkletNode {
    constructor() {
      this.port = {postMessage() {}};
    }
    connect() {}
    disconnect() {}
  }

  Object.defineProperty(globalThis, "crossOriginIsolated", {value: true, configurable: true});
  globalThis.Worker = MockWorker;
  globalThis.OffscreenCanvas = MockOffscreenCanvas;
  globalThis.AudioContext = MockAudioContext;
  globalThis.AudioWorkletNode = MockAudioWorkletNode;
  globalThis.fetch = async url => {
    fetchCalls += 1;
    return {
      ok: true,
      status: 200,
      async arrayBuffer() {
        return Uint8Array.of(0x00, 0x01, 0x00, 0x00, url.length & 0xff).buffer;
      },
    };
  };

  const makeCanvas = () => {
    const mockWin = {addEventListener() {}, removeEventListener() {}};
    const mockDoc = {defaultView: mockWin, addEventListener() {}, removeEventListener() {}, hidden: false};
    return {
      width: 640,
      height: 480,
      tabIndex: 0,
      ownerDocument: mockDoc,
      style: {aspectRatio: "", cursor: ""},
      addEventListener() {},
      removeEventListener() {},
      focus() {},
      transferControlToOffscreen: () => new MockOffscreenCanvas(),
    };
  };

  try {
    return await fn({
      makeCanvas,
      postedToWorker,
      getFetchCalls: () => fetchCalls,
    });
  } finally {
    if (prev.crossOriginIsolated === undefined) delete globalThis.crossOriginIsolated;
    else Object.defineProperty(globalThis, "crossOriginIsolated", {value: prev.crossOriginIsolated, configurable: true});
    globalThis.Worker = prev.Worker;
    globalThis.OffscreenCanvas = prev.OffscreenCanvas;
    globalThis.AudioContext = prev.AudioContext;
    globalThis.AudioWorkletNode = prev.AudioWorkletNode;
    globalThis.fetch = prev.fetch;
  }
}

test("wolf.mjs lazy-loads fallback font.ttf via loadFont without eager boot download", async () => {
  let loadFontCalls = 0;
  let workerRef = null;
  await withMockHostEnv(
    (worker, msg) => {
      workerRef = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      } else if (msg.type === "font") {
        worker.emit({type: "font-loaded"});
      }
    },
    async ({makeCanvas, postedToWorker, getFetchCalls}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        loadFont: async () => {
          loadFontCalls += 1;
          return Uint8Array.of(0x00, 0x01, 0x00, 0x00);
        },
      });
      try {
        const startMsg = postedToWorker.find(e => e.msg.type === "start")?.msg;
        assert.equal(startMsg.canLoadFont, true);
        assert.equal(startMsg.font, undefined, "start must never carry eagerly downloaded font.ttf");
        assert.equal(loadFontCalls, 0, "bundled-font boot must download 0 bytes for font.ttf");
        assert.equal(getFetchCalls(), 0);
        assert.equal(session.fontLoaded(), true);
        assert.equal(session.fallbackFontLoaded(), false);

        // Background glyph miss triggers need-font once and flips fallbackFontLoaded().
        workerRef.emit({type: "need-font"});
        workerRef.emit({type: "need-font"});
        await new Promise(r => setTimeout(r, 10));
        assert.equal(loadFontCalls, 1);
        assert.equal(session.fontLoaded(), true);
        assert.equal(session.fallbackFontLoaded(), true);
      } finally {
        await session.close();
      }
    },
  );
});

test("wolf.mjs handles synchronous pre-boot need-font round-trip and legacy fontURL lazily", async () => {
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        assert.equal(msg.canLoadFont, true);
        assert.equal(msg.font, undefined);
        // Simulate classic game with 0 bundled fonts requesting font.ttf BEFORE boot_game.
        worker.emit({type: "need-font"});
      } else if (msg.type === "font") {
        assert.ok(msg.buffer instanceof ArrayBuffer && msg.buffer.byteLength > 0);
        worker.emit({type: "font-loaded"});
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: true,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas, getFetchCalls}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        fontURL: "http://example.test/font.ttf",
      });
      try {
        assert.equal(getFetchCalls(), 1, "legacy fontURL must fetch once on need-font");
        assert.equal(session.fontLoaded(), true);
        assert.equal(session.fallbackFontLoaded(), true);
      } finally {
        await session.close();
      }
    },
  );
});

test("wolf.mjs posts font-error when loadFont fails so synchronous pre-boot waiter never hangs", async () => {
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        worker.emit({type: "need-font"});
      } else if (msg.type === "font-error") {
        worker.emit({type: "failure", error: msg.error});
      }
    },
    async ({makeCanvas}) => {
      await assert.rejects(
        create({
          canvas: makeCanvas(),
          files: [],
          readFile: async () => new Uint8Array(),
          loadFont: async () => {
            throw new Error("WOLF_FONT_NETWORK_DOWN");
          },
        }),
        /WOLF_FONT_NETWORK_DOWN/,
      );
    },
  );
});

test("isOggTheoraBuffer detects Ogg Theora magic bytes and .ogv extension without false positives", () => {
  const oggTheora = new Uint8Array(48);
  oggTheora.set([0x4f, 0x67, 0x67, 0x53], 0); // OggS
  oggTheora.set([0x80, 0x74, 0x68, 0x65, 0x6f, 0x72, 0x61], 28); // \x80theora
  assert.equal(isOggTheoraBuffer("Movie/video.bin", oggTheora.buffer), true);
  assert.equal(isOggTheoraBuffer("Video/title_loop.OGV", new ArrayBuffer(8)), true);

  const mp4 = new Uint8Array([0, 0, 0, 0x18, 0x66, 0x74, 0x79, 0x70]);
  assert.equal(isOggTheoraBuffer("Movie/intro.mp4", mp4.buffer), false);
  assert.equal(isOggTheoraBuffer("Movie/intro.webm", new ArrayBuffer(16)), false);
});

test("wolf.mjs lazy-loads wolf-ogv.wasm only on first .ogv open, forwards frames/controls, and cleans up", async () => {
  let loadOgvCalls = 0;
  let mainWorker = null;
  let ogvWorker = null;
  const ogvMessages = [];
  const mainVideoFrames = [];

  await withMockHostEnv(
    (worker, msg) => {
      if (worker.opts?.name === "Retrom WOLF OGV") {
        ogvWorker = worker;
        ogvMessages.push(msg);
        if (msg.type === "init") {
          worker.emit({type: "ready"});
        } else if (msg.type === "open") {
          worker.emit({
            type: "opened",
            pictureId: msg.pictureId,
            width: 32,
            height: 24,
            fps: 30,
            durationMs: 1000,
            hasAudio: false,
            audioSampleRate: 0,
            generation: 1,
          });
          const rgba = new Uint8Array(32 * 24 * 4).fill(0xff);
          worker.emit({
            type: "frame",
            pictureId: msg.pictureId,
            width: 32,
            height: 24,
            ptsMs: 0,
            buffer: rgba.buffer,
          });
        }
        return;
      }
      mainWorker = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      } else if (msg.type === "video-frame") {
        mainVideoFrames.push({
          pictureId: msg.pictureId,
          width: msg.width,
          height: msg.height,
          bytes: msg.buffer.byteLength,
        });
      }
    },
    async ({makeCanvas}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        loadOgvDecoder: async () => {
          loadOgvCalls += 1;
          return Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00);
        },
      });
      try {
        // Non-OGV boot must NOT load wolf-ogv.wasm or spawn an OGV worker.
        assert.equal(loadOgvCalls, 0);
        assert.equal(ogvWorker, null);
        assert.equal(session.ogvDecoderLoaded(), false);

        // Emit video-open with Ogg Theora magic -> triggers lazy load + frame delivery.
        const oggTheora = new Uint8Array(48);
        oggTheora.set([0x4f, 0x67, 0x67, 0x53], 0);
        oggTheora.set([0x80, 0x74, 0x68, 0x65, 0x6f, 0x72, 0x61], 28);
        mainWorker.emit({
          type: "video-open",
          pictureId: 7,
          path: "Video/title_loop.ogv",
          looping: true,
          vmTimeMs: 1200,
          buffer: oggTheora.buffer,
        });
        await new Promise(r => setTimeout(r, 20));
        assert.equal(loadOgvCalls, 1);
        assert.equal(session.ogvDecoderLoaded(), true);
        assert.ok(ogvWorker !== null);
        assert.ok(ogvMessages.some(m => m.type === "open" && m.pictureId === 7 && m.vmTimeMs === 1200));
        assert.deepEqual(mainVideoFrames, [{pictureId: 7, width: 32, height: 24, bytes: 32 * 24 * 4}]);

        // Status vmTimeMs forwards vm-clock to ogvWorker while OGV is active.
        mainWorker.emit({type: "status", frames: 90, vmTimeMs: 1500, progress: false, revision: "0", changed: false});
        await new Promise(r => setTimeout(r, 10));
        assert.ok(ogvMessages.some(m => m.type === "vm-clock" && m.vmTimeMs === 1500));

        // Controls forward cleanly to ogvWorker.
        mainWorker.emit({type: "video-speed", pictureId: 7, speedPct: 150});
        mainWorker.emit({type: "video-seek-ms", pictureId: 7, timeMs: 500});
        mainWorker.emit({type: "video-pause", pictureId: 7, paused: true});
        mainWorker.emit({type: "video-close", pictureId: 7});
        await new Promise(r => setTimeout(r, 10));
        assert.ok(ogvMessages.some(m => m.type === "set-speed" && m.pictureId === 7 && m.playbackRate === 1.5));
        assert.ok(ogvMessages.some(m => m.type === "seek" && m.pictureId === 7 && m.timeMs === 500));
        assert.ok(ogvMessages.some(m => m.type === "set-paused" && m.pictureId === 7 && m.paused === true));
        assert.ok(ogvMessages.some(m => m.type === "close" && m.pictureId === 7));
        // After closing OGV, further status vmTimeMs must NOT spam ogvWorker.
        const countAfterClose = ogvMessages.length;
        mainWorker.emit({type: "status", frames: 120, vmTimeMs: 2000, progress: false, revision: "0", changed: false});
        assert.equal(ogvMessages.length, countAfterClose);
      } finally {
        await session.close();
      }
      assert.equal(ogvWorker.terminated, true, "session.close() must terminate lazy OGV worker");
    },
  );
});

test("issue #110: audio unlock rejection stays non-fatal, keeps session running muted, and retries on next gesture", async () => {
  let resumeAttempts = 0;
  let audioState = "suspended";
  const warnings = [];
  let unlockedCount = 0;
  const unlocker = createAudioUnlocker(
    {
      state: () => audioState,
      async resume() {
        resumeAttempts += 1;
        if (resumeAttempts === 1) {
          throw new Error("NotAllowedError: play blocked");
        }
        audioState = "running";
      },
    },
    () => {
      unlockedCount += 1;
    },
    err => warnings.push(String(err.message || err)),
  );

  assert.equal(await unlocker.tryUnlock(), false);
  assert.equal(warnings.length, 1);
  assert.equal(unlockedCount, 0);
  assert.equal(await unlocker.tryUnlock(), true);
  assert.equal(unlockedCount, 1);
  assert.equal(resumeAttempts, 2);

  // End-to-end create() verification: rejecting AudioContext.resume() on pointerdown must NOT
  // invoke onFailure or terminate the worker!
  let failureCount = 0;
  let mainWorker = null;
  const canvasListeners = new Map();
  await withMockHostEnv(
    (worker, msg) => {
      mainWorker = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const OrigAudio = globalThis.AudioContext;
      globalThis.AudioContext = class RejectingAudioContext extends OrigAudio {
        constructor() {
          super();
          this.state = "suspended";
        }
        async resume() {
          throw new Error("NotAllowedError: user activation required");
        }
      };
      const canvas = makeCanvas();
      canvas.style.touchAction = "manipulation";
      canvas.getBoundingClientRect = () => ({left: 0, top: 0, width: 640, height: 480});
      canvas.addEventListener = (name, fn) => {
        if (!canvasListeners.has(name)) canvasListeners.set(name, []);
        canvasListeners.get(name).push(fn);
      };
      canvas.removeEventListener = (name, fn) => {
        const list = canvasListeners.get(name);
        if (list) canvasListeners.set(name, list.filter(f => f !== fn));
      };

      const session = await create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
        onFailure: () => {
          failureCount += 1;
        },
      });
      try {
        // #109: canvas.style.touchAction is forced to "none" while attached.
        assert.equal(canvas.style.touchAction, "none");

        // Trigger touch pointerdown (also fires gesture -> audio.resume() rejects!).
        for (const fn of canvasListeners.get("pointerdown") || []) {
          fn({
            pointerType: "touch",
            pointerId: 5,
            clientX: 320,
            clientY: 240,
            buttons: 1,
            button: 0,
            isTrusted: false,
            preventDefault() {},
          });
        }
        await new Promise(r => setTimeout(r, 15));
        assert.equal(failureCount, 0, "audio unlock rejection must NEVER trigger onFailure");
        assert.equal(mainWorker.terminated, false, "audio unlock rejection must NOT close worker");

        const touchMsg = postedToWorker.find(
          p => p.msg.type === "input" && p.msg.input?.kind === "touches",
        );
        assert.ok(touchMsg, "touch pointerdown must emit touches input message");
        assert.deepEqual([...touchMsg.msg.input.packed], [5, 320, 240]);

        // Release finger -> empty touch array sent.
        for (const fn of canvasListeners.get("pointerup") || []) {
          fn({
            pointerType: "touch",
            pointerId: 5,
            clientX: 320,
            clientY: 240,
            buttons: 0,
            button: 0,
          });
        }
        const touchMsgs = postedToWorker.filter(
          p => p.msg.type === "input" && p.msg.input?.kind === "touches",
        );
        assert.equal(touchMsgs.at(-1).msg.input.packed.length, 0);
      } finally {
        await session.close();
      }
      assert.equal(canvas.style.touchAction, "manipulation", "touchAction restored on close");
    },
  );
});

test("issue #109: virtual key overlay mounts only when enabled/touch, skips Retrom gamepad, and emits DIK keys", () => {
  function makeMiniDom({hasRetromGamepad = false, maxTouchPoints = 0} = {}) {
    const children = [];
    const makeEl = tag => {
      const el = {
        tagName: tag.toUpperCase(),
        style: {},
        attrs: {},
        children: [],
        parentNode: null,
        listeners: new Map(),
        setAttribute(k, v) {
          this.attrs[k] = v;
        },
        append(...nodes) {
          for (const n of nodes) {
            n.parentNode = this;
            this.children.push(n);
          }
        },
        remove() {
          if (this.parentNode) {
            const idx = this.parentNode.children.indexOf(this);
            if (idx >= 0) this.parentNode.children.splice(idx, 1);
            this.parentNode = null;
          }
        },
        addEventListener(name, fn) {
          if (!this.listeners.has(name)) this.listeners.set(name, []);
          this.listeners.get(name).push(fn);
        },
        removeEventListener(name, fn) {
          const list = this.listeners.get(name);
          if (list) this.listeners.set(name, list.filter(f => f !== fn));
        },
      };
      return el;
    };
    const body = makeEl("body");
    const doc = {
      body,
      defaultView: {navigator: {maxTouchPoints}},
      createElement: makeEl,
      querySelector: sel => (hasRetromGamepad && sel === "[data-retrom-touch-gamepad]" ? {} : null),
    };
    return {canvas: {ownerDocument: doc}, body, children};
  }

  // Desktop without touch (auto) -> does NOT mount
  const desktop = makeMiniDom({maxTouchPoints: 0});
  assert.equal(createVirtualKeyOverlay(desktop.canvas, () => {}, () => {}, "auto").isMounted(), false);

  // Touch device inside Retrom host with [data-retrom-touch-gamepad] -> does NOT duplicate
  const retromHost = makeMiniDom({hasRetromGamepad: true, maxTouchPoints: 5});
  assert.equal(createVirtualKeyOverlay(retromHost.canvas, () => {}, () => {}, "auto").isMounted(), false);

  // Explicitly disabled (Retrom adapter virtualKeys: false) -> does NOT mount
  const disabled = makeMiniDom({maxTouchPoints: 5});
  assert.equal(createVirtualKeyOverlay(disabled.canvas, () => {}, () => {}, false).isMounted(), false);

  // Standalone touch device -> mounts, presses & releases Z (0x2C), cleans up on dispose
  const mobile = makeMiniDom({maxTouchPoints: 5});
  const sent = [];
  let gestures = 0;
  const overlay = createVirtualKeyOverlay(
    mobile.canvas,
    msg => sent.push(msg),
    () => {
      gestures += 1;
    },
    "auto",
  );
  assert.equal(overlay.isMounted(), true);
  const root = mobile.body.children[0];
  const padLayer = root.children[0];
  const actions = padLayer.children[1];
  const zBtn = actions.children[0];
  assert.equal(zBtn.attrs["data-wolf-vkey"], String(0x2c));
  for (const fn of zBtn.listeners.get("pointerdown")) {
    fn({pointerId: 11, preventDefault() {}, stopPropagation() {}});
  }
  assert.equal(gestures, 1);
  assert.deepEqual(sent.at(-1), {kind: "key", code: 0x2c, down: true});
  for (const fn of zBtn.listeners.get("pointerup")) {
    fn({pointerId: 11});
  }
  assert.deepEqual(sent.at(-1), {kind: "key", code: 0x2c, down: false});
  overlay.dispose();
  assert.equal(overlay.isMounted(), false);
  assert.equal(mobile.body.children.length, 0);
});

test("P0-1: ogv-worker uses handle-based staging ABI, frees on bounds failure, and reports audio decode errors", async () => {
  const vm = await import("node:vm");
  const workerSrc = await readFile(
    new URL("../platform/web/ogv-worker.mjs", import.meta.url),
    "utf8",
  );
  const posted = [];
  const mem = new WebAssembly.Memory({initial: 1});
  const freedBufs = [];
  let mode = "bounds-fail";
  const mockExports = {
    memory: mem,
    ogv_last_error_ptr: () => 0,
    ogv_last_error_len: () => 0,
    ogv_buf_alloc: len => (mode === "oom" ? 0 : len > 0 ? 7 : 0),
    ogv_buf_ptr: id => (id === 7 ? (mode === "bounds-fail" ? mem.buffer.byteLength - 4 : 64) : 0),
    ogv_buf_len: id => (id === 7 ? 32 : 0),
    ogv_buf_free: id => freedBufs.push(id),
    ogv_open_buf: () => 11,
    ogv_close: () => {},
    ogv_width: () => 16,
    ogv_height: () => 16,
    ogv_fps_num: () => 30,
    ogv_fps_den: () => 1,
    ogv_duration_ms: () => 1000,
    ogv_has_audio: () => 1,
    ogv_audio_sample_rate: () => 48000,
    ogv_decode_video_frame: () => 0,
    ogv_next_video_pts_ms: () => 0,
    ogv_decode_audio: () => -1,
  };
  const sandbox = {
    TextDecoder,
    Uint8Array,
    Float32Array,
    Map,
    Number,
    Math,
    performance,
    setTimeout,
    clearTimeout,
    WebAssembly: {
      instantiate: async () => ({instance: {exports: mockExports}}),
    },
    postMessage: msg => posted.push(msg),
    onmessage: null,
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);

  await sandbox.onmessage({data: {type: "init", wasmBytes: new Uint8Array([0, 97, 115, 109]).buffer}});
  assert.equal(posted.at(-1).type, "ready");

  // 1) Bounds check fails -> must post OGV_BUFFER_BOUNDS and free staging handle via finally.
  mode = "bounds-fail";
  await sandbox.onmessage({
    data: {type: "open", pictureId: 1, path: "a.ogv", buffer: new Uint8Array(32).buffer},
  });
  assert.equal(posted.at(-1).code, "OGV_BUFFER_BOUNDS");
  assert.deepEqual(freedBufs, [7]);

  // 2) OOM returns handle 0 -> posts OGV_OOM without calling ogv_buf_free(0).
  mode = "oom";
  await sandbox.onmessage({
    data: {type: "open", pictureId: 2, path: "b.ogv", buffer: new Uint8Array(32).buffer},
  });
  assert.equal(posted.at(-1).code, "OGV_OOM");
  assert.deepEqual(freedBufs, [7]);

  // 3) Valid open + audio decode error (< 0) -> reports OGV_AUDIO_DECODE_FAILED + audio-eof.
  mode = "ok";
  await sandbox.onmessage({
    data: {type: "open", pictureId: 3, path: "c.ogv", buffer: new Uint8Array(32).buffer},
  });
  await sandbox.onmessage({
    data: {type: "audio-pull", pictureId: 3, generation: 1, maxFrames: 1024},
  });
  assert.ok(posted.some(m => m.type === "error" && m.pictureId === 3 && m.code === "OGV_AUDIO_DECODE_FAILED"));
  assert.ok(posted.some(m => m.type === "audio-eof" && m.pictureId === 3 && m.generation === 1));
});

test("P0-2: SAB read timeout and late response/rejection never corrupt new request or kill session", async () => {
  const SAB_STATE_IDLE = 0;
  const SAB_STATE_REQUEST = 1;
  const SAB_STATE_READY = 2;
  const SAB_STATE_WRITING = 3;
  const pack = (id, state) => ((id & 0x0fffffff) << 3) | (state & 0x7);

  let sharedBuf = null;
  let workerRef = null;
  let failures = 0;
  let resolveReq1 = null;
  let rejectReq1 = null;
  let resolveReq2 = null;
  let callIndex = 0;

  await withMockHostEnv(
    (worker, msg) => {
      workerRef = worker;
      if (msg.type === "start") {
        sharedBuf = msg.shared;
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [{path: "Data.wolf", sizeBytes: 128}],
        readFile: (_path, _offset, len) => {
          callIndex += 1;
          if (callIndex === 1) {
            return new Promise((res, rej) => {
              resolveReq1 = res;
              rejectReq1 = rej;
            });
          }
          return new Promise(res => {
            resolveReq2 = () => res(new Uint8Array(len).fill(0x22));
          });
        },
        onFailure: () => {
          failures += 1;
        },
      });
      try {
        const sabState = new Int32Array(sharedBuf, 0, 4);
        const sabData = new Uint8Array(sharedBuf, 16);

        // 1) Worker issues reqId=1, then times out via CAS(REQUEST -> IDLE), then issues reqId=2.
        Atomics.store(sabState, 2, 1);
        Atomics.store(sabState, 0, pack(1, SAB_STATE_REQUEST));
        workerRef.emit({type: "read", file: 0, offset: 0, length: 8, requestId: 1});
        await new Promise(r => setTimeout(r, 10));
        // Simulate worker timeout cancelling req 1 and starting req 2
        assert.equal(Atomics.compareExchange(sabState, 0, pack(1, SAB_STATE_REQUEST), SAB_STATE_IDLE), pack(1, SAB_STATE_REQUEST));
        Atomics.store(sabState, 2, 2);
        Atomics.store(sabState, 0, pack(2, SAB_STATE_REQUEST));
        workerRef.emit({type: "read", file: 0, offset: 8, length: 8, requestId: 2});
        await new Promise(r => setTimeout(r, 10));

        // Late resolution of req 1 must NOT write 0x11 into sabData or disturb req 2!
        resolveReq1(new Uint8Array(8).fill(0x11));
        await new Promise(r => setTimeout(r, 15));
        assert.equal(Atomics.load(sabState, 0), pack(2, SAB_STATE_REQUEST));
        assert.equal(sabData[0], 0);
        assert.equal(failures, 0);

        // Now req 2 resolves cleanly with 0x22.
        resolveReq2();
        await new Promise(r => setTimeout(r, 15));
        assert.equal(Atomics.load(sabState, 0), pack(2, SAB_STATE_READY));
        assert.equal(Atomics.load(sabState, 1), 8);
        assert.equal(sabData[0], 0x22);
        assert.equal(failures, 0);

        // 2) Late REJECTION of a timed-out request must NOT trigger onFailure or clobber new request.
        callIndex = 0;
        Atomics.store(sabState, 2, 3);
        Atomics.store(sabState, 0, pack(3, SAB_STATE_REQUEST));
        workerRef.emit({type: "read", file: 0, offset: 0, length: 8, requestId: 3});
        await new Promise(r => setTimeout(r, 10));
        assert.equal(Atomics.compareExchange(sabState, 0, pack(3, SAB_STATE_REQUEST), SAB_STATE_IDLE), pack(3, SAB_STATE_REQUEST));
        Atomics.store(sabState, 2, 4);
        Atomics.store(sabState, 0, pack(4, SAB_STATE_REQUEST));
        rejectReq1(new Error("late network timeout"));
        await new Promise(r => setTimeout(r, 15));
        assert.equal(failures, 0, "stale rejection must never kill session");
        assert.equal(Atomics.load(sabState, 0), pack(4, SAB_STATE_REQUEST));

        // Ensure WRITING constant matches protocol expectation
        assert.equal(pack(4, SAB_STATE_WRITING), (4 << 3) | 3);
      } finally {
        await session.close();
      }
    },
  );
});

test("P0-2: AudioWorklet 64 KiB SAB SPSC ring wraps cleanly, ignores dropped wakes, and fences reset", async () => {
  const vm = await import("node:vm");
  const workletSrc = await readFile(
    new URL("../platform/web/audio-worklet.mjs", import.meta.url),
    "utf8",
  );
  let RegisteredCtor = null;
  class BaseAudioWorkletProcessor {
    constructor() {
      this.port = {onmessage: null, postMessage() {}};
    }
  }
  const sandbox = {
    AudioWorkletProcessor: BaseAudioWorkletProcessor,
    SharedArrayBuffer,
    Int32Array,
    Float32Array,
    Atomics,
    registerProcessor: (_name, ctor) => {
      RegisteredCtor = ctor;
    },
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workletSrc, sandbox);
  assert.ok(RegisteredCtor, "wolf-output processor must register");

  const proc = new RegisteredCtor();
  const sab = new SharedArrayBuffer(64 * 1024);
  const ctrl = new Int32Array(sab, 0, 16);
  const ring = new Float32Array(sab, 64, 8184 * 2);
  Atomics.store(ctrl, 5, 1); // ACTIVE = 1

  let wakes = 0;
  const feedPort = {postMessage: () => { wakes += 1; }};
  proc.port.onmessage({data: {audioSab: sab, port: feedPort}});
  assert.equal(wakes, 1);

  // Write across ring wrap boundary (writePos near end: 8150 -> wraps past 8184).
  const RING_FRAMES = 8184;
  Atomics.store(ctrl, 1, 8150); // readPos
  let w = 8150;
  for (let i = 0; i < 128; i += 1) {
    ring[w * 2] = (i + 1) * 0.001;
    ring[w * 2 + 1] = -(i + 1) * 0.001;
    w = (w + 1) % RING_FRAMES;
  }
  Atomics.store(ctrl, 0, w);

  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  proc.process([], [[outL, outR]]);
  for (let i = 0; i < 128; i += 1) {
    assert.ok(Math.abs(outL[i] - (i + 1) * 0.001) < 1e-6);
    assert.ok(Math.abs(outR[i] + (i + 1) * 0.001) < 1e-6);
  }

  // Dropped wakes: running 8 empty quanta must emit another wake (never stuck waitingForChunk).
  const wakesBefore = wakes;
  for (let q = 0; q < 8; q += 1) {
    proc.process([], [[outL, outR]]);
  }
  assert.ok(wakes > wakesBefore, "worklet must re-emit wakes periodically without latching forever");

  // Reset generation fence: write stale frames (0.9), increment RESET_GEN -> must output silence until ACK_GEN matches.
  let staleW = Atomics.load(ctrl, 0);
  for (let i = 0; i < 128; i += 1) {
    ring[staleW * 2] = 0.9;
    ring[staleW * 2 + 1] = 0.9;
    staleW = (staleW + 1) % RING_FRAMES;
  }
  Atomics.store(ctrl, 0, staleW);
  Atomics.add(ctrl, 2, 1); // RESET_GEN = 1 (ACK_GEN still 0)
  outL.fill(1);
  outR.fill(1);
  proc.process([], [[outL, outR]]);
  assert.ok(outL.every(v => v === 0) && outR.every(v => v === 0), "stale frames must be silenced before producer ack");

  // Producer acknowledges RESET_GEN=1 with RESET_BASE=staleW, then writes fresh frames (0.25).
  Atomics.store(ctrl, 4, staleW); // RESET_BASE
  Atomics.store(ctrl, 3, 1); // ACK_GEN = 1
  let freshW = staleW;
  for (let i = 0; i < 128; i += 1) {
    ring[freshW * 2] = 0.25;
    ring[freshW * 2 + 1] = -0.25;
    freshW = (freshW + 1) % RING_FRAMES;
  }
  Atomics.store(ctrl, 0, freshW);
  proc.process([], [[outL, outR]]);
  assert.ok(outL.every(v => v === 0.25) && outR.every(v => v === -0.25), "post-reset fresh frames must play cleanly");
  assert.equal(Atomics.load(ctrl, 7), 1, "worklet must publish CONSUMED_GEN after consuming resetGen");

  // Stale `{type:"reset", resetGen: 1}` arriving AFTER producer acknowledged and pushed fresh audio
  // must NEVER clobber READ_POS or drop newly queued frames!
  const beforeStaleR = Atomics.load(ctrl, 1);
  let postResumeW = Atomics.load(ctrl, 0);
  for (let i = 0; i < 128; i += 1) {
    ring[postResumeW * 2] = 0.5;
    ring[postResumeW * 2 + 1] = -0.5;
    postResumeW = (postResumeW + 1) % RING_FRAMES;
  }
  Atomics.store(ctrl, 0, postResumeW);
  proc.port.onmessage({data: {type: "reset", resetGen: 1}});
  assert.equal(Atomics.load(ctrl, 1), beforeStaleR, "stale reset message must not discard fresh post-resume frames");
  proc.process([], [[outL, outR]]);
  assert.ok(outL.every(v => v === 0.5) && outR.every(v => v === -0.5));

  // Anti-pop fade-out ramp: cutting off from live non-zero signal (0.5 / -0.5) on underrun must
  // decay smoothly to 0 within 16 samples rather than hard-stepping straight from 0.5 -> 0.
  proc.process([], [[outL, outR]]);
  assert.ok(outL[0] > 0 && outL[0] < 0.5, `expected smooth anti-pop ramp start, got ${outL[0]}`);
  assert.ok(outR[0] < 0 && outR[0] > -0.5, `expected smooth anti-pop ramp start R, got ${outR[0]}`);
  assert.equal(outL[16], 0, "anti-pop fade-out must reach exact 0 after 16 samples");
  assert.equal(outR[16], 0);
});

test("P0-2: worker pause->resume pre-fills across suspended worklet without underrun and respects SAB_STATE_ABORT", async () => {
  const vm = await import("node:vm");
  const workletSrc = await readFile(
    new URL("../platform/web/audio-worklet.mjs", import.meta.url),
    "utf8",
  );
  const workerSrc = await loadInlinedWorkerSource("file:///wolf-worker.mjs");

  let WorkletCtor = null;
  class BaseWorklet {
    constructor() {
      this.port = {onmessage: null, postMessage() {}};
    }
  }
  const wSandbox = {
    AudioWorkletProcessor: BaseWorklet,
    SharedArrayBuffer,
    Int32Array,
    Float32Array,
    Atomics,
    registerProcessor: (_name, ctor) => {
      WorkletCtor = ctor;
    },
  };
  wSandbox.globalThis = wSandbox;
  vm.runInNewContext(workletSrc, wSandbox);

  let fillVal = 0.125;
  class FakeSession {
    mount_sab_files() { return "{}"; }
    has_game_dat() { return true; }
    autoload_vfs_fonts() {}
    font_face_count() { return 1; }
    boot_game() { return "{}"; }
    target_fps() { return 60; }
    backing_width() { return 640; }
    backing_height() { return 480; }
    viewport_width() { return 640; }
    viewport_height() { return 480; }
    async attach_canvas() { return "software2d"; }
    step_frame() { return 1; }
    render_audio(out) { out.fill(fillVal); }
    cursor_visible() { return true; }
    poll_text_input_json() { return ""; }
    take_video_commands_json() { return ""; }
    take_stuck_reports_json() { return ""; }
    needs_fallback_font() { return false; }
    needs_soundfont() { return false; }
    exit_requested() { return false; }
    save_status_json() { return '{"progress":false,"revision":"0","changed":false}'; }
    is_fallback_font_registered() { return false; }
    set_paused() {}
    close() {}
    free() {}
  }

  const sandbox = {
    SharedArrayBuffer,
    Int32Array,
    Uint8Array,
    Float32Array,
    Atomics,
    Map,
    Number,
    Math,
    String,
    Boolean,
    Array,
    JSON,
    Error,
    Promise,
    performance,
    console,
    setTimeout: () => 0,
    clearTimeout: () => {},
    postMessage: () => {},
    onmessage: null,
    __wolfBundledWasmInit: async () => {},
    __wolfBundledWolfWebSession: FakeSession,
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);

  const shared = new SharedArrayBuffer(16 + 4096);
  const sabState = new Int32Array(shared, 0, 4);
  const audioSab = new SharedArrayBuffer(64 * 1024);
  const audioCtrl = new Int32Array(audioSab, 0, 16);
  Atomics.store(audioCtrl, 5, 1); // ACTIVE = 1

  const proc = new WorkletCtor();
  proc.port.onmessage({data: {audioSab, port: {postMessage() {}}}});

  await sandbox.onmessage({
    data: {
      type: "start",
      files: [],
      canvas: {},
      shared,
      audioSab,
      audioPort: {set onmessage(_) {}, close() {}},
      wasmURL: "wolf.wasm",
      renderer: "software2d",
    },
  });

  // Ring now has 4096 pre-pause frames (0.125), READ_POS == 0, WRITE_POS == 4096.
  assert.equal(Atomics.load(audioCtrl, 0), 4096);
  assert.equal(Atomics.load(audioCtrl, 1), 0);

  // Pause: main thread clears ACTIVE, bumps RESET_GEN to 1, suspends AudioContext BEFORE worklet runs!
  Atomics.store(audioCtrl, 5, 0);
  Atomics.add(audioCtrl, 2, 1); // RESET_GEN = 1
  await sandbox.onmessage({data: {type: "pause", id: 1}});

  // Resume: change fresh audio payload to 0.75, re-enable ACTIVE, resume worker BEFORE worklet wakes.
  fillVal = 0.75;
  Atomics.store(audioCtrl, 5, 1);
  await sandbox.onmessage({data: {type: "resume", id: 2}});

  // Worklet wakes up on first quantum after AudioContext.resume(): must immediately play 0.75 with 0 underruns!
  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  const underrunsBefore = Atomics.load(audioCtrl, 6);
  proc.process([], [[outL, outR]]);
  assert.equal(Atomics.load(audioCtrl, 6), underrunsBefore, "pause->resume must have zero underruns");
  assert.ok(outL.every(v => v === 0.75) && outR.every(v => v === 0.75), "must play fresh post-resume audio, not stale 0.125 or silence");

  // Verify SAB_STATE_ABORT is never overwritten by wolfReadAt.
  Atomics.store(sabState, 0, -2); // SAB_STATE_ABORT
  assert.throws(() => sandbox.wolfReadAt(0, 0, new Uint8Array(8)), /WOLF_READ_ABORTED/);
  assert.equal(Atomics.load(sabState, 0), -2, "SAB_STATE_ABORT must remain intact");
});

test("P0-2: audio render exceptions degrade to silence and soundfont/video errors emit diagnostics without failing session", async () => {
  const vm = await import("node:vm");
  const workerSrc = await loadInlinedWorkerSource("file:///wolf-worker.mjs");
  const posted = [];
  let stepCalls = 0;
  let renderCalls = 0;
  class FakeSession {
    mount_sab_files() { return "{}"; }
    has_game_dat() { return true; }
    autoload_vfs_fonts() {}
    font_face_count() { return 1; }
    boot_game() { return "{}"; }
    target_fps() { return 60; }
    backing_width() { return 640; }
    backing_height() { return 480; }
    viewport_width() { return 640; }
    viewport_height() { return 480; }
    async attach_canvas() { return "software2d"; }
    step_frame() { stepCalls += 1; return stepCalls; }
    render_audio() {
      renderCalls += 1;
      throw new Error("synth glitch");
    }
    load_soundfont() { throw new Error("corrupt sf2"); }
    upload_video_frame() { throw new Error("closed texture"); }
    cursor_visible() { return true; }
    poll_text_input_json() { return ""; }
    take_video_commands_json() { return ""; }
    take_stuck_reports_json() { return ""; }
    needs_fallback_font() { return false; }
    needs_soundfont() { return false; }
    exit_requested() { return false; }
    save_status_json() { return '{"progress":false,"revision":"0","changed":false}'; }
    is_fallback_font_registered() { return false; }
    set_paused() {}
    close() {}
    free() {}
  }

  let audioPortHandler = null;
  const sandbox = {
    SharedArrayBuffer,
    Int32Array,
    Uint8Array,
    Float32Array,
    Atomics,
    Map,
    Number,
    Math,
    String,
    Boolean,
    Array,
    JSON,
    Error,
    Promise,
    performance,
    console,
    setTimeout: () => 0,
    clearTimeout: () => {},
    postMessage: msg => posted.push(msg),
    onmessage: null,
    __wolfBundledWasmInit: async () => {},
    __wolfBundledWolfWebSession: FakeSession,
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);

  const shared = new SharedArrayBuffer(16 + 4096);
  const audioSab = new SharedArrayBuffer(64 * 1024);
  const audioCtrl = new Int32Array(audioSab, 0, 16);
  Atomics.store(audioCtrl, 5, 1);
  const audioPort = {
    set onmessage(fn) { audioPortHandler = fn; },
    close() {},
  };

  await sandbox.onmessage({
    data: {
      type: "start",
      files: [],
      canvas: {},
      shared,
      audioSab,
      audioPort,
      wasmURL: "wolf.wasm",
      renderer: "software2d",
      sabTimeoutMs: 60,
      sabWaitSliceMs: 10,
    },
  });

  // Boot succeeded despite render_audio throwing! No failure message emitted!
  assert.ok(posted.some(m => m.type === "started"));
  assert.ok(!posted.some(m => m.type === "failure"), "audio render error must NOT fail session");
  assert.ok(renderCalls >= 1);
  assert.ok(posted.some(m => m.type === "diagnostic" && m.code === "WOLF_AUDIO_RENDER_ERROR"));

  // Triggering wake still stays non-fatal.
  audioPortHandler?.({data: 1});
  assert.ok(!posted.some(m => m.type === "failure"));

  // Malformed soundfont, soundfont-error, and video-frame errors emit diagnostics without failing.
  await sandbox.onmessage({data: {type: "soundfont", buffer: new Uint8Array([1, 2, 3]).buffer}});
  await sandbox.onmessage({data: {type: "soundfont-error", error: "HTTP 404"}});
  await sandbox.onmessage({
    data: {type: "video-frame", pictureId: 1, width: 2, height: 2, buffer: new Uint8Array(16).buffer},
  });
  assert.ok(posted.some(m => m.type === "diagnostic" && m.code === "WOLF_SOUNDFONT_PARSE_ERROR"));
  assert.ok(posted.some(m => m.type === "diagnostic" && m.code === "WOLF_SOUNDFONT_LOAD_ERROR"));
  assert.ok(posted.some(m => m.type === "diagnostic" && m.code === "WOLF_VIDEO_FRAME_UPLOAD_ERROR"));
  assert.ok(!posted.some(m => m.type === "failure"));

  // Worker SAB timeout throws WOLF_READ_TIMEOUT instead of hanging forever.
  assert.throws(
    () => sandbox.wolfReadAt(0, 0, new Uint8Array(8)),
    /WOLF_READ_TIMEOUT/,
  );

  // Worker SAB WRITING grace: if main thread transitions REQUEST -> WRITING right before
  // timeout and then publishes READY, wolfReadAt finishes reading cleanly without timeout.
  let waitCalls = 0;
  const origWait = Atomics.wait;
  sandbox.Atomics = {
    load: Atomics.load.bind(Atomics),
    store: Atomics.store.bind(Atomics),
    add: Atomics.add.bind(Atomics),
    notify: Atomics.notify.bind(Atomics),
    compareExchange: Atomics.compareExchange.bind(Atomics),
    wait(arr, idx, expected, timeout) {
      waitCalls += 1;
      const reqId = Atomics.load(arr, 2);
      const writingWord = ((reqId & 0x0fffffff) << 3) | 3;
      const readyWord = ((reqId & 0x0fffffff) << 3) | 2;
      if (waitCalls === 1) {
        // Main thread acquires WRITING before timeout.
        Atomics.compareExchange(arr, 0, expected, writingWord);
        return "not-equal";
      }
      // Main thread finishes writing payload and signals READY.
      new Uint8Array(shared, 16, 4).set([0xde, 0xad, 0xbe, 0xef]);
      Atomics.store(arr, 1, 4);
      Atomics.compareExchange(arr, 0, writingWord, readyWord);
      return "ok";
    },
  };
  const out = new Uint8Array(4);
  const n = sandbox.wolfReadAt(0, 0, out);
  sandbox.Atomics = origWait ? Atomics : Atomics;
  assert.equal(n, 4);
  assert.deepEqual([...out], [0xde, 0xad, 0xbe, 0xef]);

  await sandbox.onmessage({data: {type: "close"}});
});

test("P0-2: wolf.mjs notifies worker with soundfont-error when loadSoundfont fails", async () => {
  let workerRef = null;
  let failures = 0;
  const diagnostics = [];
  await withMockHostEnv(
    (worker, msg) => {
      workerRef = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        loadSoundfont: async () => {
          throw new Error("SF2_FETCH_TIMEOUT");
        },
        onFailure: () => {
          failures += 1;
        },
        onDiagnostic: diag => diagnostics.push(diag),
      });
      try {
        workerRef.emit({type: "need-soundfont"});
        await new Promise(r => setTimeout(r, 20));
        assert.equal(failures, 0);
        assert.ok(postedToWorker.some(p => p.msg.type === "soundfont-error" && p.msg.error.includes("SF2_FETCH_TIMEOUT")));
        assert.ok(diagnostics.some(d => d.code === "WOLF_SOUNDFONT_LOAD_ERROR"));
      } finally {
        await session.close();
      }
    },
  );
});

test("pre-ready gamepad state carries into start for frame 1, never latches dropped pre-ready polls, and suppresses/re-syncs across pause/resume", async () => {
  const rafQueue = new Map();
  let nextRafId = 1;
  const flushRaf = () => {
    const callbacks = [...rafQueue.values()];
    rafQueue.clear();
    for (const cb of callbacks) cb(performance.now());
  };

  const makeMockWin = (getPads, winListeners) => ({
    navigator: {getGamepads: getPads},
    addEventListener(name, fn) {
      if (!winListeners.has(name)) winListeners.set(name, []);
      winListeners.get(name).push(fn);
    },
    removeEventListener(name, fn) {
      const list = winListeners.get(name);
      if (list) winListeners.set(name, list.filter(f => f !== fn));
    },
    requestAnimationFrame(cb) {
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      rafQueue.delete(id);
    },
  });

  // Case 1: Pad ALREADY connected & held before create() -> delivered inside "start.initialGamepad"
  // for frame 1, zero redundant posts on ready, pause suppresses gamepad leaks, resume re-syncs immediately.
  let currentPads = [makePad({connected: true, pressed: [0, 12], axes: [0, 0, 0.5, -0.5]})];
  let workerRef = null;
  let winListeners = new Map();
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        workerRef = worker;
      } else if (msg.type === "pause" || msg.type === "resume") {
        worker.emit({type: "result", id: msg.id, value: undefined});
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const canvas = makeCanvas();
      canvas.ownerDocument.defaultView = makeMockWin(() => currentPads, winListeners);

      const sessionPromise = create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });

      for (let i = 0; i < 20 && !workerRef; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      assert.ok(workerRef, "worker must have received start");
      const startMsg = postedToWorker.find(p => p.msg.type === "start")?.msg;
      assert.ok(startMsg?.initialGamepad, "start must carry initialGamepad so frame 1 sees held POV/buttons");
      assert.equal(startMsg.initialGamepad.connected, true);
      assert.equal(startMsg.initialGamepad.dpad, 0x01);
      assert.equal(startMsg.initialGamepad.povDpad, 0x01);
      assert.equal(startMsg.initialGamepad.buttons, ((1 << 4) | (0x01 << 20)) >>> 0);
      assert.equal(startMsg.initialGamepad.rx, 500);
      assert.equal(startMsg.initialGamepad.ry, -500);

      flushRaf();
      flushRaf();
      assert.equal(postedToWorker.filter(p => p.msg.type === "input").length, 0, "no input messages before started");

      workerRef.emit({
        type: "started",
        backend: "software2d",
        fontLoaded: true,
        fallbackFontLoaded: false,
        progress: false,
        revision: "0",
        changed: false,
        frames: 1,
      });
      const session = await sessionPromise;
      try {
        const gamepadInputs = () =>
          postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "gamepad");
        // State unchanged since start.initialGamepad -> zero duplicate messages on ready or rAF.
        assert.equal(gamepadInputs().length, 0);
        flushRaf();
        assert.equal(gamepadInputs().length, 0);

        // Pause must send release and suppress ALL gamepad/key inputs while paused even if held!
        await session.pause();
        const countAtPause = postedToWorker.filter(p => p.msg.type === "input").length;
        flushRaf();
        flushRaf();
        flushRaf();
        for (const fn of winListeners.get("keydown") || []) {
          fn({code: "KeyZ", key: "z", defaultPrevented: false, isComposing: false, metaKey: false, repeat: false, preventDefault() {}});
        }
        assert.equal(
          postedToWorker.filter(p => p.msg.type === "input").length,
          countAtPause,
          "no gamepad or key input may leak into worker while paused",
        );

        // Resume must immediately re-sync the held gamepad state!
        await session.resume();
        assert.equal(gamepadInputs().length, 1, "resume must re-sync held gamepad immediately");
        assert.equal(gamepadInputs()[0].msg.input.connected, true);
        assert.equal(gamepadInputs()[0].msg.input.povDpad, 0x01);

        // Releasing POV + button delivers neutral state on next rAF.
        currentPads = [makePad({connected: true, pressed: [], axes: [0, 0, 0, 0]})];
        flushRaf();
        assert.equal(gamepadInputs().length, 2);
        assert.equal(gamepadInputs()[1].msg.input.dpad, 0);
        assert.equal(gamepadInputs()[1].msg.input.povDpad, 0);
        assert.equal(gamepadInputs()[1].msg.input.buttons, 0);
      } finally {
        await session.close();
      }
    },
  );

  // Case 2: Pad disconnected at start, then connected & held DURING boot before ready ->
  // pre-ready rAF polls must not poison latch, and ready immediately posts full held state.
  currentPads = [];
  workerRef = null;
  rafQueue.clear();
  winListeners = new Map();
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") workerRef = worker;
    },
    async ({makeCanvas, postedToWorker}) => {
      const canvas = makeCanvas();
      canvas.ownerDocument.defaultView = makeMockWin(() => currentPads, winListeners);
      const sessionPromise = create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });
      for (let i = 0; i < 20 && !workerRef; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      assert.equal(postedToWorker.find(p => p.msg.type === "start")?.msg.initialGamepad, undefined);
      // Connect and press POV UP + button A while still booting (pre-ready).
      currentPads = [makePad({connected: true, pressed: [0, 12], axes: [0, 0, 0.5, -0.5]})];
      flushRaf();
      flushRaf();
      flushRaf();
      assert.equal(postedToWorker.filter(p => p.msg.type === "input").length, 0);

      workerRef.emit({
        type: "started",
        backend: "software2d",
        fontLoaded: true,
        fallbackFontLoaded: false,
        progress: false,
        revision: "0",
        changed: false,
        frames: 1,
      });
      const session = await sessionPromise;
      try {
        const gp = postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "gamepad");
        assert.equal(gp.length, 1, "mid-boot connected gamepad must sync immediately on ready");
        assert.equal(gp[0].msg.input.connected, true);
        assert.equal(gp[0].msg.input.povDpad, 0x01);
        assert.equal(gp[0].msg.input.buttons, ((1 << 4) | (0x01 << 20)) >>> 0);
        flushRaf();
        assert.equal(
          postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "gamepad").length,
          1,
        );
      } finally {
        await session.close();
      }
    },
  );

  // Case 3: Pad held at start, pre-ready window blur fires release(), then pad is released BEFORE ready ->
  // pre-ready dropped release() must NOT clear latch, so ready immediately posts neutral state to clear worker.
  currentPads = [makePad({connected: true, pressed: [12]})];
  workerRef = null;
  rafQueue.clear();
  winListeners = new Map();
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") workerRef = worker;
    },
    async ({makeCanvas, postedToWorker}) => {
      const canvas = makeCanvas();
      canvas.ownerDocument.defaultView = makeMockWin(() => currentPads, winListeners);
      const sessionPromise = create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });
      for (let i = 0; i < 20 && !workerRef; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      assert.equal(postedToWorker.find(p => p.msg.type === "start")?.msg.initialGamepad?.povDpad, 0x01);
      for (const fn of winListeners.get("blur") || []) fn();
      currentPads = [makePad({connected: true, pressed: []})];
      flushRaf();
      assert.equal(postedToWorker.filter(p => p.msg.type === "input").length, 0);

      workerRef.emit({
        type: "started",
        backend: "software2d",
        fontLoaded: true,
        fallbackFontLoaded: false,
        progress: false,
        revision: "0",
        changed: false,
        frames: 1,
      });
      const session = await sessionPromise;
      try {
        const gp = postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "gamepad");
        assert.equal(gp.length, 1, "release during boot after pre-ready blur must still sync neutral state on ready");
        assert.equal(gp[0].msg.input.connected, true);
        assert.equal(gp[0].msg.input.dpad, 0);
        assert.equal(gp[0].msg.input.povDpad, 0);
      } finally {
        await session.close();
      }
    },
  );

  // Case 4: Idle connected gamepad at start is forwarded in start.initialGamepad for frame 1.
  currentPads = [makePad({connected: true, pressed: []})];
  workerRef = null;
  rafQueue.clear();
  winListeners = new Map();
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") workerRef = worker;
    },
    async ({makeCanvas, postedToWorker}) => {
      const canvas = makeCanvas();
      canvas.ownerDocument.defaultView = makeMockWin(() => currentPads, winListeners);
      const sessionPromise = create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });
      for (let i = 0; i < 20 && !workerRef; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      const initGp = postedToWorker.find(p => p.msg.type === "start")?.msg.initialGamepad;
      assert.ok(initGp && initGp.connected === true && initGp.dpad === 0 && initGp.buttons === 0);
      flushRaf();
      workerRef.emit({
        type: "started",
        backend: "software2d",
        fontLoaded: true,
        fallbackFontLoaded: false,
        progress: false,
        revision: "0",
        changed: false,
        frames: 1,
      });
      const session = await sessionPromise;
      try {
        assert.equal(postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "gamepad").length, 0);
      } finally {
        await session.close();
      }
    },
  );
});

test("startup audio stays inactive until worker pre-fills ring so AudioWorklet has 0 underruns across boot, gestures, and pause/resume", async () => {
  const vm = await import("node:vm");
  const workletSrc = await readFile(
    new URL("../platform/web/audio-worklet.mjs", import.meta.url),
    "utf8",
  );
  let WorkletCtor = null;
  class BaseWorklet {
    constructor() {
      this.port = {onmessage: null, postMessage() {}};
    }
  }
  const wSandbox = {
    AudioWorkletProcessor: BaseWorklet,
    SharedArrayBuffer,
    Int32Array,
    Float32Array,
    Atomics,
    registerProcessor: (_name, ctor) => {
      WorkletCtor = ctor;
    },
  };
  wSandbox.globalThis = wSandbox;
  vm.runInNewContext(workletSrc, wSandbox);

  let workerRef = null;
  let audioSab = null;
  let workletProc = null;
  let contextState = "suspended";
  let resumeCalls = 0;
  let activeWhenResumeMsgArrived = -1;
  const canvasListeners = new Map();

  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        workerRef = worker;
        audioSab = msg.audioSab;
      } else if (msg.type === "pause") {
        const ctrl = new Int32Array(audioSab, 0, 16);
        const w = Atomics.load(ctrl, 0);
        Atomics.store(ctrl, 4, w);
        Atomics.store(ctrl, 3, Atomics.load(ctrl, 2));
        worker.emit({type: "result", id: msg.id, value: undefined});
      } else if (msg.type === "resume") {
        const ctrl = new Int32Array(audioSab, 0, 16);
        const ring = new Float32Array(audioSab, 64, 8184 * 2);
        activeWhenResumeMsgArrived = Atomics.load(ctrl, 5);
        // Simulate worker pre-filling fresh audio BEFORE enabling AUDIO_CTRL_ACTIVE.
        let w = Atomics.load(ctrl, 0);
        for (let i = 0; i < 4096; i += 1) {
          ring[w * 2] = 0.5;
          ring[w * 2 + 1] = -0.5;
          w = (w + 1) % 8184;
        }
        Atomics.store(ctrl, 0, w);
        Atomics.store(ctrl, 5, 1);
        worker.emit({type: "result", id: msg.id, value: undefined});
      }
    },
    async ({makeCanvas}) => {
      const OrigAudio = globalThis.AudioContext;
      globalThis.AudioContext = class TrackedAudioContext extends OrigAudio {
        constructor() {
          super();
          this.state = contextState;
        }
        async resume() {
          resumeCalls += 1;
          this.state = "running";
          contextState = "running";
        }
        async suspend() {
          this.state = "suspended";
          contextState = "suspended";
        }
      };
      globalThis.AudioWorkletNode = class HookedAudioWorkletNode {
        constructor() {
          workletProc = new WorkletCtor();
          this.port = {
            postMessage: data => {
              workletProc.port.onmessage({data});
            },
          };
        }
        connect() {}
        disconnect() {}
      };

      const canvas = makeCanvas();
      canvas.getBoundingClientRect = () => ({left: 0, top: 0, width: 640, height: 480});
      canvas.addEventListener = (name, fn) => {
        if (!canvasListeners.has(name)) canvasListeners.set(name, []);
        canvasListeners.get(name).push(fn);
      };
      canvas.removeEventListener = (name, fn) => {
        const list = canvasListeners.get(name);
        if (list) canvasListeners.set(name, list.filter(f => f !== fn));
      };

      const sessionPromise = create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });

      for (let i = 0; i < 20 && !workerRef; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      assert.ok(audioSab && workletProc, "audioSab and worklet must be initialized");
      const ctrl = new Int32Array(audioSab, 0, 16);
      const ring = new Float32Array(audioSab, 64, 8184 * 2);
      const outL = new Float32Array(128);
      const outR = new Float32Array(128);

      // 1) Before worker boots & pre-fills, AUDIO_CTRL_ACTIVE MUST be 0 -> 250 quanta produce 0 underruns.
      assert.equal(Atomics.load(ctrl, 5), 0, "openAudio must keep AUDIO_CTRL_ACTIVE=0 until worker pre-fill");
      for (let q = 0; q < 250; q += 1) {
        workletProc.process([], [[outL, outR]]);
      }
      assert.equal(Atomics.load(ctrl, 6), 0, "startup quanta before ready must never accumulate underruns");

      // 2) Pre-ready user gesture unlocks AudioContext but MUST NOT flip AUDIO_CTRL_ACTIVE=1 prematurely.
      for (const fn of canvasListeners.get("pointerdown") || []) {
        fn({pointerType: "mouse", pointerId: 1, clientX: 100, clientY: 100, buttons: 1, button: 0, preventDefault() {}});
      }
      await new Promise(r => setTimeout(r, 10));
      assert.equal(contextState, "running", "pre-ready gesture may unlock AudioContext");
      assert.equal(Atomics.load(ctrl, 5), 0, "pre-ready audio.resume() must NOT set AUDIO_CTRL_ACTIVE=1");
      for (let q = 0; q < 50; q += 1) {
        workletProc.process([], [[outL, outR]]);
      }
      assert.equal(Atomics.load(ctrl, 6), 0, "pre-ready unlock must still yield 0 underruns");

      // 3) Worker finishes startup: pre-fills 4096 frames, activates audio, emits "started".
      for (let i = 0; i < 4096; i += 1) {
        ring[i * 2] = 0.25;
        ring[i * 2 + 1] = -0.25;
      }
      Atomics.store(ctrl, 0, 4096);
      Atomics.store(ctrl, 5, 1);
      workerRef.emit({
        type: "started",
        backend: "software2d",
        fontLoaded: true,
        fallbackFontLoaded: false,
        progress: false,
        revision: "0",
        changed: false,
        frames: 1,
      });
      const session = await sessionPromise;
      try {
        assert.equal(Atomics.load(ctrl, 5), 1);
        workletProc.process([], [[outL, outR]]);
        assert.ok(outL.every(v => v === 0.25) && outR.every(v => v === -0.25));
        assert.equal(Atomics.load(ctrl, 6), 0);

        // 4) Pause: user gesture while paused must NOT resume AudioContext or flip ACTIVE=1.
        await session.pause();
        assert.equal(Atomics.load(ctrl, 5), 0);
        const resumesBeforePausedClick = resumeCalls;
        for (const fn of canvasListeners.get("pointerdown") || []) {
          fn({pointerType: "mouse", pointerId: 2, clientX: 120, clientY: 120, buttons: 1, button: 0, preventDefault() {}});
        }
        await new Promise(r => setTimeout(r, 10));
        assert.equal(resumeCalls, resumesBeforePausedClick, "gesture while paused must not resume audio");
        assert.equal(Atomics.load(ctrl, 5), 0);
        for (let q = 0; q < 50; q += 1) {
          workletProc.process([], [[outL, outR]]);
        }
        assert.equal(Atomics.load(ctrl, 6), 0);

        // 5) Resume: ACTIVE must stay 0 until worker handles "resume" & pre-fills, then plays 0.5 with 0 underruns.
        await session.resume();
        assert.equal(activeWhenResumeMsgArrived, 0, "wolf.mjs resume() must let worker pre-fill before setting ACTIVE=1");
        assert.equal(Atomics.load(ctrl, 5), 1);
        workletProc.process([], [[outL, outR]]);
        assert.ok(outL.every(v => v === 0.5) && outR.every(v => v === -0.5));
        assert.equal(Atomics.load(ctrl, 6), 0, "full boot -> play -> pause -> resume must keep underruns === 0");

        // 6) Overlapping pause() -> resume() must serialize cleanly and keep audio active & running!
        const pOverlapPause = session.pause();
        const pOverlapResume = session.resume();
        await Promise.all([pOverlapPause, pOverlapResume]);
        assert.equal(contextState, "running", "overlapping pause->resume must leave AudioContext running");
        assert.equal(Atomics.load(ctrl, 5), 1, "overlapping pause->resume must leave AUDIO_CTRL_ACTIVE=1");
        workletProc.process([], [[outL, outR]]);
        assert.equal(Atomics.load(ctrl, 6), 0, "overlapping pause->resume must keep underruns === 0");

        // 7) Worker exit must clear AUDIO_CTRL_ACTIVE=0 and never be resurrected by resume()!
        Atomics.store(ctrl, 5, 0);
        workerRef.emit({type: "exit"});
        await session.resume();
        assert.equal(Atomics.load(ctrl, 5), 0, "resume() after worker exit must never resurrect AUDIO_CTRL_ACTIVE=1");
        for (let q = 0; q < 50; q += 1) {
          workletProc.process([], [[outL, outR]]);
        }
        assert.equal(Atomics.load(ctrl, 6), 0, "post-exit quanta must keep underruns === 0");
      } finally {
        await session.close();
      }
    },
  );
});

test("wolf-worker startup and resume pre-fill ring while AUDIO_CTRL_ACTIVE is 0 before enabling playback", async () => {
  const vm = await import("node:vm");
  const workletSrc = await readFile(
    new URL("../platform/web/audio-worklet.mjs", import.meta.url),
    "utf8",
  );
  const workerSrc = await loadInlinedWorkerSource("file:///wolf-worker.mjs");

  let WorkletCtor = null;
  class BaseWorklet {
    constructor() {
      this.port = {onmessage: null, postMessage() {}};
    }
  }
  const wSandbox = {
    AudioWorkletProcessor: BaseWorklet,
    SharedArrayBuffer,
    Int32Array,
    Float32Array,
    Atomics,
    registerProcessor: (_name, ctor) => {
      WorkletCtor = ctor;
    },
  };
  wSandbox.globalThis = wSandbox;
  vm.runInNewContext(workletSrc, wSandbox);

  let fillVal = 0.375;
  let activeDuringRenderAudio = [];
  let activeDuringVideoRead = -1;
  let activeDuringResumeStep = -1;
  let emittedVideoCmd = false;
  let gamepadAtFrame1 = null;
  let currentGamepad = null;
  let gamepadSetCalls = 0;
  let stepCount = 0;
  let exitOnNextStep = false;
  const audioSab = new SharedArrayBuffer(64 * 1024);
  const audioCtrl = new Int32Array(audioSab, 0, 16);
  // openAudio() leaves AUDIO_CTRL_ACTIVE === 0 at startup.
  assert.equal(Atomics.load(audioCtrl, 5), 0);

  class FakeSession {
    mount_sab_files() { return "{}"; }
    has_game_dat() { return true; }
    autoload_vfs_fonts() {}
    font_face_count() { return 1; }
    boot_game() { return "{}"; }
    target_fps() { return 60; }
    backing_width() { return 640; }
    backing_height() { return 480; }
    viewport_width() { return 640; }
    viewport_height() { return 480; }
    async attach_canvas() { return "software2d"; }
    set_gamepad(connected, dpad, buttons) {
      gamepadSetCalls += 1;
      currentGamepad = {connected, dpad, buttons};
    }
    set_gamepad_sticks() {}
    release_input() {}
    step_frame() {
      stepCount += 1;
      if (stepCount === 1) gamepadAtFrame1 = currentGamepad;
      if (stepCount === 2) activeDuringResumeStep = Atomics.load(audioCtrl, 5);
      return stepCount;
    }
    render_audio(out) {
      activeDuringRenderAudio.push(Atomics.load(audioCtrl, 5));
      out.fill(fillVal);
    }
    read_vfs_file() {
      activeDuringVideoRead = Atomics.load(audioCtrl, 5);
      return new Uint8Array(16);
    }
    cursor_visible() { return true; }
    poll_text_input_json() { return ""; }
    take_video_commands_json() {
      if (!emittedVideoCmd) {
        emittedVideoCmd = true;
        return JSON.stringify([{Open: {picture_id: 1, path: "Movie/title.ogv", looping: true}}]);
      }
      return "";
    }
    take_stuck_reports_json() { return ""; }
    needs_fallback_font() { return false; }
    needs_soundfont() { return false; }
    exit_requested() { return exitOnNextStep; }
    save_status_json() { return '{"progress":false,"revision":"0","changed":false}'; }
    is_fallback_font_registered() { return false; }
    set_paused() {}
    close() {}
    free() {}
  }

  const sandbox = {
    SharedArrayBuffer,
    Int32Array,
    Uint8Array,
    Float32Array,
    Atomics,
    Map,
    Number,
    Math,
    String,
    Boolean,
    Array,
    JSON,
    Error,
    Promise,
    performance,
    console,
    setTimeout: () => 0,
    clearTimeout: () => {},
    postMessage: () => {},
    onmessage: null,
    __wolfBundledWasmInit: async () => {},
    __wolfBundledWolfWebSession: FakeSession,
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);

  const proc = new WorkletCtor();
  proc.port.onmessage({data: {audioSab, port: {postMessage() {}}}});
  const outL = new Float32Array(128);
  const outR = new Float32Array(128);

  // 250 quanta before worker start finishes -> 0 underruns.
  for (let q = 0; q < 250; q += 1) {
    proc.process([], [[outL, outR]]);
  }
  assert.equal(Atomics.load(audioCtrl, 6), 0);

  await sandbox.onmessage({
    data: {
      type: "start",
      files: [],
      canvas: {},
      shared: new SharedArrayBuffer(16 + 4096),
      audioSab,
      audioPort: {set onmessage(_) {}, close() {}},
      wasmURL: "wolf.wasm",
      renderer: "software2d",
      initialGamepad: {kind: "gamepad", connected: true, dpad: 0x01, povDpad: 0x01, lstickDpad: 0, buttons: 0x100000, lx: 0, ly: 0, rx: 0, ry: 0},
    },
  });

  // initialGamepad MUST be applied BEFORE frame-1 step_frame() runs!
  assert.deepEqual(gamepadAtFrame1, {connected: true, dpad: 1, buttons: 0x100000});

  // Frame-1 video VFS read and initial 4096-frame pre-fill MUST occur while AUDIO_CTRL_ACTIVE === 0,
  // and only afterward does the worker flip AUDIO_CTRL_ACTIVE === 1.
  assert.equal(activeDuringVideoRead, 0, "frame-1 video VFS read must occur while AUDIO_CTRL_ACTIVE === 0");
  assert.equal(activeDuringRenderAudio.length, 4, "initial startup pre-fill must render 4 x 1024 = 4096 frames");
  assert.ok(activeDuringRenderAudio.every(v => v === 0), "startup pre-fill must complete before AUDIO_CTRL_ACTIVE becomes 1");
  assert.equal(Atomics.load(audioCtrl, 0), 4096);
  assert.equal(Atomics.load(audioCtrl, 5), 1, "worker must enable AUDIO_CTRL_ACTIVE after startup pre-fill");

  proc.process([], [[outL, outR]]);
  assert.ok(outL.every(v => v === 0.375) && outR.every(v => v === 0.375));
  assert.equal(Atomics.load(audioCtrl, 6), 0);

  // Pause: worker must clear AUDIO_CTRL_ACTIVE=0 itself and ignore non-release inputs while paused.
  Atomics.add(audioCtrl, 2, 1);
  await sandbox.onmessage({data: {type: "pause", id: 1}});
  assert.equal(Atomics.load(audioCtrl, 5), 0, "worker pause must clear AUDIO_CTRL_ACTIVE=0");
  const gpCallsBeforePaused = gamepadSetCalls;
  await sandbox.onmessage({data: {type: "input", input: {kind: "gamepad", connected: true, dpad: 2, buttons: 0}}});
  assert.equal(gamepadSetCalls, gpCallsBeforePaused, "worker must ignore non-release inputs while paused");
  for (let q = 0; q < 20; q += 1) {
    proc.process([], [[outL, outR]]);
  }
  assert.equal(Atomics.load(audioCtrl, 6), 0);

  fillVal = 0.625;
  activeDuringRenderAudio = [];
  await sandbox.onmessage({data: {type: "resume", id: 2}});
  assert.equal(activeDuringResumeStep, 0, "resume step_frame must execute while AUDIO_CTRL_ACTIVE === 0");
  assert.ok(activeDuringRenderAudio.length === 4 && activeDuringRenderAudio.every(v => v === 0));
  assert.equal(Atomics.load(audioCtrl, 5), 1);
  proc.process([], [[outL, outR]]);
  assert.ok(outL.every(v => v === 0.625) && outR.every(v => v === 0.625));
  assert.equal(Atomics.load(audioCtrl, 6), 0, "startup + pause + resume must keep underruns === 0");

  // Exit triggered during resume step_frame must keep AUDIO_CTRL_ACTIVE === 0!
  Atomics.add(audioCtrl, 2, 1);
  await sandbox.onmessage({data: {type: "pause", id: 3}});
  exitOnNextStep = true;
  await sandbox.onmessage({data: {type: "resume", id: 4}});
  assert.equal(Atomics.load(audioCtrl, 5), 0, "exit during resume step_frame must keep AUDIO_CTRL_ACTIVE === 0");

  await sandbox.onmessage({data: {type: "close"}});
  assert.equal(Atomics.load(audioCtrl, 5), 0, "worker close must clear AUDIO_CTRL_ACTIVE");
});

test("built candidate tarball satisfies retrom-runtime strict deterministic ustar & blob-URL closure", async t => {
  const candDir = process.env.WOLF_CANDIDATE_DIR;
  if (!candDir) {
    t.skip("set WOLF_CANDIDATE_DIR to verify candidate bundle");
    return;
  }

  const files = (await readdir(candDir)).sort();
  assert.deepEqual(files, ["retrom-core-candidate.json", "wolf-web-LICENSE.txt", "wolf-web.tar.gz"]);

  const descriptor = JSON.parse(await readFile(join(candDir, "retrom-core-candidate.json"), "utf8"));
  assert.equal(descriptor.kind, "RETROM_CORE_CANDIDATE_V1");
  assert.equal(descriptor.coreId, "wolf_web");
  assert.equal(descriptor.adapterAbi, "wolf-host-v1");

  const gz = await readFile(join(candDir, "wolf-web.tar.gz"));
  const entries = readStrictDeterministicTarGz(gz);

  const expectedBrowser = [
    "audio-worklet.mjs",
    "font.ttf",
    "soundfont.sf2",
    "wolf-ogv.wasm",
    "wolf-worker.mjs",
    "wolf.mjs",
    "wolf_bg.wasm",
  ];
  const expectedSupport = [
    "FONT-OFL.txt",
    "LICENSE",
    "SOUNDFONT-GPL-2.0.txt",
    "THIRD-PARTY-NOTICES.md",
    "wolf-source.tar.gz",
  ];
  assert.deepEqual([...entries.keys()].sort(), ["build.json", ...expectedBrowser, ...expectedSupport].sort());

  const manifest = JSON.parse(entries.get("build.json").toString("utf8"));
  assert.equal(manifest.format, "wolf-host-v1");
  assert.equal(manifest.files.length, 12);
  for (const row of manifest.files) {
    const payload = entries.get(row.path);
    assert.ok(payload);
    assert.equal(payload.length, row.size);
    assert.equal(createHash("sha256").update(payload).digest("hex"), row.sha256);
  }
  const sf2Row = manifest.files.find(r => r.path === "soundfont.sf2");
  assert.equal(sf2Row.sha256, "c5378b62028c920cb11e4803327983fee2f2cdff5dc89c708e39da417e51c854");

  const ogvWasm = entries.get("wolf-ogv.wasm");
  assert.ok(ogvWasm && ogvWasm.length > 1024);
  assert.deepEqual([...ogvWasm.subarray(0, 4)], [0x00, 0x61, 0x73, 0x6d], "wolf-ogv.wasm must start with WASM magic");
  const notices = entries.get("THIRD-PARTY-NOTICES.md").toString("utf8");
  assert.ok(notices.includes("theora-rs 0.1.0"), "THIRD-PARTY-NOTICES.md must list theora-rs for wolf-ogv.wasm");

  // Verify self-contained blob-URL compatibility: zero top-level import/export statements in bundled JS!
  const wolfJs = entries.get("wolf.mjs").toString("utf8");
  const workerJs = entries.get("wolf-worker.mjs").toString("utf8");
  assert.equal(/^\s*import\b/m.test(wolfJs), false, "wolf.mjs must have zero static imports for blob: URLs");
  assert.equal(/^\s*(?:import|export)\b/m.test(workerJs), false, "wolf-worker.mjs must have zero static imports/exports for blob: URLs");
  assert.ok(wolfJs.includes("createDialogController"), "wolf.mjs must inline dialogs.mjs");
  assert.ok(wolfJs.includes("createAssetLoader"), "wolf.mjs must inline host/asset-loader.mjs");
  assert.ok(wolfJs.includes("createViewportManager"), "wolf.mjs must inline host/viewport-manager.mjs");
  assert.ok(wolfJs.includes("createVirtualKeyOverlay"), "wolf.mjs must inline host/virtual-keys.mjs");
  assert.ok(wolfJs.includes("mapStandardGamepad"), "wolf.mjs must inline host/gamepad-mapper.mjs");
  assert.ok(wolfJs.includes("openAudio"), "wolf.mjs must inline host/audio-host.mjs");
  assert.ok(wolfJs.includes("attachInput"), "wolf.mjs must inline host/input-controller.mjs");
  assert.ok(wolfJs.includes("ogv_decode_video_frame"), "wolf.mjs must embed ogv-worker.mjs source");
  assert.ok(workerJs.includes("__wolfBundledWasmInit"), "wolf-worker.mjs must inline wasm-bindgen glue");
  assert.ok(workerJs.includes("createSabContentIo"), "wolf-worker.mjs must inline sab-content-io.mjs");
  assert.ok(workerJs.includes("createAudioRingPump"), "wolf-worker.mjs must inline audio-ring-pump.mjs");
  assert.ok(workerJs.includes("createHostCommandDispatcher"), "wolf-worker.mjs must inline host-command-dispatch.mjs");
  assert.ok(workerJs.includes("createLazyAssetBridge"), "wolf-worker.mjs must inline asset-bootstrap.mjs");
  assert.ok(workerJs.includes("createAssetLoader"), "wolf-worker.mjs must inline host/asset-loader.mjs");
});

test("M1: applyGamepadHaptics drives dual-rumble and reset and skips pads without vibrationActuator", async () => {
  const playCalls = [];
  let resetCalls = 0;
  const diags = [];
  const win = {
    navigator: {
      getGamepads: () => [
        {connected: true}, // no vibrationActuator -> silent fallback
        {
          connected: true,
          vibrationActuator: {
            playEffect: async (type, params) => {
              playCalls.push({type, params});
            },
            reset: async () => {
              resetCalls += 1;
            },
          },
        },
      ],
    },
  };
  applyGamepadHaptics(
    win,
    [{Rumble: {power: 750, duration_ms: 400}}, "Stop"],
    d => diags.push(d),
  );
  await new Promise(r => setTimeout(r, 10));
  assert.deepEqual(playCalls, [
    {
      type: "dual-rumble",
      params: {startDelay: 0, duration: 400, strongMagnitude: 0.75, weakMagnitude: 0.75},
    },
  ]);
  assert.equal(resetCalls, 1);
  assert.deepEqual(diags, []);
});

test("M4: dialogs.mjs enforces canCancel === false by hiding Cancel and blocking Escape/backdrop dismissal", () => {
  const makeEl = tag => {
    const el = {
      tag,
      attrs: {},
      dataset: {},
      style: {cssText: ""},
      children: [],
      listeners: new Map(),
      parentNode: null,
      disabled: false,
      value: "",
      textContent: "",
      focused: false,
      selected: false,
      setAttribute(k, v) {
        this.attrs[k] = String(v);
      },
      append(...nodes) {
        for (const n of nodes) {
          n.parentNode = this;
          this.children.push(n);
        }
      },
      remove() {
        if (this.parentNode) {
          this.parentNode.children = this.parentNode.children.filter(c => c !== this);
          this.parentNode = null;
        }
      },
      addEventListener(name, fn) {
        if (!this.listeners.has(name)) this.listeners.set(name, []);
        this.listeners.get(name).push(fn);
      },
      focus() {
        this.focused = true;
      },
      select() {
        this.selected = true;
      },
      dispatch(name, event) {
        for (const fn of this.listeners.get(name) || []) fn(event);
      },
    };
    return el;
  };
  const body = makeEl("body");
  const doc = {body, createElement: makeEl};
  const canvas = {ownerDocument: doc, parentElement: body, focus() {}};
  const answers = [];
  const ctrl = createDialogController(canvas, (id, text) => answers.push({id, text}));

  // 1. canCancel === false: no Cancel button, Escape and backdrop clicks do NOT dismiss.
  ctrl.openTextInputDialog({
    id: 7,
    prompt: "Name",
    initial: "Hero",
    maxChars: 10,
    numeric: false,
    canCancel: false,
  });
  assert.equal(ctrl.isOpen(), true);
  const overlay1 = body.children[0];
  assert.equal(overlay1.dataset.canCancel, "false");
  const panel1 = overlay1.children[0];
  const input1 = panel1.children[1];
  const actions1 = panel1.children[2];
  assert.equal(actions1.children.length, 1, "Cancel button must not be rendered when canCancel=false");
  assert.equal(actions1.children[0].textContent, "OK");

  overlay1.dispatch("pointerdown", {target: overlay1, preventDefault() {}});
  input1.dispatch("keydown", {key: "Escape", repeat: false, preventDefault() {}, stopPropagation() {}});
  assert.equal(ctrl.isOpen(), true, "Escape and backdrop must not close non-cancellable dialog");
  assert.deepEqual(answers, []);

  input1.value = "Aria";
  input1.dispatch("keydown", {key: "Enter", repeat: false, preventDefault() {}, stopPropagation() {}});
  assert.equal(ctrl.isOpen(), false);
  assert.deepEqual(answers, [{id: 7, text: "Aria"}]);

  // 2. canCancel === true: Cancel button rendered and Escape dismisses with null.
  ctrl.openTextInputDialog({id: 8, prompt: "Optional", initial: "X", canCancel: true});
  const overlay2 = body.children[0];
  const panel2 = overlay2.children[0];
  const input2 = panel2.children[1];
  const actions2 = panel2.children[2];
  assert.equal(actions2.children.length, 2);
  input2.dispatch("keydown", {key: "Escape", repeat: false, preventDefault() {}, stopPropagation() {}});
  assert.equal(ctrl.isOpen(), false);
  assert.deepEqual(answers, [{id: 7, text: "Aria"}, {id: 8, text: null}]);
});

test("M8 & M1: wolf-worker.mjs surfaces post-boot font errors, JSON parse errors, WebGPU downgrade, and haptics", async () => {
  const vm = await import("node:vm");
  const workerSrc = await loadInlinedWorkerSource("http://example.test/wolf-worker.mjs");
  const posted = [];
  let stepCall = 0;

  class FakeSession {
    constructor() {}
    mount_sab_files() {
      return JSON.stringify({version: "3.0", mountedFiles: 1, overlayFiles: 0});
    }
    has_game_dat() {
      return true;
    }
    autoload_vfs_fonts() {
      return 1;
    }
    font_face_count() {
      return 1;
    }
    boot_game() {
      return JSON.stringify({title: "DiagTest", viewport: [320, 240], activeMapId: 0});
    }
    async attach_canvas() {
      return "webgl2";
    }
    viewport_width() {
      return 320;
    }
    viewport_height() {
      return 240;
    }
    backing_width() {
      return 320;
    }
    backing_height() {
      return 240;
    }
    cursor_visible() {
      return true;
    }
    save_status_json() {
      return JSON.stringify({progress: false, revision: "0", changed: false});
    }
    poll_text_input_json() {
      return null;
    }
    take_video_commands_json() {
      return "{bad-video-json";
    }
    take_stuck_reports_json() {
      return "{bad-stuck-json";
    }
    take_haptic_commands_json() {
      stepCall += 1;
      if (stepCall === 1) return JSON.stringify([{Rumble: {power: 500, duration_ms: 200}}]);
      if (stepCall === 2) return "{bad-haptic";
      return JSON.stringify([{Rumble: {power: 800, duration_ms: 150}}]);
    }
    needs_fallback_font() {
      return false;
    }
    needs_soundfont() {
      return false;
    }
    register_font() {
      throw new Error("corrupt TTF");
    }
    step_frame() {
      return 1;
    }
    render_audio(out) {
      out.fill(0);
      return out.length / 2;
    }
    exit_requested() {
      return false;
    }
    set_paused() {}
    close() {}
    free() {}
  }

  const sandbox = {
    console: {warn() {}, error() {}, log() {}},
    performance: {now: () => 100},
    Atomics,
    Int32Array,
    Uint8Array,
    Float32Array,
    SharedArrayBuffer,
    ArrayBuffer,
    Promise,
    Error,
    Number,
    String,
    Boolean,
    Array,
    JSON,
    Math,
    URL,
    Blob,
    navigator: {},
    setTimeout: () => 0,
    clearTimeout: () => {},
    postMessage: msg => posted.push(msg),
    onmessage: null,
    __wolfBundledWasmInit: async () => {},
    __wolfBundledWolfWebSession: FakeSession,
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);

  const shared = new SharedArrayBuffer(16 + 4096);
  const audioSab = new SharedArrayBuffer(64 * 1024);
  await sandbox.onmessage({
    data: {
      type: "start",
      files: [],
      canvas: {},
      shared,
      audioSab,
      wasmURL: "wolf.wasm",
      renderer: "webgpu",
      canLoadFont: true,
    },
  });

  // Trigger post-boot lazy font errors (no pendingFontWaiter) + pause malformed haptic JSON + resume haptic.
  await sandbox.onmessage({data: {type: "font", buffer: new Uint8Array([1, 2, 3]).buffer}});
  await sandbox.onmessage({data: {type: "font", buffer: new Uint8Array(0).buffer}});
  await sandbox.onmessage({data: {type: "font-error", error: "HTTP 503"}});
  await sandbox.onmessage({data: {type: "pause", id: 1}});
  await sandbox.onmessage({data: {type: "resume", id: 2}});

  const diagCodes = new Set(posted.filter(m => m.type === "diagnostic").map(m => m.code));
  assert.ok(diagCodes.has("WOLF_WEBGPU_DOWNGRADED"), `missing WOLF_WEBGPU_DOWNGRADED: ${[...diagCodes]}`);
  assert.ok(diagCodes.has("WOLF_VIDEO_COMMAND_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_STUCK_REPORT_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_HAPTIC_COMMAND_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_FONT_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_FONT_EMPTY"));
  assert.ok(diagCodes.has("WOLF_FONT_LOAD_ERROR"));
  assert.ok(
    posted.some(m => m.type === "haptic" && m.commands?.[0]?.Rumble?.power === 500),
    "worker must dispatch haptic commands on start",
  );
  assert.ok(
    posted.some(m => m.type === "haptic" && m.commands?.[0]?.Rumble?.power === 800),
    "worker must dispatch haptic commands on resume",
  );
  assert.ok(!posted.some(m => m.type === "failure"));
  await sandbox.onmessage({data: {type: "close"}});
});

test("M8: wolf.mjs reports HTML5 video play, frame capture, and media audio routing errors via video-error", async () => {
  let mainWorker = null;
  const videoErrors = [];
  let createdVideo = null;

  await withMockHostEnv(
    (worker, msg) => {
      mainWorker = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      } else if (msg.type === "video-error") {
        videoErrors.push(msg);
      }
    },
    async ({makeCanvas}) => {
      const OrigAudioContext = globalThis.AudioContext;
      globalThis.AudioContext = class extends OrigAudioContext {
        createMediaElementSource() {
          throw new Error("MEDIA_ROUTE_BROKEN");
        }
      };
      const canvas = makeCanvas();
      canvas.ownerDocument.createElement = tag => {
        if (tag === "video") {
          createdVideo = {
            playsInline: false,
            preload: "",
            loop: false,
            muted: false,
            src: "",
            readyState: 2,
            videoWidth: 32,
            videoHeight: 24,
            currentTime: 0.1,
            play: () => Promise.reject(Object.assign(new Error("DECODE_FAIL"), {name: "NotSupportedError"})),
            pause() {},
            load() {},
            removeAttribute() {},
          };
          return createdVideo;
        }
        return {
          width: 0,
          height: 0,
          getContext: () => ({
            drawImage() {
              throw new Error("TAINTED_FRAME");
            },
          }),
        };
      };

      const session = await create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
      });
      try {
        mainWorker.emit({
          type: "video-open",
          pictureId: 9,
          path: "Video/intro.mp4",
          looping: false,
          buffer: new Uint8Array([0, 0, 0, 0x18, 0x66, 0x74, 0x79, 0x70]).buffer,
        });
        await new Promise(r => setTimeout(r, 20));
        createdVideo?.onloadeddata?.();
        await new Promise(r => setTimeout(r, 20));
        const codes = new Set(videoErrors.map(e => e.code));
        assert.ok(codes.has("VIDEO_AUDIO_ROUTE_ERROR"), `missing VIDEO_AUDIO_ROUTE_ERROR: ${[...codes]}`);
        assert.ok(codes.has("VIDEO_PLAY_FAILED"), `missing VIDEO_PLAY_FAILED: ${[...codes]}`);
        assert.ok(codes.has("VIDEO_FRAME_CAPTURE_ERROR"), `missing VIDEO_FRAME_CAPTURE_ERROR: ${[...codes]}`);
      } finally {
        await session.close();
      }
    },
  );
});

test("Task 4B (a): sab-content-io.mjs handles SAB timeouts, SAB_WRITING_GRACE_MS, SAB_STATE_ABORT, and multi-chunk reads", () => {
  // 1. Uninitialized SAB fails fast.
  const uninit = createSabContentIo({post: () => {}});
  assert.throws(() => uninit.readAt(0, 0, new Uint8Array(4)), /WOLF_SAB_UNINITIALIZED/);

  // 2. Request timeout resets SAB_STATE_REQUEST -> SAB_STATE_IDLE.
  const sharedTimeout = new SharedArrayBuffer(16 + 64);
  const stTimeout = new Int32Array(sharedTimeout, 0, 4);
  let clock = 1000;
  const reqs = [];
  const ioTimeout = createSabContentIo({
    post: msg => reqs.push(msg),
    now: () => clock,
    wait: (_arr, _idx, _val, slice) => {
      clock += slice;
      return "timed-out";
    },
  });
  ioTimeout.configure({shared: sharedTimeout, sabTimeoutMs: 120, sabWaitSliceMs: 30});
  assert.throws(() => ioTimeout.readAt(3, 16, new Uint8Array(8)), /WOLF_READ_TIMEOUT: file=3 offset=16 length=8$/);
  assert.equal(Atomics.load(stTimeout, 0), SAB_STATE_IDLE, "request timeout must reset state word to IDLE");
  assert.equal(reqs.length, 1);

  // 3. SAB_WRITING_GRACE_MS: main thread flips to WRITING right at deadline -> completes cleanly within grace.
  const sharedGrace = new SharedArrayBuffer(16 + 16);
  const stGrace = new Int32Array(sharedGrace, 0, 4);
  const dataGrace = new Uint8Array(sharedGrace, 16);
  let graceClock = 500;
  let waitCalls = 0;
  const ioGrace = createSabContentIo({
    post: () => {},
    now: () => graceClock,
    wait: (arr, _idx, expectedWord, slice) => {
      waitCalls += 1;
      const reqId = expectedWord >>> 3;
      if (waitCalls === 1) {
        graceClock += 100; // reaches deadline, main thread simultaneously transitions to WRITING
        Atomics.store(arr, 0, packSabWord(reqId, SAB_STATE_WRITING));
      } else {
        graceClock += Math.min(slice, 50);
        dataGrace.set([10, 20, 30, 40], 0);
        Atomics.store(arr, 1, 4);
        Atomics.store(arr, 0, packSabWord(reqId, SAB_STATE_READY));
      }
      return "ok";
    },
  });
  ioGrace.configure({shared: sharedGrace, sabTimeoutMs: 100, sabWaitSliceMs: 100});
  const graceOut = new Uint8Array(4);
  assert.equal(ioGrace.readAt(1, 0, graceOut), 4);
  assert.deepEqual([...graceOut], [10, 20, 30, 40]);
  assert.equal(Atomics.load(stGrace, 0), SAB_STATE_IDLE);

  // 4. SAB_WRITING_GRACE_MS exceeded -> throws stuck-writing WOLF_READ_TIMEOUT.
  const sharedStuck = new SharedArrayBuffer(16 + 16);
  const stStuck = new Int32Array(sharedStuck, 0, 4);
  let stuckClock = 0;
  const ioStuck = createSabContentIo({
    post: msg => {
      Atomics.store(stStuck, 0, packSabWord(msg.requestId, SAB_STATE_WRITING));
    },
    now: () => stuckClock,
    wait: (_arr, _idx, _val, slice) => {
      stuckClock += slice;
      return "timed-out";
    },
  });
  ioStuck.configure({shared: sharedStuck, sabTimeoutMs: 100, sabWaitSliceMs: 25});
  assert.throws(
    () => ioStuck.readAt(2, 8, new Uint8Array(4)),
    /WOLF_READ_TIMEOUT: file=2 offset=8 length=4 \(stuck writing\)/,
  );
  assert.ok(stuckClock >= 100 + SAB_WRITING_GRACE_MS, "must wait full SAB_WRITING_GRACE_MS before throwing stuck writing");

  // 5. SAB_STATE_ABORT before read AND mid-wait both throw WOLF_READ_ABORTED and preserve SAB_STATE_ABORT.
  const sharedAbort = new SharedArrayBuffer(16 + 16);
  const stAbort = new Int32Array(sharedAbort, 0, 4);
  const ioAbort = createSabContentIo({
    post: () => {},
    now: () => 0,
    wait: arr => {
      Atomics.store(arr, 0, SAB_STATE_ABORT);
      return "ok";
    },
  });
  ioAbort.configure({shared: sharedAbort, sabTimeoutMs: 100, sabWaitSliceMs: 10});
  assert.throws(() => ioAbort.readAt(0, 0, new Uint8Array(4)), /WOLF_READ_ABORTED/);
  assert.equal(Atomics.load(stAbort, 0), SAB_STATE_ABORT, "mid-wait abort must preserve SAB_STATE_ABORT");
  assert.throws(() => ioAbort.readAt(0, 0, new Uint8Array(4)), /WOLF_READ_ABORTED/);
  assert.equal(Atomics.load(stAbort, 0), SAB_STATE_ABORT, "pre-read abort must preserve SAB_STATE_ABORT");

  // 6. Multi-chunk read + short EOF + SAB_STATE_ERROR handling.
  const sharedMulti = new SharedArrayBuffer(16 + 4);
  const stMulti = new Int32Array(sharedMulti, 0, 4);
  const dataMulti = new Uint8Array(sharedMulti, 16);
  const payload = new Uint8Array([1, 2, 3, 4, 5, 6]);
  let failNext = false;
  const ioMulti = createSabContentIo({
    post: msg => {
      if (failNext) {
        Atomics.store(stMulti, 0, packSabWord(msg.requestId, SAB_STATE_ERROR));
        return;
      }
      const slice = payload.subarray(msg.offset, msg.offset + msg.length);
      dataMulti.set(slice, 0);
      Atomics.store(stMulti, 1, slice.length);
      Atomics.store(stMulti, 0, packSabWord(msg.requestId, SAB_STATE_READY));
    },
  });
  ioMulti.configure({shared: sharedMulti});
  const out = new Uint8Array(10);
  assert.equal(ioMulti.readAt(0, 0, out), 6);
  assert.deepEqual([...out.subarray(0, 6)], [1, 2, 3, 4, 5, 6]);
  failNext = true;
  assert.throws(() => ioMulti.readAt(0, 0, new Uint8Array(2)), /WOLF_READ_FAILED/);
  assert.equal(Atomics.load(stMulti, 0), SAB_STATE_IDLE);
});

test("Task 4B (b): audio-ring-pump.mjs pause->reset->resume pre-fills from audioResetBase when ACK_GEN is unconsumed and backs off on errors", () => {
  const audioSab = new SharedArrayBuffer(AUDIO_SAB_BYTES);
  const ctrl = new Int32Array(audioSab, 0, 16);
  const ring = new Float32Array(audioSab, 64, AUDIO_RING_FRAMES * 2);
  const diags = [];
  let nowMs = 1000;
  let sampleVal = 0.25;
  let shouldThrow = false;

  const pump = createAudioRingPump({
    emitDiagnostic: (code, detail) => diags.push({code, detail}),
    now: () => nowMs,
  });
  const session = {
    render_audio(out) {
      if (shouldThrow) throw new Error("mixer fault");
      out.fill(sampleVal);
    },
  };

  let woke = 0;
  const port = {
    onmessage: null,
    closed: false,
    close() {
      this.closed = true;
    },
  };
  pump.attach({
    audioSab,
    audioPort: port,
    onWake: () => {
      woke += 1;
      pump.pumpAudioRing(session);
    },
  });

  // Start near end of ring to also verify wrap-around!
  const initialPos = AUDIO_RING_FRAMES - 1500;
  Atomics.store(ctrl, AUDIO_CTRL_WRITE_POS, initialPos);
  Atomics.store(ctrl, AUDIO_CTRL_READ_POS, initialPos);
  Atomics.store(ctrl, AUDIO_CTRL_ACTIVE, 0);

  // Inactive ring without allowInactive writes 0 chunks.
  assert.deepEqual(pump.pumpAudioRing(session), {chunksWritten: 0, queued: 0});

  // Startup pre-fill with allowInactive=true fills 4 chunks (4096 frames) wrapping around ring end.
  const prefill = pump.pumpAudioRing(session, {allowInactive: true});
  assert.equal(prefill.chunksWritten, 4);
  assert.equal(prefill.queued, AUDIO_TARGET_FRAMES);
  const postStartupW = Atomics.load(ctrl, AUDIO_CTRL_WRITE_POS);
  assert.equal(postStartupW, (initialPos + AUDIO_TARGET_FRAMES) % AUDIO_RING_FRAMES);

  // Simulate pause -> reset while AudioWorklet is suspended:
  // READ_POS stays at `initialPos`, CONSUMED_GEN stays at `0`, RESET_GEN increments to `1`.
  Atomics.store(ctrl, AUDIO_CTRL_ACTIVE, 0);
  Atomics.add(ctrl, AUDIO_CTRL_RESET_GEN, 1);
  pump.syncAudioResetGen();
  assert.equal(Atomics.load(ctrl, AUDIO_CTRL_ACK_GEN), 1);
  assert.equal(Atomics.load(ctrl, AUDIO_CTRL_RESET_BASE), postStartupW);
  assert.equal(Atomics.load(ctrl, AUDIO_CTRL_CONSUMED_GEN), 0, "worklet has not yet observed ACK_GEN=1");
  assert.equal(pump.getState().audioResetBase, postStartupW);

  // Resume pre-fill MUST treat `audioResetBase` (== postStartupW, queued=0) as effective read
  // position rather than stale READ_POS (where queued would falsely look like 4096 and skip prefill!).
  sampleVal = 0.875;
  const resumePrefill = pump.pumpAudioRing(session, {allowInactive: true});
  assert.equal(resumePrefill.chunksWritten, 4, "resume with unconsumed ACK_GEN must pre-fill 4 fresh chunks");
  assert.equal(resumePrefill.queued, AUDIO_TARGET_FRAMES);
  assert.equal(ring[postStartupW * 2], 0.875, "first post-reset sample at audioResetBase must be fresh");
  assert.equal(
    Atomics.load(ctrl, AUDIO_CTRL_WRITE_POS),
    (postStartupW + AUDIO_TARGET_FRAMES) % AUDIO_RING_FRAMES,
  );

  // Render error diagnostics rate-limit and trigger backoff after 5 consecutive failures.
  Atomics.store(ctrl, AUDIO_CTRL_ACTIVE, 1);
  Atomics.store(ctrl, AUDIO_CTRL_CONSUMED_GEN, 1);
  Atomics.store(ctrl, AUDIO_CTRL_READ_POS, Atomics.load(ctrl, AUDIO_CTRL_WRITE_POS));
  shouldThrow = true;
  for (let i = 0; i < 5; i += 1) {
    nowMs += 100;
    pump.pumpAudioRing(session);
  }
  assert.equal(diags.length, 1, "errors within 5000ms window must rate-limit to 1 diagnostic");
  assert.equal(diags[0].code, "WOLF_AUDIO_RENDER_ERROR");
  assert.equal(pump.getState().audioErrorCount, 5);
  assert.equal(pump.getState().audioBackoffUntilMs, nowMs + AUDIO_ERROR_BACKOFF_MS);

  // While backed off, wake message skips render_audio until backoff elapses or resetErrorBackoff() runs.
  port.onmessage();
  assert.equal(woke, 1);
  assert.equal(pump.getState().audioErrorCount, 5);
  nowMs += AUDIO_ERROR_DIAG_INTERVAL_MS;
  pump.pumpAudioRing(session);
  assert.equal(diags.length, 2, "diagnostic re-emits after AUDIO_ERROR_DIAG_INTERVAL_MS");

  // resetErrorBackoff clears backoff and resumes clean rendering immediately.
  shouldThrow = false;
  sampleVal = 0.5;
  pump.resetErrorBackoff();
  const recovered = pump.pumpAudioRing(session);
  assert.equal(recovered.chunksWritten, 4);
  assert.equal(pump.getState().audioErrorCount, 0);

  pump.close();
  assert.equal(Atomics.load(ctrl, AUDIO_CTRL_ACTIVE), 0);
  assert.equal(port.closed, true);
});

test("Task 4B (c): host-command-dispatch.mjs handles malformed haptic/video/stuck/dialog JSON safely and dispatches commands", async () => {
  const posted = [];
  let clockMs = 1000;
  const dispatcher = createHostCommandDispatcher({
    post: (msg, transfer) => posted.push({msg, transfer}),
    now: () => clockMs,
  });

  // 1. Malformed JSON in haptic / video / stuck / text-input emits diagnostics without throwing.
  const brokenSession = {
    viewport_width: () => 320,
    viewport_height: () => 240,
    cursor_visible: () => false,
    poll_text_input_json: () => "{bad-dialog",
    take_video_commands_json: () => "{bad-video",
    take_haptic_commands_json: () => "{bad-haptic",
    take_stuck_reports_json: () => "{bad-stuck",
    upload_video_frame: () => {
      throw new Error("gpu texture closed");
    },
  };
  assert.doesNotThrow(() => dispatcher.dispatchPostTick(brokenSession, 160));
  const diagCodes = new Set(posted.filter(p => p.msg.type === "diagnostic").map(p => p.msg.code));
  assert.ok(diagCodes.has("WOLF_TEXT_INPUT_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_VIDEO_COMMAND_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_HAPTIC_COMMAND_PARSE_ERROR"));
  assert.ok(diagCodes.has("WOLF_STUCK_REPORT_PARSE_ERROR"));
  assert.ok(posted.some(p => p.msg.type === "size" && p.msg.width === 320 && p.msg.height === 240));
  assert.ok(posted.some(p => p.msg.type === "cursor" && p.msg.visible === false));

  // Rate-limited video frame upload error diagnostic.
  dispatcher.handleVideoFrame(
    brokenSession,
    {pictureId: 7, width: 2, height: 2, buffer: new Uint8Array(16).buffer},
    false,
  );
  dispatcher.handleVideoFrame(
    brokenSession,
    {pictureId: 7, width: 2, height: 2, buffer: new Uint8Array(16).buffer},
    false,
  );
  const uploadDiags1 = posted.filter(p => p.msg.code === "WOLF_VIDEO_FRAME_UPLOAD_ERROR");
  assert.equal(uploadDiags1.length, 1);
  clockMs += VIDEO_FRAME_DIAG_INTERVAL_MS;
  dispatcher.handleVideoFrame(
    brokenSession,
    {pictureId: 7, width: 2, height: 2, buffer: new Uint8Array(16).buffer},
    false,
  );
  assert.equal(posted.filter(p => p.msg.code === "WOLF_VIDEO_FRAME_UPLOAD_ERROR").length, 2);

  // 2. Valid video Open (success + VFS read error), controls, haptics, PNG/JPEG screenshot, and gamepad packing.
  posted.length = 0;
  const reportedVideoErrors = [];
  const gamepadCalls = [];
  const stickCalls = [];
  const goodSession = {
    take_video_commands_json: () =>
      JSON.stringify([
        {Open: {picture_id: 1, path: "Movie/op.ogv", looping: true}},
        {Open: {picture_id: 2, path: "Movie/missing.ogv", looping: false}},
        {SetPaused: {picture_id: 1, paused: true}},
        {SetSpeed: {picture_id: 1, speed_pct: 150}},
        {SeekMs: {picture_id: 1, time_ms: 2500}},
        {SetVolume: {picture_id: 1, volume_pct: 80}},
        {Close: {picture_id: 1}},
      ]),
    read_vfs_file: path => {
      if (path === "Movie/missing.ogv") throw new Error("ENOENT");
      return new Uint8Array([0x4f, 0x67, 0x67, 0x53]);
    },
    report_video_error: (picId, code, detail) => reportedVideoErrors.push({picId, code, detail}),
    take_haptic_commands_json: () => JSON.stringify([{Rumble: {power: 600, duration_ms: 250}}]),
    screenshot_png: () => new Uint8Array([0x89, 0x50, 0x4e, 0x47]),
    screenshot_jpeg: quality => new Uint8Array([0xff, 0xd8, quality]),
    set_gamepad: (c, d, b) => gamepadCalls.push({c, d, b}),
    set_gamepad_sticks: (lx, ly, rx, ry) => stickCalls.push({lx, ly, rx, ry}),
    release_input: () => gamepadCalls.push("release"),
  };

  dispatcher.dispatchVideoCommands(goodSession, 500);
  dispatcher.dispatchHapticCommands(goodSession);
  assert.ok(posted.some(p => p.msg.type === "video-open" && p.msg.pictureId === 1 && p.transfer?.length === 1));
  assert.ok(posted.some(p => p.msg.type === "video-pause" && p.msg.paused === true));
  assert.ok(posted.some(p => p.msg.type === "video-speed" && p.msg.speedPct === 150));
  assert.ok(posted.some(p => p.msg.type === "video-seek-ms" && p.msg.timeMs === 2500));
  assert.ok(posted.some(p => p.msg.type === "video-volume" && p.msg.volumePct === 80));
  assert.ok(posted.some(p => p.msg.type === "video-close" && p.msg.pictureId === 1));
  assert.ok(posted.some(p => p.msg.type === "haptic" && p.msg.commands[0].Rumble.power === 600));
  assert.equal(reportedVideoErrors.length, 1);
  assert.equal(reportedVideoErrors[0].code, "VIDEO_READ_FAILED");

  const pngBlob = await dispatcher.captureScreenshot(goodSession);
  assert.equal(pngBlob.type, "image/png");
  const jpgBlob = await dispatcher.captureScreenshot(goodSession, {format: "jpeg", quality: 90});
  assert.equal(jpgBlob.type, "image/jpeg");
  assert.deepEqual([...new Uint8Array(await jpgBlob.arrayBuffer())], [0xff, 0xd8, 90]);

  dispatcher.applyInputEvent(
    goodSession,
    {kind: "gamepad", connected: true, dpad: 1, povDpad: 2, lstickDpad: 4, buttons: 0x05, lx: 10, ly: -10, rx: 0, ry: 0},
    {stopped: false, paused: false},
  );
  assert.equal(gamepadCalls[0].b, (0x05 | (2 << 20) | (4 << 24)) >>> 0);
  assert.deepEqual(stickCalls[0], {lx: 10, ly: -10, rx: 0, ry: 0});
  dispatcher.applyInputEvent(goodSession, {kind: "gamepad", connected: true, dpad: 0, buttons: 0}, {paused: true});
  assert.equal(gamepadCalls.length, 1, "paused session must ignore non-release inputs");
  dispatcher.applyInputEvent(goodSession, {kind: "release"}, {paused: true});
  assert.equal(gamepadCalls[1], "release");

  // asset-bootstrap helpers smoke check (WebGPU downgrade + lazy asset diagnostics).
  const assetDiags = [];
  const downgraded = await negotiateRendererPreference("webgpu", (c, d) => assetDiags.push({c, d}));
  assert.equal(downgraded, "webgl2");
  assert.equal(assetDiags[0].c, "WOLF_WEBGPU_DOWNGRADED");
  const assetBridge = createLazyAssetBridge({
    post: () => {},
    emitDiagnostic: (c, d) => assetDiags.push({c, d}),
  });
  assetBridge.handleSoundfontError({error: "404"});
  assert.ok(assetDiags.some(d => d.c === "WOLF_SOUNDFONT_LOAD_ERROR"));
});

test("Task 4B (d): wolf-worker.mjs imports resolve cleanly via native ESM and every worker module stays <= 400 lines", async () => {
  const workerFiles = [
    "../platform/web/wolf-worker.mjs",
    "../platform/web/worker/sab-content-io.mjs",
    "../platform/web/worker/audio-ring-pump.mjs",
    "../platform/web/worker/host-command-dispatch.mjs",
    "../platform/web/worker/asset-bootstrap.mjs",
  ];
  for (const rel of workerFiles) {
    const src = await readFile(new URL(rel, import.meta.url), "utf8");
    const lines = src.split("\n").length;
    assert.ok(lines <= 400, `${rel} exceeded 400 lines (${lines})`);
  }

  // Directly import wolf-worker.mjs as real ESM in Node to prove relative ./worker/*.mjs resolution.
  const prevOnMessage = globalThis.onmessage;
  const prevWolfReadAt = globalThis.wolfReadAt;
  try {
    await import("../platform/web/wolf-worker.mjs");
    assert.equal(typeof globalThis.onmessage, "function", "wolf-worker.mjs must register globalThis.onmessage");
    assert.equal(typeof globalThis.wolfReadAt, "function", "wolf-worker.mjs must register globalThis.wolfReadAt");
  } finally {
    globalThis.onmessage = prevOnMessage;
    globalThis.wolfReadAt = prevWolfReadAt;
  }
});

test("Batch A.5: build_retrom_candidate.py generic ESM inliner executes aliased multi-line imports and rejects forbidden syntax", async () => {
  const {execFileSync} = await import("node:child_process");
  const {mkdtemp, mkdir, rm, writeFile} = await import("node:fs/promises");
  const {tmpdir} = await import("node:os");
  const vm = await import("node:vm");

  const tmp = await mkdtemp(join(tmpdir(), "wolf-a5-inliner-"));
  const scriptsDir = new URL("./", import.meta.url).pathname;
  try {
    await mkdir(join(tmp, "worker"), {recursive: true});
    await mkdir(join(tmp, "host"), {recursive: true});
    await writeFile(
      join(tmp, "worker", "example.mjs"),
      [
        "export const a = 19;",
        "export function b(v) { return v + 23; }",
      ].join("\n"),
    );
    await writeFile(
      join(tmp, "host", "fmt.mjs"),
      "export function tag(n) { return `sum=${n}`; }\n",
    );
    const entrySrc = [
      "import {",
      "  a,",
      "  b as c,",
      '} from "./worker/example.mjs";',
      "import { tag as label, } from './host/fmt.mjs';",
      "globalThis.__result = label(c(a));",
    ].join("\n");

    const runPyInline = (src, opts = {}) =>
      execFileSync(
        "python3",
        [
          "-B",
          "-c",
          `import json, sys; from pathlib import Path
sys.path.insert(0, sys.argv[1])
from build_retrom_candidate import inline_esm_helpers, assert_no_forbidden_bundle_imports
cfg = json.loads(sys.argv[3])
out, paths = inline_esm_helpers(
    cfg["src"],
    base_dir=Path(sys.argv[2]),
    allowed_prefixes=tuple(cfg.get("prefixes", ["./worker/", "./host/"])),
    entry_label="entry.mjs",
    allow_annotated_runtime_import=cfg.get("allowRuntime", False),
    check_syntax=True,
)
assert_no_forbidden_bundle_imports(
    out,
    "entry.mjs",
    allow_exports=False,
    allow_annotated_runtime_import=cfg.get("allowRuntime", False),
)
print(json.dumps({"out": out, "paths": paths}))`,
          scriptsDir,
          tmp,
          JSON.stringify({src, ...opts}),
        ],
        {encoding: "utf8", stdio: ["ignore", "pipe", "pipe"]},
      );

    const parsed = JSON.parse(runPyInline(entrySrc));
    assert.deepEqual(parsed.paths, ["./worker/example.mjs", "./host/fmt.mjs"]);
    const sandbox = {__result: null};
    sandbox.globalThis = sandbox;
    vm.runInNewContext(parsed.out, sandbox);
    assert.equal(sandbox.__result, "sum=42");

    // Reject nested import, dynamic import(), and residual export default inside helpers.
    await writeFile(join(tmp, "worker", "nested.mjs"), 'import {a} from "./example.mjs";\nexport const x = a;\n');
    await writeFile(join(tmp, "worker", "dyn.mjs"), 'export async function load() { return import("./example.mjs"); }\n');
    await writeFile(join(tmp, "worker", "defexp.mjs"), "export default function bad() {}\n");

    for (const [badEntry, expectedCode] of [
      ['import {x} from "./worker/nested.mjs";\n', /WOLF_BUNDLE_NESTED_HELPER_IMPORT/],
      ['import {load} from "./worker/dyn.mjs";\n', /WOLF_BUNDLE_DYNAMIC_IMPORT_FORBIDDEN/],
      ['import {bad} from "./worker/defexp.mjs";\n', /WOLF_BUNDLE_UNSUPPORTED_HELPER_EXPORT/],
      ['import {a} from "./worker/example.mjs";\nimport * as ns from "./worker/example.mjs";\n', /WOLF_BUNDLE_RESIDUAL_IMPORT/],
    ]) {
      assert.throws(() => runPyInline(badEntry), expectedCode);
    }
  } finally {
    await rm(tmp, {recursive: true, force: true});
  }
});

test("Batch C (1): asset-loader.mjs streaming WASM MIME fallback, Cache API auto/off/ETag/version, throwing caches, and ReadableStream progress", async () => {
  const minimalWasm = Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00);
  const makeChunkedResponse = (bytes, {contentType = "application/wasm", etag = null, includeLength = true, status = 200} = {}) => {
    const headers = new Headers();
    if (contentType) headers.set("content-type", contentType);
    if (etag) headers.set("etag", etag);
    if (includeLength) headers.set("content-length", String(bytes.byteLength));
    const buildBody = () =>
      new ReadableStream({
        start(controller) {
          const mid = Math.max(1, Math.floor(bytes.byteLength / 2));
          controller.enqueue(bytes.slice(0, mid));
          if (mid < bytes.byteLength) controller.enqueue(bytes.slice(mid));
          controller.close();
        },
      });
    return new Response(buildBody(), {status, headers});
  };

  assert.equal(isCacheableHttpUrl("https://cdn.example.test/wolf_bg.wasm"), true);
  assert.equal(isCacheableHttpUrl("blob:https://cdn.example.test/abc"), false);

  // 1. Streaming compile happy path with application/wasm MIME + ReadableStream onLoadProgress.
  const progress1 = [];
  const diags1 = [];
  const loader1 = createAssetLoader({
    assetCache: "off",
    onLoadProgress: ev => progress1.push(ev),
    onDiagnostic: d => diags1.push(d),
    fetchImpl: async () => makeChunkedResponse(minimalWasm, {contentType: "application/wasm"}),
  });
  const compiled1 = await loader1.compileWasm("https://cdn.example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.equal(compiled1.streamed, true);
  assert.ok(compiled1.module instanceof WebAssembly.Module);
  assert.equal(diags1.length, 0);
  assert.ok(progress1.length >= 2, `expected multi-chunk progress events, got ${progress1.length}`);
  assert.equal(progress1[progress1.length - 1].loadedBytes, minimalWasm.byteLength);
  assert.equal(progress1[progress1.length - 1].totalBytes, minimalWasm.byteLength);

  // 2. Non-application/wasm MIME falls back cleanly to ArrayBuffer compilation + Cosmetic diagnostic.
  const diags2 = [];
  const progress2 = [];
  const loader2 = createAssetLoader({
    assetCache: "off",
    onLoadProgress: ev => progress2.push(ev),
    onDiagnostic: d => diags2.push(d),
    fetchImpl: async () =>
      makeChunkedResponse(minimalWasm, {contentType: "application/octet-stream", includeLength: false}),
  });
  const inst2 = await loader2.instantiateWasm("https://cdn.example.test/wolf-ogv.wasm", {}, {asset: "wolf-ogv.wasm"});
  assert.equal(inst2.streamed, false);
  assert.ok(inst2.instance instanceof WebAssembly.Instance);
  assert.equal(diags2.length, 1);
  assert.equal(diags2[0].code, "WOLF_WASM_STREAMING_FALLBACK");
  assert.equal(diags2[0].severity, "cosmetic");
  assert.equal(progress2[progress2.length - 1].totalBytes, null);
  assert.equal(progress2[progress2.length - 1].loadedBytes, minimalWasm.byteLength);

  // 3. Missing streaming WASM API falls back to ArrayBuffer + Cosmetic diagnostic.
  const diags3 = [];
  const loader3 = createAssetLoader({
    assetCache: "off",
    onDiagnostic: d => diags3.push(d),
    fetchImpl: async () => makeChunkedResponse(minimalWasm, {contentType: "application/wasm"}),
    wasmImpl: {compile: bytes => WebAssembly.compile(bytes)},
  });
  const compiled3 = await loader3.compileWasm("https://cdn.example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.equal(compiled3.streamed, false);
  assert.ok(compiled3.module instanceof WebAssembly.Module);
  assert.equal(diags3[0].code, "WOLF_WASM_STREAMING_FALLBACK");
  assert.equal(diags3[0].severity, "cosmetic");

  // 4. Cache API "auto" + assetCacheVersion hits cache across loads & invalidates on version bump.
  const cacheBuckets = new Map();
  const mockCaches = {
    async open(name) {
      if (!cacheBuckets.has(name)) cacheBuckets.set(name, new Map());
      const bucket = cacheBuckets.get(name);
      return {
        async match(key) {
          const stored = bucket.get(key);
          return stored ? stored.clone() : undefined;
        },
        async put(key, resp) {
          bucket.set(key, resp.clone());
        },
      };
    },
  };
  let verFetches = 0;
  const loaderV1 = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v0.7.0",
    cachesImpl: mockCaches,
    fetchImpl: async () => {
      verFetches += 1;
      return new Response(Uint8Array.of(1, 2, 3, 4), {status: 200});
    },
  });
  const b1 = new Uint8Array(await loaderV1.fetchArrayBuffer("https://cdn.example.test/font.ttf"));
  const b2 = new Uint8Array(await loaderV1.fetchArrayBuffer("https://cdn.example.test/font.ttf"));
  assert.equal(verFetches, 1, "second load with same assetCacheVersion must hit Cache API");
  assert.deepEqual([...b1], [1, 2, 3, 4]);
  assert.deepEqual([...b2], [1, 2, 3, 4]);

  const loaderV2 = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v0.7.1",
    cachesImpl: mockCaches,
    fetchImpl: async () => {
      verFetches += 1;
      return new Response(Uint8Array.of(9, 8, 7), {status: 200});
    },
  });
  const b3 = new Uint8Array(await loaderV2.fetchArrayBuffer("https://cdn.example.test/font.ttf"));
  assert.equal(verFetches, 2, "version bump must miss old cache bucket and fetch fresh bytes");
  assert.deepEqual([...b3], [9, 8, 7]);

  // 5. Cache API "auto" without version revalidates via ETag (304 reuse, 200 refresh).
  let serverEtag = '"etag-1"';
  let serverBody = Uint8Array.of(11, 22);
  const etagHeadersSeen = [];
  const loaderEtag = createAssetLoader({
    assetCache: "auto",
    cachesImpl: mockCaches,
    fetchImpl: async (_url, init) => {
      const inm = init?.headers?.["If-None-Match"] || null;
      etagHeadersSeen.push(inm);
      if (inm === serverEtag) return new Response(null, {status: 304});
      return new Response(serverBody, {status: 200, headers: {etag: serverEtag}});
    },
  });
  assert.deepEqual([...new Uint8Array(await loaderEtag.fetchArrayBuffer("https://cdn.example.test/sf2.sf2"))], [11, 22]);
  assert.deepEqual([...new Uint8Array(await loaderEtag.fetchArrayBuffer("https://cdn.example.test/sf2.sf2"))], [11, 22]);
  serverEtag = '"etag-2"';
  serverBody = Uint8Array.of(33, 44, 55);
  assert.deepEqual([...new Uint8Array(await loaderEtag.fetchArrayBuffer("https://cdn.example.test/sf2.sf2"))], [33, 44, 55]);
  assert.deepEqual(etagHeadersSeen, [null, '"etag-1"', '"etag-1"']);

  // 6. assetCache "off" bypasses caches completely, and throwing/missing caches fall back silently.
  let cacheOpenCalls = 0;
  const loaderOff = createAssetLoader({
    assetCache: "off",
    cachesImpl: {async open() { cacheOpenCalls += 1; throw new Error("should not open"); }},
    fetchImpl: async () => new Response(Uint8Array.of(7), {status: 200}),
  });
  assert.deepEqual([...new Uint8Array(await loaderOff.fetchArrayBuffer("https://cdn.example.test/x"))], [7]);
  assert.equal(cacheOpenCalls, 0);

  for (const brokenCaches of [
    undefined,
    {async open() { throw Object.assign(new Error("blocked"), {name: "SecurityError"}); }},
    {
      async open() {
        return {
          async match() { throw Object.assign(new Error("denied"), {name: "SecurityError"}); },
          async put() { throw Object.assign(new Error("full"), {name: "QuotaExceededError"}); },
        };
      },
    },
  ]) {
    const fallbackLoader = createAssetLoader({
      assetCache: "auto",
      cachesImpl: brokenCaches,
      fetchImpl: async () => ({ok: true, status: 200, async arrayBuffer() { return Uint8Array.of(5, 6).buffer; }}),
    });
    const out = new Uint8Array(await fallbackLoader.fetchArrayBuffer("https://cdn.example.test/safe"));
    assert.deepEqual([...out], [5, 6]);
  }

  // 7. readResponseBytesWithProgress safe fallback when response.body is absent.
  const noBodyProgress = [];
  const buf = await readResponseBytesWithProgress(
    {headers: {get: () => null}, async arrayBuffer() { return Uint8Array.of(1, 2, 3).buffer; }},
    {phase: "font", asset: "font.ttf", onLoadProgress: ev => noBodyProgress.push(ev)},
  );
  assert.equal(buf.byteLength, 3);
  assert.deepEqual(noBodyProgress, [{phase: "font", asset: "font.ttf", loadedBytes: 3, totalBytes: 3, fromCache: false}]);
});

test("Batch C (2): viewport-manager.mjs handles integer/fit/stretch geometry, pointer mapping, maxDevicePixelRatio, fullscreen fallback, and orientation lock", async () => {
  // 1. maxDevicePixelRatio clamping.
  assert.equal(clampDevicePixelRatio(3, 2), 2);
  assert.equal(clampDevicePixelRatio(1.5, 2), 1.5);
  assert.equal(clampDevicePixelRatio(3, null), 3);

  // 2. Integer scaling (>= 1x exact integer factor centered + pixelated; < 1x falls back to fit).
  const int2x = computeCanvasViewportLayout({
    containerWidth: 800,
    containerHeight: 600,
    logicalWidth: 320,
    logicalHeight: 240,
    scalingMode: "integer",
    devicePixelRatio: 3,
    maxDevicePixelRatio: 2,
  });
  assert.equal(int2x.effectiveMode, "integer");
  assert.equal(int2x.cssWidth, 640);
  assert.equal(int2x.cssHeight, 480);
  assert.equal(int2x.offsetX, 80);
  assert.equal(int2x.offsetY, 60);
  assert.equal(int2x.pixelated, true);
  assert.equal(int2x.effectiveDpr, 2);
  assert.equal(int2x.backingWidth, 1280);
  assert.equal(int2x.backingHeight, 960);

  const intFallback = computeCanvasViewportLayout({
    containerWidth: 200,
    containerHeight: 200,
    logicalWidth: 320,
    logicalHeight: 240,
    scalingMode: "integer",
  });
  assert.equal(intFallback.effectiveMode, "fit");
  assert.equal(intFallback.cssWidth, 200);
  assert.equal(intFallback.cssHeight, 150);
  assert.equal(intFallback.pixelated, false);

  const stretch = computeCanvasViewportLayout({
    containerWidth: 1000,
    containerHeight: 400,
    logicalWidth: 320,
    logicalHeight: 240,
    scalingMode: "stretch",
  });
  assert.equal(stretch.effectiveMode, "stretch");
  assert.equal(stretch.cssWidth, 1000);
  assert.equal(stretch.cssHeight, 400);
  assert.equal(stretch.offsetX, 0);
  assert.equal(stretch.offsetY, 0);

  // 3. Exact pointer coordinate mapping across integer, fit, and stretch modes.
  const rect800 = {left: 0, top: 0, width: 800, height: 600};
  const logical = {width: 320, height: 240};
  // In integer mode (640x480 centered inside 800x600 -> offset 80,60):
  assert.deepEqual(mapClientPointToLogical(40, 100, rect800, logical, null, null, {scalingMode: "integer"}), {
    x: 0,
    y: 20,
    inside: false,
  });
  assert.deepEqual(mapClientPointToLogical(80, 60, rect800, logical, null, null, {scalingMode: "integer"}), {
    x: 0,
    y: 0,
    inside: true,
  });
  assert.deepEqual(mapClientPointToLogical(400, 300, rect800, logical, null, null, {scalingMode: "integer"}), {
    x: 160,
    y: 120,
    inside: true,
  });
  // In stretch mode (full 800x600 -> 320x240):
  assert.deepEqual(mapClientPointToLogical(400, 300, rect800, logical, null, null, {scalingMode: "stretch"}), {
    x: 160,
    y: 120,
    inside: true,
  });
  // In fit mode inside wide 1000x480 box (640x480 centered -> offset 180,0):
  const wideRect = {left: 0, top: 0, width: 1000, height: 480};
  assert.deepEqual(mapClientPointToLogical(180, 240, wideRect, logical, null, null, {scalingMode: "fit"}), {
    x: 0,
    y: 120,
    inside: true,
  });
  assert.equal(mapClientPointToLogical(50, 240, wideRect, logical, null, null, {scalingMode: "fit"}).inside, false);

  // 4. Native fullscreen + lockLandscapeOnFullscreen + unlock on exit.
  const lockCalls = [];
  let unlockCalls = 0;
  let fsElement = null;
  const mockDoc = {
    get fullscreenElement() { return fsElement; },
    async exitFullscreen() { fsElement = null; },
    addEventListener() {},
    removeEventListener() {},
    defaultView: {
      devicePixelRatio: 3,
      innerWidth: 800,
      innerHeight: 600,
      screen: {
        orientation: {
          async lock(mode) { lockCalls.push(mode); },
          unlock() { unlockCalls += 1; },
        },
      },
      addEventListener() {},
      removeEventListener() {},
    },
  };
  const wrapper = {
    style: {position: "", width: "", height: ""},
    dataset: {},
    getBoundingClientRect: () => ({width: 800, height: 600}),
    async requestFullscreen() { fsElement = wrapper; },
  };
  const canvas = {
    width: 320,
    height: 240,
    parentElement: wrapper,
    ownerDocument: mockDoc,
    style: {aspectRatio: "", objectFit: "", objectPosition: "", imageRendering: "", width: "", height: ""},
    getBoundingClientRect: () => ({width: 640, height: 480}),
  };
  const vm = createViewportManager(canvas, {
    scalingMode: "integer",
    maxDevicePixelRatio: 2,
    lockLandscapeOnFullscreen: true,
  });
  vm.applyLayout({width: 320, height: 240});
  assert.equal(canvas.style.imageRendering, "pixelated");
  assert.equal(canvas.style.width, "640px");
  assert.equal(canvas.style.height, "480px");
  assert.equal(vm.getEffectiveDpr(), 2);

  await vm.enterFullscreen();
  assert.equal(vm.isFullscreen(), true);
  assert.equal(vm.isPseudoFullscreen(), false);
  assert.deepEqual(lockCalls, ["landscape"]);
  await vm.toggleFullscreen();
  assert.equal(vm.isFullscreen(), false);
  assert.equal(unlockCalls, 1);
  vm.dispose();

  // 5. CSS pseudo-fullscreen fallback + orientation lock NotSupportedError tolerance (iOS Safari / mobile WebView).
  const iosDoc = {
    fullscreenElement: null,
    addEventListener() {},
    removeEventListener() {},
    defaultView: {
      devicePixelRatio: 2,
      innerWidth: 844,
      innerHeight: 390,
      screen: {
        orientation: {
          async lock() { throw Object.assign(new Error("unsupported"), {name: "NotSupportedError"}); },
        },
      },
      addEventListener() {},
      removeEventListener() {},
    },
  };
  const iosHost = {
    style: {position: "relative", width: "300px", height: "200px"},
    dataset: {},
    getBoundingClientRect: () => ({width: 300, height: 200}),
  };
  const iosCanvas = {
    width: 320,
    height: 240,
    parentElement: iosHost,
    ownerDocument: iosDoc,
    style: {aspectRatio: "", objectFit: "", objectPosition: "", imageRendering: "", width: "", height: ""},
    getBoundingClientRect: () => ({width: 300, height: 200}),
  };
  const vmIos = createViewportManager(iosCanvas, {
    scalingMode: "fit",
    lockLandscapeOnFullscreen: true,
  });
  assert.equal(await vmIos.enterFullscreen(), true);
  assert.equal(vmIos.isFullscreen(), true);
  assert.equal(vmIos.isPseudoFullscreen(), true);
  assert.equal(iosHost.style.position, "fixed");
  assert.equal(iosHost.dataset.wolfPseudoFullscreen, "true");
  await vmIos.exitFullscreen();
  assert.equal(vmIos.isFullscreen(), false);
  assert.equal(iosHost.style.position, "relative");
  assert.equal(iosHost.style.width, "300px");
  assert.equal(iosHost.dataset.wolfPseudoFullscreen, undefined);
  vmIos.dispose();
});

test("Batch C (3 & 4): safe-area-inset avoidance on virtual keys & dialogs, session fullscreen API, and module line budgets", async () => {
  const makeEl = tag => ({
    tag,
    attrs: {},
    dataset: {},
    style: {cssText: ""},
    children: [],
    parentNode: null,
    setAttribute(k, v) { this.attrs[k] = String(v); },
    append(...nodes) {
      for (const n of nodes) {
        n.parentNode = this;
        this.children.push(n);
      }
    },
    remove() {
      if (this.parentNode) {
        this.parentNode.children = this.parentNode.children.filter(c => c !== this);
        this.parentNode = null;
      }
    },
    addEventListener() {},
    removeEventListener() {},
    focus() {},
    select() {},
  });
  const body = makeEl("body");
  const doc = {
    body,
    createElement: makeEl,
    defaultView: {navigator: {maxTouchPoints: 5}},
  };
  const canvas = {ownerDocument: doc, parentElement: body, focus() {}};

  // Virtual keys overlay safe-area-inset checks (all 4 edges).
  const vk = createVirtualKeyOverlay(canvas, () => true, () => {}, true);
  assert.equal(vk.isMounted(), true);
  const vkRoot = body.children[0];
  const vkPad = vkRoot.children[0];
  const vkToggle = vkRoot.children[1];
  const vkDpad = vkPad.children[0];
  const vkActions = vkPad.children[1];
  for (const edge of ["safe-area-inset-top", "safe-area-inset-right", "safe-area-inset-bottom", "safe-area-inset-left"]) {
    assert.ok(vkRoot.style.cssText.includes(edge), `virtual keys root missing ${edge}`);
  }
  assert.ok(vkToggle.style.cssText.includes("safe-area-inset-top"));
  assert.ok(vkToggle.style.cssText.includes("safe-area-inset-right"));
  assert.ok(vkDpad.style.cssText.includes("safe-area-inset-left"));
  assert.ok(vkDpad.style.cssText.includes("safe-area-inset-bottom"));
  assert.ok(vkActions.style.cssText.includes("safe-area-inset-right"));
  assert.ok(vkActions.style.cssText.includes("safe-area-inset-bottom"));
  vk.dispose();

  // Text input dialog safe-area-inset checks (all 4 edges).
  const dlg = createDialogController(canvas, () => {});
  dlg.openTextInputDialog({id: 1, prompt: "Hero", initial: "A"});
  const dlgOverlay = body.children[0];
  for (const edge of ["safe-area-inset-top", "safe-area-inset-right", "safe-area-inset-bottom", "safe-area-inset-left"]) {
    assert.ok(dlgOverlay.style.cssText.includes(edge), `dialog overlay missing ${edge}`);
  }
  dlg.close();

  // Session controller exposes fullscreen methods & forwards worker load-progress + cosmetic diagnostics.
  const progressEvents = [];
  const diagEvents = [];
  let workerRef = null;
  await withMockHostEnv(
    (worker, msg) => {
      workerRef = worker;
      if (msg.type === "start") {
        worker.emit({type: "load-progress", phase: "wasm", asset: "wolf_bg.wasm", loadedBytes: 512, totalBytes: 1024});
        worker.emit({type: "diagnostic", code: "WOLF_WASM_STREAMING_FALLBACK", severity: "cosmetic", detail: "fallback"});
        worker.emit({
          type: "started",
          backend: "webgl2",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas}) => {
      const c = makeCanvas();
      c.parentElement = {style: {position: ""}, dataset: {}, getBoundingClientRect: () => ({width: 800, height: 600})};
      const session = await create({
        canvas: c,
        files: [],
        readFile: async () => new Uint8Array(),
        scalingMode: "integer",
        maxDevicePixelRatio: 2,
        assetCache: "auto",
        assetCacheVersion: "v0.7.0",
        onLoadProgress: ev => progressEvents.push(ev),
        onDiagnostic: d => diagEvents.push(d),
      });
      try {
        assert.equal(typeof session.enterFullscreen, "function");
        assert.equal(typeof session.exitFullscreen, "function");
        assert.equal(typeof session.toggleFullscreen, "function");
        assert.equal(typeof session.isFullscreen, "function");
        assert.equal(await session.enterFullscreen(), true);
        assert.equal(session.isFullscreen(), true);
        await session.exitFullscreen();
        assert.equal(session.isFullscreen(), false);
        assert.deepEqual(progressEvents, [
          {phase: "wasm", asset: "wolf_bg.wasm", loadedBytes: 512, totalBytes: 1024, fromCache: false},
        ]);
        assert.ok(diagEvents.some(d => d.code === "WOLF_WASM_STREAMING_FALLBACK" && d.severity === "cosmetic"));
        assert.ok(workerRef !== null);
      } finally {
        await session.close();
      }
    },
  );

  // Enforce Batch C <= 600 line budget on every host/*.mjs module.
  for (const rel of [
    "../platform/web/host/asset-loader.mjs",
    "../platform/web/host/audio-host.mjs",
    "../platform/web/host/gamepad-mapper.mjs",
    "../platform/web/host/input-controller.mjs",
    "../platform/web/host/viewport-manager.mjs",
    "../platform/web/host/virtual-keys.mjs",
  ]) {
    const src = await readFile(new URL(rel, import.meta.url), "utf8");
    const lines = src.split("\n").length;
    assert.ok(lines <= 600, `${rel} exceeded 600 lines (${lines})`);
  }
});

test("Batch C audit fixes: subpixel integer pointer mapping, maxDevicePixelRatio boot/worker wire, Escape & mode-switch style restoration, and concurrent cache.put streaming", async () => {
  const vm = await import("node:vm");

  // 1. Subpixel rounding & border-box pointer mapping in "integer" mode via wolf.mjs create() (no double-boxing).
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        worker.emit({type: "size", width: 320, height: 240});
        worker.emit({
          type: "started",
          backend: "webgl2",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const canvasListeners = new Map();
      const c = makeCanvas();
      c.parentElement = {
        style: {position: ""},
        dataset: {},
        getBoundingClientRect: () => ({width: 800, height: 600}),
      };
      let rect = {left: 80.0078125, top: 60.00390625, width: 639.984375, height: 479.98828125};
      let computedStyle = {
        objectFit: "contain",
        objectPosition: "50% 50%",
        borderLeftWidth: "0px",
        borderRightWidth: "0px",
        borderTopWidth: "0px",
        borderBottomWidth: "0px",
        paddingLeft: "0px",
        paddingRight: "0px",
        paddingTop: "0px",
        paddingBottom: "0px",
      };
      c.ownerDocument.defaultView.devicePixelRatio = 3;
      c.ownerDocument.defaultView.getComputedStyle = () => computedStyle;
      c.getBoundingClientRect = () => rect;
      c.addEventListener = (name, fn) => {
        if (!canvasListeners.has(name)) canvasListeners.set(name, []);
        canvasListeners.get(name).push(fn);
      };
      c.removeEventListener = (name, fn) => {
        const list = canvasListeners.get(name);
        if (list) canvasListeners.set(name, list.filter(f => f !== fn));
      };

      const layoutCallbacks = [];
      const session = await create({
        canvas: c,
        files: [],
        readFile: async () => new Uint8Array(),
        scalingMode: "integer",
        maxDevicePixelRatio: 2,
        virtualKeys: false,
        onLayout: layout => layoutCallbacks.push(layout),
      });
      try {
        assert.equal(c.style.width, "640px");
        assert.equal(c.style.height, "480px");
        assert.equal(c.style.imageRendering, "pixelated");
        const startMsg = postedToWorker.find(p => p.msg.type === "start")?.msg;
        assert.equal(startMsg.devicePixelRatio, 3);
        assert.equal(startMsg.maxDevicePixelRatio, 2);
        assert.ok(layoutCallbacks.length >= 1 && layoutCallbacks[0].effectiveDpr === 2);
        assert.ok(
          postedToWorker.some(
            p => p.msg.type === "viewport-layout" && p.msg.effectiveDpr === 2 && p.msg.backingWidth === 1280,
          ),
          "viewport layout updates must be forwarded to worker with clamped DPR",
        );

        const fireDown = (clientX, clientY) => {
          for (const fn of canvasListeners.get("pointerdown") || []) {
            fn({
              pointerType: "mouse",
              pointerId: 1,
              clientX,
              clientY,
              buttons: 1,
              button: 0,
              isTrusted: false,
              preventDefault() {},
            });
          }
          return postedToWorker.filter(p => p.msg.type === "input" && p.msg.input?.kind === "pointer").at(-1)?.msg.input;
        };

        // Top-left, center, and bottom-right on subpixel 639.984375x479.98828125 canvas must all map inside edge-to-edge.
        const tl = fireDown(rect.left + 0.5, rect.top + 0.5);
        assert.equal(tl.inside, true);
        assert.ok(tl.x >= 0 && tl.x < 1 && tl.y >= 0 && tl.y < 1, `bad top-left mapping: ${JSON.stringify(tl)}`);
        const mid = fireDown(rect.left + rect.width / 2, rect.top + rect.height / 2);
        assert.equal(mid.inside, true);
        assert.ok(Math.abs(mid.x - 160) < 0.5 && Math.abs(mid.y - 120) < 0.5, `bad center mapping: ${JSON.stringify(mid)}`);
        const br = fireDown(rect.left + rect.width - 0.5, rect.top + rect.height - 0.5);
        assert.equal(br.inside, true);
        assert.ok(br.x > 318 && br.y > 238, `bad bottom-right mapping: ${JSON.stringify(br)}`);

        // Border-box 2px border reduces content box to 636x476 (drawn 634.67x476 centered at 82.67, 62) -> must NOT drop to 1x (320x240)!
        rect = {left: 80, top: 60, width: 640, height: 480};
        computedStyle = {...computedStyle, borderLeftWidth: "2px", borderRightWidth: "2px", borderTopWidth: "2px", borderBottomWidth: "2px"};
        const bordered = fireDown(83, 62.5);
        assert.equal(bordered.inside, true);
        assert.ok(bordered.x >= 0 && bordered.x < 1 && bordered.y >= 0 && bordered.y < 1);
      } finally {
        await session.close();
      }
    },
  );

  // 2. resolveBootViewport + full wolf-worker.mjs start & viewport-layout wire honors maxDevicePixelRatio.
  const sess320 = {
    viewport_width: () => 320,
    viewport_height: () => 240,
    backing_width: () => 640,
    backing_height: () => 480,
  };
  assert.deepEqual(resolveBootViewport(sess320, {}), {initialWidth: 640, initialHeight: 480});
  assert.deepEqual(resolveBootViewport(sess320, {devicePixelRatio: 3, maxDevicePixelRatio: 1}), {
    initialWidth: 320,
    initialHeight: 240,
  });
  assert.deepEqual(resolveBootViewport(sess320, {devicePixelRatio: 1.5, maxDevicePixelRatio: 2}), {
    initialWidth: 480,
    initialHeight: 360,
  });
  assert.deepEqual(
    resolveBootViewport(
      {...sess320, backing_width: () => 960, backing_height: () => 720},
      {devicePixelRatio: 3, maxDevicePixelRatio: 2},
    ),
    {initialWidth: 640, initialHeight: 480},
  );
  const layoutCalls = [];
  assert.deepEqual(
    applyViewportLayout(
      {set_viewport_layout: (w, h, dpr) => layoutCalls.push({w, h, dpr})},
      {backingWidth: 640.4, backingHeight: 480.2, effectiveDpr: 2},
    ),
    {effectiveDpr: 2, backingWidth: 640, backingHeight: 480},
  );
  assert.deepEqual(layoutCalls, [{w: 640, h: 480, dpr: 2}]);

  const workerSrc = await loadInlinedWorkerSource("file:///wolf-worker.mjs");
  const runWorkerBoot = async extraStart => {
    const attachArgs = [];
    const workerLayouts = [];
    const posted = [];
    class BootSession {
      mount_sab_files() { return "{}"; }
      has_game_dat() { return true; }
      autoload_vfs_fonts() {}
      font_face_count() { return 1; }
      boot_game() { return "{}"; }
      target_fps() { return 60; }
      viewport_width() { return 320; }
      viewport_height() { return 240; }
      backing_width() { return 640; }
      backing_height() { return 480; }
      async attach_canvas(_c, w, h, pref) {
        attachArgs.push({w, h, pref});
        return "software2d";
      }
      set_viewport_layout(w, h, dpr) {
        workerLayouts.push({w, h, dpr});
      }
      step_frame() { return 1; }
      render_audio(out) { out.fill(0); }
      cursor_visible() { return true; }
      poll_text_input_json() { return ""; }
      take_video_commands_json() { return ""; }
      take_stuck_reports_json() { return ""; }
      needs_fallback_font() { return false; }
      needs_soundfont() { return false; }
      exit_requested() { return false; }
      save_status_json() { return '{"progress":false,"revision":"0","changed":false}'; }
      is_fallback_font_registered() { return false; }
      close() {}
      free() {}
    }
    const sandbox = {
      SharedArrayBuffer,
      Int32Array,
      Uint8Array,
      Float32Array,
      Atomics,
      Map,
      Number,
      Math,
      String,
      Boolean,
      Array,
      JSON,
      Error,
      Promise,
      performance,
      console,
      setTimeout: () => 0,
      clearTimeout: () => {},
      postMessage: m => posted.push(m),
      onmessage: null,
      __wolfBundledWasmInit: async () => {},
      __wolfBundledWolfWebSession: BootSession,
    };
    sandbox.globalThis = sandbox;
    vm.runInNewContext(workerSrc, sandbox);
    await sandbox.onmessage({
      data: {
        type: "start",
        files: [],
        canvas: {},
        shared: new SharedArrayBuffer(16 + 1024),
        audioSab: new SharedArrayBuffer(64 * 1024),
        audioPort: {set onmessage(_) {}, close() {}},
        wasmURL: "wolf.wasm",
        renderer: "software2d",
        ...extraStart,
      },
    });
    await sandbox.onmessage({
      data: {type: "viewport-layout", effectiveDpr: 1, backingWidth: 320, backingHeight: 240},
    });
    await sandbox.onmessage({data: {type: "close"}});
    assert.equal(posted.some(m => m.type === "failure"), false);
    return {attachArgs, workerLayouts};
  };
  const defaultBoot = await runWorkerBoot({});
  assert.deepEqual(defaultBoot.attachArgs, [{w: 640, h: 480, pref: "software2d"}]);
  const cappedBoot = await runWorkerBoot({devicePixelRatio: 3, maxDevicePixelRatio: 1});
  assert.deepEqual(cappedBoot.attachArgs, [{w: 320, h: 240, pref: "software2d"}]);
  assert.deepEqual(cappedBoot.workerLayouts, [{w: 320, h: 240, dpr: 1}]);

  // 3. Escape/fullscreenchange style restoration, scaling-mode switching, and omitted scalingMode preservation.
  const docListeners = new Map();
  let fsEl = null;
  let unlocks = 0;
  const fsDoc = {
    get fullscreenElement() { return fsEl; },
    async exitFullscreen() { fsEl = null; },
    addEventListener(name, fn) {
      if (!docListeners.has(name)) docListeners.set(name, []);
      docListeners.get(name).push(fn);
    },
    removeEventListener(name, fn) {
      const list = docListeners.get(name);
      if (list) docListeners.set(name, list.filter(f => f !== fn));
    },
    defaultView: {
      devicePixelRatio: 2,
      innerWidth: 1280,
      innerHeight: 720,
      screen: {orientation: {async lock() {}, unlock() { unlocks += 1; }}},
      addEventListener() {},
      removeEventListener() {},
    },
  };
  const fsParent = {
    style: {position: ""},
    dataset: {},
    getBoundingClientRect: () => ({width: 800, height: 600}),
    async requestFullscreen() { fsEl = fsParent; },
  };

  // (a) Escape (native fullscreenchange) restores saved canvas.style.width/height & unlocks orientation.
  const escCanvas = {
    width: 320,
    height: 240,
    parentElement: fsParent,
    ownerDocument: fsDoc,
    style: {aspectRatio: "", objectFit: "", objectPosition: "", imageRendering: "", width: "400px", height: "300px"},
    getBoundingClientRect: () => ({width: 400, height: 300}),
  };
  const vmEsc = createViewportManager(escCanvas, {scalingMode: "fit", lockLandscapeOnFullscreen: true});
  await vmEsc.enterFullscreen();
  assert.equal(escCanvas.style.width, "100%");
  assert.equal(escCanvas.style.height, "100%");
  fsEl = null;
  for (const fn of docListeners.get("fullscreenchange") || []) fn();
  assert.equal(escCanvas.style.width, "400px", "Escape fullscreen exit must restore canvas.style.width");
  assert.equal(escCanvas.style.height, "300px", "Escape fullscreen exit must restore canvas.style.height");
  assert.equal(unlocks, 1);

  // (b) Switching integer -> fit -> integer -> stretch clears stale 640px/480px & pixelated.
  vmEsc.setScalingMode("integer");
  assert.equal(escCanvas.style.width, "640px");
  assert.equal(escCanvas.style.height, "480px");
  assert.equal(escCanvas.style.imageRendering, "pixelated");
  vmEsc.setScalingMode("fit");
  assert.equal(escCanvas.style.width, "400px");
  assert.equal(escCanvas.style.height, "300px");
  assert.equal(escCanvas.style.imageRendering, "");
  assert.equal(escCanvas.style.objectFit, "contain");
  vmEsc.setScalingMode("integer");
  vmEsc.setScalingMode("stretch");
  assert.equal(escCanvas.style.width, "400px");
  assert.equal(escCanvas.style.height, "300px");
  assert.equal(escCanvas.style.imageRendering, "");
  assert.equal(escCanvas.style.objectFit, "fill");
  vmEsc.dispose();

  // (c) Omitted scalingMode preserves host objectFit ("cover") outside fullscreen and restores it after Escape.
  const hostStyledCanvas = {
    width: 320,
    height: 240,
    parentElement: fsParent,
    ownerDocument: fsDoc,
    style: {aspectRatio: "", objectFit: "cover", objectPosition: "0% 100%", imageRendering: "auto", width: "500px", height: "350px"},
    getBoundingClientRect: () => ({width: 500, height: 350}),
  };
  const vmUnset = createViewportManager(hostStyledCanvas, {});
  vmUnset.applyLayout({width: 320, height: 240});
  assert.equal(hostStyledCanvas.style.aspectRatio, "320 / 240");
  assert.equal(hostStyledCanvas.style.objectFit, "cover");
  assert.equal(hostStyledCanvas.style.objectPosition, "0% 100%");
  assert.equal(hostStyledCanvas.style.width, "500px");
  assert.equal(hostStyledCanvas.style.height, "350px");
  await vmUnset.enterFullscreen();
  assert.equal(hostStyledCanvas.style.objectFit, "contain");
  assert.equal(hostStyledCanvas.style.width, "100%");
  fsEl = null;
  for (const fn of docListeners.get("fullscreenchange") || []) fn();
  assert.equal(hostStyledCanvas.style.objectFit, "cover");
  assert.equal(hostStyledCanvas.style.objectPosition, "0% 100%");
  assert.equal(hostStyledCanvas.style.width, "500px");
  assert.equal(hostStyledCanvas.style.height, "350px");
  vmUnset.dispose();

  // 4. Concurrent cache.put + compileStreaming / onLoadProgress (no download serialization).
  const minimalWasm = Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00);
  const bucket = new Map();
  let cachePutResolved = false;
  let releaseCachePut = null;
  const cacheGate = new Promise(resolve => {
    releaseCachePut = resolve;
  });
  const deferredCaches = {
    async open() {
      return {
        async match(key) {
          const v = bucket.get(key);
          return v ? v.clone() : undefined;
        },
        async put(key, resp) {
          const bytes = new Uint8Array(await resp.arrayBuffer());
          await cacheGate;
          bucket.set(key, new Response(bytes, {status: 200, headers: resp.headers}));
          cachePutResolved = true;
        },
      };
    },
  };
  let fetchCount = 0;
  const streamProgress = [];
  let compileFinishedBeforeCache = false;
  let signalCompileDone = null;
  const compileDone = new Promise(resolve => {
    signalCompileDone = resolve;
  });
  const concurrentLoader = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v-concurrent",
    cachesImpl: deferredCaches,
    onLoadProgress: ev => streamProgress.push({...ev, cachePutResolved}),
    fetchImpl: async () => {
      fetchCount += 1;
      const headers = new Headers({
        "content-type": "application/wasm",
        "content-length": String(minimalWasm.byteLength),
      });
      return new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(minimalWasm.slice(0, 4));
            controller.enqueue(minimalWasm.slice(4));
            controller.close();
          },
        }),
        {status: 200, headers},
      );
    },
    wasmImpl: {
      async compileStreaming(respPromise) {
        const resp = await respPromise;
        const buf = await resp.arrayBuffer();
        const mod = await WebAssembly.compile(buf);
        compileFinishedBeforeCache = !cachePutResolved;
        signalCompileDone();
        return mod;
      },
      compile: bytes => WebAssembly.compile(bytes),
    },
  });

  let compileSettled = false;
  const compilePromise = concurrentLoader
    .compileWasm("https://cdn.example.test/concurrent.wasm", {asset: "concurrent.wasm"})
    .then(res => {
      compileSettled = true;
      return res;
    });
  await compileDone;
  assert.equal(compileFinishedBeforeCache, true, "compileStreaming must stream & compile while cache.put is still pending");
  assert.ok(
    streamProgress.length >= 2 && streamProgress.every(ev => ev.cachePutResolved === false),
    "onLoadProgress must fire concurrently before cache.put completes",
  );
  assert.equal(compileSettled, false, "compileWasm must await cache.put commit before resolving");
  releaseCachePut();
  const res1 = await compilePromise;
  assert.equal(res1.streamed, true);
  assert.equal(cachePutResolved, true);

  // Second load hits the committed Cache API entry without re-fetching.
  const res2 = await concurrentLoader.compileWasm("https://cdn.example.test/concurrent.wasm", {asset: "concurrent.wasm"});
  assert.equal(res2.streamed, true);
  assert.equal(fetchCount, 1);

  // Same concurrency guarantee for fetchArrayBuffer (progress fires before cache.put resolves).
  let bufCacheResolved = false;
  let releaseBufCache = null;
  const bufCacheGate = new Promise(resolve => {
    releaseBufCache = resolve;
  });
  let bufProgressBeforeCache = false;
  let signalBufChunk = null;
  const bufChunkSeen = new Promise(resolve => {
    signalBufChunk = resolve;
  });
  const bufLoader = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v-concurrent-buf",
    cachesImpl: {
      async open() {
        return {
          async match() { return undefined; },
          async put(_key, resp) {
            await resp.arrayBuffer();
            await bufCacheGate;
            bufCacheResolved = true;
          },
        };
      },
    },
    onLoadProgress: () => {
      if (!bufCacheResolved) bufProgressBeforeCache = true;
      signalBufChunk?.();
    },
    fetchImpl: async () =>
      new Response(
        new ReadableStream({
          start(controller) {
            controller.enqueue(Uint8Array.of(10, 20));
            controller.enqueue(Uint8Array.of(30, 40));
            controller.close();
          },
        }),
        {status: 200, headers: {"content-length": "4"}},
      ),
  });
  let bufSettled = false;
  const bufPromise = bufLoader.fetchArrayBuffer("https://cdn.example.test/font.ttf").then(b => {
    bufSettled = true;
    return b;
  });
  await bufChunkSeen;
  assert.equal(bufProgressBeforeCache, true);
  assert.equal(bufSettled, false);
  releaseBufCache();
  assert.deepEqual([...new Uint8Array(await bufPromise)], [10, 20, 30, 40]);
  assert.equal(bufCacheResolved, true);
});

test("v0.7 Batch D.1: worker telemetry & audio ring stats have zero overhead when hidden and push 500ms snapshots when enabled", () => {
  // 1. Audio ring pump lock-free getRingStats (fillFrames, fillRatio, underrunCount)
  const audioSab = new SharedArrayBuffer(AUDIO_SAB_BYTES);
  const ctrl = new Int32Array(audioSab, 0, 16);
  const pump = createAudioRingPump({emitDiagnostic: () => {}});
  pump.attach({audioSab, audioPort: null, onWake: () => {}});
  Atomics.store(ctrl, AUDIO_CTRL_WRITE_POS, 2048);
  Atomics.store(ctrl, AUDIO_CTRL_READ_POS, 512);
  Atomics.store(ctrl, AUDIO_CTRL_UNDERRUNS, 7);
  const stats = pump.getRingStats();
  assert.equal(stats.fillFrames, 1536);
  assert.equal(stats.capacityFrames, AUDIO_RING_FRAMES - 1);
  assert.ok(stats.fillRatio > 0.18 && stats.fillRatio < 0.2);
  assert.equal(stats.underrunCount, 7);

  // 2. Worker telemetry: 0 WASM snapshots & 0 postMessage calls while hidden
  const posted = [];
  const timers = new Map();
  let nextTimerId = 1;
  let wasmTelemetryCalls = 0;
  let fakeNow = 1000;
  const mockSession = {
    telemetry_snapshot_json() {
      wasmTelemetryCalls += 1;
      return JSON.stringify({
        wolfWebVersion: "0.7.0",
        abi: "wolf-host-v1",
        backend: "WebGPU",
        deviceRecoveryCount: 1,
        frames: 120,
      });
    },
  };
  const telemetry = createWorkerTelemetry({
    post: msg => posted.push(msg),
    getSession: () => mockSession,
    getAudioStats: () => pump.getRingStats(),
    now: () => fakeNow,
    setIntervalFn: (fn, ms) => {
      const id = nextTimerId++;
      timers.set(id, {fn, ms});
      return id;
    },
    clearIntervalFn: id => {
      timers.delete(id);
    },
  });

  // Record 100 frames while hidden -> zero allocations/serializations/posts
  for (let i = 0; i < 100; i += 1) {
    fakeNow += 16.6667;
    telemetry.recordFrame(fakeNow, i === 99 ? 12.0 : 2.0);
  }
  assert.equal(telemetry.isEnabled(), false);
  assert.equal(wasmTelemetryCalls, 0, "hidden HUD must perform 0 WASM telemetry serializations");
  assert.equal(posted.length, 0, "hidden HUD must post 0 telemetry messages");
  assert.equal(timers.size, 0, "hidden HUD must not arm any 500ms interval timer");

  // Enable HUD -> immediate push + 500ms periodic timer
  telemetry.setEnabled(true);
  assert.equal(telemetry.isEnabled(), true);
  assert.equal(wasmTelemetryCalls, 1);
  assert.equal(posted.length, 1);
  assert.equal(posted[0].type, "telemetry");
  assert.equal(posted[0].snapshot.backend, "WebGPU");
  assert.equal(posted[0].snapshot.performance.sampleCount, PERF_WINDOW_FRAMES);
  assert.ok(posted[0].snapshot.performance.fps >= 59 && posted[0].snapshot.performance.fps <= 61);
  assert.ok(posted[0].snapshot.performance.p95FrameMs >= 2.0);
  assert.equal(posted[0].snapshot.audioRing.underrunCount, 7);
  assert.equal(timers.size, 1);
  const [[, timerEntry]] = [...timers.entries()];
  assert.equal(timerEntry.ms, TELEMETRY_PUSH_INTERVAL_MS);

  // Trigger periodic tick
  timerEntry.fn();
  assert.equal(wasmTelemetryCalls, 2);
  assert.equal(posted.length, 2);

  // Disable HUD -> clears timer and stops posting
  telemetry.setEnabled(false);
  assert.equal(timers.size, 0);
  telemetry.close();
});

test("v0.7 Batch D.1: Diagnostics HUD mounts lazily (0 DOM hidden), supports optional shortcut, Copy/Download JSON, and full teardown", async () => {
  // Shortcut parsing & matching
  assert.equal(parseHudShortcut(null), null);
  assert.equal(parseHudShortcut(false), null);
  assert.equal(parseHudShortcut(""), null);
  const ctrlShiftD = parseHudShortcut("Ctrl+Shift+D");
  assert.deepEqual(ctrlShiftD, {ctrl: true, shift: true, alt: false, meta: false, key: "d"});
  assert.equal(
    matchesHudShortcut({ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, key: "D", code: "KeyD"}, ctrlShiftD),
    true,
  );
  assert.equal(
    matchesHudShortcut({ctrlKey: false, shiftKey: true, altKey: false, metaKey: false, key: "D", code: "KeyD"}, ctrlShiftD),
    false,
  );
  const f9 = parseHudShortcut("F9");
  assert.equal(matchesHudShortcut({key: "F9", code: "F9"}, f9), true);

  // Mini DOM harness
  const winListeners = new Map();
  let copiedText = "";
  let downloadedName = "";
  let clickedDownload = false;
  const makeEl = tag => {
    const el = {
      tagName: tag.toUpperCase(),
      style: {},
      attrs: {},
      children: [],
      parentNode: null,
      textContent: "",
      listeners: new Map(),
      setAttribute(k, v) {
        this.attrs[k] = String(v);
      },
      getAttribute(k) {
        return this.attrs[k] ?? null;
      },
      appendChild(node) {
        node.parentNode = this;
        this.children.push(node);
        return node;
      },
      remove() {
        if (this.parentNode) {
          this.parentNode.children = this.parentNode.children.filter(c => c !== this);
          this.parentNode = null;
        }
      },
      addEventListener(name, fn) {
        if (!this.listeners.has(name)) this.listeners.set(name, []);
        this.listeners.get(name).push(fn);
      },
      click() {
        if (this.tagName === "A") {
          downloadedName = this.download;
          clickedDownload = true;
        } else {
          for (const fn of this.listeners.get("click") || []) fn({});
        }
      },
    };
    return el;
  };
  const body = makeEl("body");
  const win = {
    navigator: {
      clipboard: {
        async writeText(text) {
          copiedText = text;
        },
      },
    },
    addEventListener(name, fn) {
      if (!winListeners.has(name)) winListeners.set(name, []);
      winListeners.get(name).push(fn);
    },
    removeEventListener(name, fn) {
      const list = winListeners.get(name);
      if (list) winListeners.set(name, list.filter(f => f !== fn));
    },
  };
  const doc = {body, defaultView: win, createElement: makeEl};
  const canvas = {ownerDocument: doc, parentElement: body};

  let dialogOpen = false;
  const visibilityEvents = [];
  const sampleReport = {schemaVersion: DIAGNOSTIC_REPORT_SCHEMA_VERSION, ok: true};
  const hud = createDiagnosticsHud(canvas, {
    shortcut: "Ctrl+Shift+D",
    isDialogOpen: () => dialogOpen,
    exportReport: async () => sampleReport,
    onVisibilityChange: v => visibilityEvents.push(v),
  });

  // Hidden by default -> 0 HUD DOM nodes!
  assert.equal(hud.isVisible(), false);
  assert.equal(body.children.length, 0);

  // Ignored while modal dialog is open or editable target is focused
  dialogOpen = true;
  for (const fn of winListeners.get("keydown") || []) {
    fn({ctrlKey: true, shiftKey: true, key: "D", code: "KeyD", preventDefault() {}, stopPropagation() {}});
  }
  assert.equal(hud.isVisible(), false);
  dialogOpen = false;
  for (const fn of winListeners.get("keydown") || []) {
    fn({
      ctrlKey: true,
      shiftKey: true,
      key: "D",
      code: "KeyD",
      target: {tagName: "INPUT"},
      preventDefault() {},
      stopPropagation() {},
    });
  }
  assert.equal(hud.isVisible(), false);

  // Trigger shortcut -> mounts HUD DOM node & notifies worker
  for (const fn of winListeners.get("keydown") || []) {
    fn({ctrlKey: true, shiftKey: true, key: "D", code: "KeyD", preventDefault() {}, stopPropagation() {}});
  }
  assert.equal(hud.isVisible(), true);
  assert.equal(body.children.length, 1);
  assert.deepEqual(visibilityEvents, [true]);
  const root = body.children[0];
  assert.equal(root.getAttribute("data-wolf-debug-hud"), "true");

  // Update telemetry rows
  hud.update({
    backend: "WebGPU",
    deviceRecoveryCount: 2,
    viewport: [640, 480],
    renderScale: 2,
    performance: {fps: 59.8, avgFrameMs: 1.5, p95FrameMs: 3.2},
    textureCache: {usedBytes: 8 * 1024 * 1024, budgetBytes: 128 * 1024 * 1024, evictionCount: 3},
    textureAtlas: {activePages: 2, maxPages: 4, utilization: 0.42},
    bakedFilterCache: {usedBytes: 2 * 1024 * 1024, hitRate: 0.91},
    audioRing: {fillFrames: 4096, capacityFrames: 8183, fillRatio: 0.5, underrunCount: 1},
    soundfontStatus: "loaded",
    video: {activeStreams: 1, residentBytes: 4 * 1024 * 1024},
    compat: {
      cosmetic: 2,
      assetMissing: 1,
      logicHazard: 0,
      recent: [
        ...Array.from({length: 23}, (_, i) => ({
          code: `OPTIONAL_EXTERNAL_OPCODE_${i}`,
          severity: "warning",
          risk: "cosmetic",
          count: 1,
        })),
        {
          code: "MISSING_PICTURE_ASSET",
          severity: "warning",
          risk: "assetMissing",
          opcode: 150,
          count: 2,
        },
        {
          code: "secret.sav",
          severity: "warning",
          risk: "logicHazard",
          count: 1,
        },
      ],
    },
    stuckDetector: {consecutiveStuckTicks: 12, thresholdTicks: 600, lastSeverity: null},
    gameMetadata: {
      wolfGeneration: "v3.50",
      binaryHeaderVersion: 369,
      archiveFormat: "single_dxa",
      encryptionProfiles: ["dxa_v8_wolfcrypt"],
      inferredEncoding: "utf-8",
    },
  });
  const findByAttr = (node, attr, val) => {
    if (node.getAttribute?.(attr) === val) return node;
    for (const c of node.children || []) {
      const hit = findByAttr(c, attr, val);
      if (hit) return hit;
    }
    return null;
  };
  assert.match(findByAttr(root, "data-wolf-hud-row", "perf").textContent, /FPS: 59\.8/);
  assert.match(findByAttr(root, "data-wolf-hud-row", "backend").textContent, /WebGPU \(rec: 2\)/);
  assert.match(findByAttr(root, "data-wolf-hud-row", "vram").textContent, /Atlas: 2\/4p 42%/);
  assert.match(findByAttr(root, "data-wolf-hud-row", "audio").textContent, /SF2: loaded/);
  const recentText = findByAttr(root, "data-wolf-hud-row", "recent").textContent;
  assert.match(recentText, /MISSING_PICTURE_ASSET\(op=150\)×2/);
  assert.match(recentText, /UNKNOWN_CODE/);
  assert.equal(recentText.includes("secret.sav"), false, "HUD recent list must sanitize non-allowlisted codes");
  assert.equal(
    recentText.replace(/^Recent:\s*/, "").split(", ").length,
    20,
    "HUD recent list must cap at 20 deduplicated entries",
  );
  assert.match(findByAttr(root, "data-wolf-hud-row", "game").textContent, /v3\.50 \(369\)/);

  // Copy JSON & Download JSON buttons
  const origCreateUrl = URL.createObjectURL;
  const origRevokeUrl = URL.revokeObjectURL;
  URL.createObjectURL = () => "blob:mock-report";
  URL.revokeObjectURL = () => {};
  try {
    findByAttr(root, "data-wolf-hud-action", "copy").click();
    await new Promise(r => setTimeout(r, 10));
    assert.deepEqual(JSON.parse(copiedText), sampleReport);

    findByAttr(root, "data-wolf-hud-action", "download").click();
    await new Promise(r => setTimeout(r, 10));
    assert.equal(clickedDownload, true);
    assert.equal(downloadedName, "wolf-diagnostic-report.json");
  } finally {
    URL.createObjectURL = origCreateUrl;
    URL.revokeObjectURL = origRevokeUrl;
  }

  // Hide -> removes DOM node & notifies worker; dispose removes keydown listener
  hud.setVisible(false);
  assert.equal(hud.isVisible(), false);
  assert.equal(body.children.length, 0);
  assert.deepEqual(visibilityEvents, [true, false]);
  hud.dispose();
  assert.equal((winListeners.get("keydown") || []).length, 0);
});

test("v0.7 Batch D.2: sanitizeDiagnosticReport enforces strict privacy allowlist against all sentinel secrets", () => {
  const SENTINELS = [
    "SECRET_OP122_INPUT",
    "SECRET_SAVE_VAR_TEXT",
    "/home/alice/private/game.zip",
    "C:\\Users\\Bob\\secret.sav",
    "Bearer eyJSECRET",
    "https://host/x?token=SECRET",
    "file:///Users/alice/secret.wolf",
    "alice",
    "eyJSECRET",
    "secret.sav",
  ];

  const poisoned = {
    schemaVersion: "attacker-override",
    generatedAt: "https://host/x?token=SECRET",
    wolfWebVersion: "0.7.0",
    abi: "wolf-host-v1",
    backend: "webgpu",
    deviceRecoveryCount: 2,
    frames: 3600,
    targetFps: 60,
    viewport: [640, 480],
    renderScale: 2,
    // Poisoned extra top-level keys simulating accidental leaks of sensitive session state:
    title: "SECRET_SAVE_VAR_TEXT",
    identity: "/home/alice/private/game.zip",
    saveVars: {s1: "SECRET_SAVE_VAR_TEXT", input: "SECRET_OP122_INPUT"},
    textInput: "SECRET_OP122_INPUT",
    authHeader: "Bearer eyJSECRET",
    wasmURL: "https://host/x?token=SECRET",
    savePath: "C:\\Users\\Bob\\secret.sav",
    fileUrl: "file:///Users/alice/secret.wolf",
    textureCache: {usedBytes: 4194304, budgetBytes: 134217728, residentEntries: 18, hits: 99, evictionCount: 4, path: "/home/alice/private/game.zip"},
    textureAtlas: {enabled: true, activePages: 1, maxPages: 4, residentBytes: 16777216, packedEntries: 42, utilization: 0.3125},
    bakedFilterCache: {usedBytes: 524288, hits: 19, misses: 1, hitRate: 0.95, evictions: 0},
    performance: {fps: 59.94, avgFrameMs: 1.82, p95FrameMs: 4.15, sampleCount: 60},
    audioRing: {fillFrames: 3072, capacityFrames: 8183, fillRatio: 0.3754, underrunCount: 0},
    soundfontStatus: "loaded",
    video: {activeStreams: 1, residentBytes: 2097152, url: "https://host/x?token=SECRET"},
    compat: {
      cosmetic: 3,
      assetMissing: 2,
      logicHazard: 1,
      recent: [
        {
          code: "MISSING_PICTURE_ASSET",
          severity: "warning",
          risk: "assetMissing",
          opcode: 150,
          count: 2,
          message: "op=150: /home/alice/private/game.zip SECRET_SAVE_VAR_TEXT",
          sourceContext: "C:\\Users\\Bob\\secret.sav Bearer eyJSECRET",
        },
        {
          code: "https://host/x?token=SECRET",
          severity: "Bearer eyJSECRET",
          risk: "SECRET_OP122_INPUT",
          opcode: "not-a-number",
          count: 1,
        },
        {
          code: "/home/alice/private/game.zip",
          severity: "error",
          risk: "logicHazard",
          count: 4,
        },
      ],
    },
    stuckDetector: {
      thresholdTicks: 600,
      consecutiveStuckTicks: 45,
      unansweredInputTicks: 0,
      reportedCount: 1,
      lastSeverity: "stuck",
      activeFiberCount: 2,
      summary: "SECRET_OP122_INPUT /home/alice/private/game.zip",
      nonZeroVars: {s0: "SECRET_SAVE_VAR_TEXT"},
      waitStack: [
        {
          fiberId: 1,
          kind: "Main",
          waitType: "TextInput",
          programId: "CE:12",
          pc: 8,
          stackDepth: 2,
          buffer: "SECRET_OP122_INPUT",
        },
        {
          fiberId: 2,
          kind: "Bearer eyJSECRET",
          waitType: "SECRET_SAVE_VAR_TEXT",
          programId: "C:\\Users\\Bob\\secret.sav",
          pc: 3,
          stackDepth: 1,
        },
      ],
    },
    gameMetadata: {
      binaryHeaderVersion: 369,
      behaviorVersion: 369,
      wolfGeneration: "v3.50",
      isUtf8: true,
      hadGuidelinesNotice: true,
      archiveFormat: "single_dxa",
      encryptionProfiles: ["dxa_v8_wolfcrypt", "Bearer eyJSECRET", "/home/alice/private/game.zip"],
      archiveCount: 1,
      hasWolfxFiles: false,
      inferredEncoding: "utf-8",
      title: "SECRET_SAVE_VAR_TEXT",
    },
    capabilities: {
      ...probeBrowserCapabilities({
        navigator: {gpu: {requestAdapter() {}}, hardwareConcurrency: 8, userAgent: "Bearer eyJSECRET /home/alice/private/game.zip"},
        WebGL2RenderingContext: function () {},
        OffscreenCanvas: function () {},
        SharedArrayBuffer: function () {},
        crossOriginIsolated: true,
        AudioWorkletNode: function () {},
        caches: {open() {}},
        devicePixelRatio: 2,
      }),
      cookie: "Bearer eyJSECRET",
    },
  };

  const report = sanitizeDiagnosticReport(poisoned);
  const serialized = JSON.stringify(report);

  for (const secret of SENTINELS) {
    assert.equal(
      serialized.includes(secret),
      false,
      `sanitized diagnostic report leaked forbidden sentinel ${JSON.stringify(secret)}: ${serialized}`,
    );
  }

  // Verify legitimate structured fields survived intact.
  assert.equal(report.schemaVersion, DIAGNOSTIC_REPORT_SCHEMA_VERSION);
  assert.equal(report.runtime.wolfWebVersion, "0.7.0");
  assert.equal(report.renderer.backend, "WebGPU");
  assert.equal(report.renderer.deviceRecoveryCount, 2);
  assert.equal(report.renderer.textureCache.usedBytes, 4194304);
  assert.equal(report.renderer.textureAtlas.activePages, 1);
  assert.equal(report.renderer.textureAtlas.utilization, 0.3125);
  assert.equal(report.renderer.bakedFilterCache.hitRate, 0.95);
  assert.equal(report.audio.soundfontStatus, "loaded");
  assert.equal(report.video.activeStreams, 1);
  assert.equal(report.compat.recent.length, 3);
  assert.equal(report.compat.recent[0].code, "MISSING_PICTURE_ASSET");
  assert.equal(report.compat.recent[0].opcode, 150);
  assert.equal(report.compat.recent[1].code, "UNKNOWN_CODE");
  assert.equal(report.compat.recent[2].code, "UNKNOWN_CODE");
  assert.equal(report.stuckDetector.waitStack[0].programId, "CE:12");
  assert.equal(report.stuckDetector.waitStack[1].programId, null);
  assert.equal(report.stuckDetector.waitStack[1].kind, "Unknown");
  assert.deepEqual(report.gameMetadata.encryptionProfiles, ["dxa_v8_wolfcrypt"]);
  assert.equal(report.capabilities.webgpu, true);
  assert.equal(report.capabilities.hardwareConcurrency, 8);
});

test("v0.7 Batch D.1/D.2: host create() wires debugHud, setDebugHudVisible, isDebugHudVisible, and exportDiagnosticReport while hidden", async () => {
  let workerRef = null;

  await withMockHostEnv(
    (worker, msg) => {
      workerRef = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "webgl2",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 12,
        });
      } else if (msg.type === "export-diagnostic-report") {
        worker.emit({
          type: "result",
          id: msg.id,
          value: {
            wolfWebVersion: "0.7.0",
            abi: "wolf-host-v1",
            backend: "WebGL2",
            deviceRecoveryCount: 0,
            frames: 12,
            targetFps: 60,
            viewport: [640, 480],
            renderScale: 1,
            soundfontStatus: "none",
            compat: {cosmetic: 0, assetMissing: 0, logicHazard: 0, recent: []},
            secretLeakAttempt: "SECRET_OP122_INPUT /home/alice/private/game.zip",
          },
        });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const msgs = () => postedToWorker.map(p => p.msg);
      const canvas = makeCanvas();
      const bodyChildren = [];
      canvas.ownerDocument.body = {
        children: bodyChildren,
        appendChild(el) {
          el.parentNode = this;
          bodyChildren.push(el);
          return el;
        },
      };
      canvas.ownerDocument.createElement = tag => ({
        tagName: tag.toUpperCase(),
        style: {},
        attrs: {},
        children: [],
        textContent: "",
        parentNode: null,
        setAttribute(k, v) {
          this.attrs[k] = String(v);
        },
        getAttribute(k) {
          return this.attrs[k] ?? null;
        },
        appendChild(el) {
          el.parentNode = this;
          this.children.push(el);
          return el;
        },
        addEventListener() {},
        remove() {
          if (this.parentNode) {
            const idx = this.parentNode.children.indexOf(this);
            if (idx >= 0) this.parentNode.children.splice(idx, 1);
            this.parentNode = null;
          }
        },
      });

      const session = await create({
        canvas,
        files: [{path: "Data.wolf", sizeBytes: 64}],
        readFile: async (_p, _o, len) => new Uint8Array(len),
      });
      try {
        // Hidden by default: 0 DOM nodes, start.debugHud === false, 0 set-debug-hud messages
        assert.equal(session.isDebugHudVisible(), false);
        assert.equal(bodyChildren.length, 0);
        const startMsg = msgs().find(m => m.type === "start");
        assert.equal(startMsg.debugHud, false);
        assert.equal(msgs().some(m => m.type === "set-debug-hud"), false);

        // exportDiagnosticReport works while hidden and strips forbidden fields
        const report = await session.exportDiagnosticReport();
        assert.equal(report.schemaVersion, DIAGNOSTIC_REPORT_SCHEMA_VERSION);
        assert.equal(report.renderer.backend, "WebGL2");
        assert.equal(JSON.stringify(report).includes("SECRET_OP122_INPUT"), false);
        assert.equal(JSON.stringify(report).includes("/home/alice"), false);

        // Toggle HUD visible -> creates 1 DOM overlay & notifies worker
        session.setDebugHudVisible(true);
        assert.equal(session.isDebugHudVisible(), true);
        assert.equal(bodyChildren.length, 1);
        assert.deepEqual(
          msgs().filter(m => m.type === "set-debug-hud"),
          [{type: "set-debug-hud", visible: true}],
        );

        // Telemetry push updates HUD without error
        workerRef.emit({
          type: "telemetry",
          snapshot: {backend: "WebGL2", performance: {fps: 60, avgFrameMs: 1.1, p95FrameMs: 2.0}},
        });

        // Hide HUD -> removes DOM node & stops worker telemetry
        session.setDebugHudVisible(false);
        assert.equal(session.isDebugHudVisible(), false);
        assert.equal(bodyChildren.length, 0);
        assert.deepEqual(
          msgs().filter(m => m.type === "set-debug-hud"),
          [
            {type: "set-debug-hud", visible: true},
            {type: "set-debug-hud", visible: false},
          ],
        );
      } finally {
        await session.close();
      }
    },
  );
});

test("v0.7 Batch D.1 audit fix: pre-ready HUD shortcut toggle syncs set-debug-hud to worker after ready", async () => {
  let emitStarted = null;
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        emitStarted = () =>
          worker.emit({
            type: "started",
            backend: "webgl2",
            fontLoaded: true,
            fallbackFontLoaded: false,
            progress: false,
            revision: "0",
            changed: false,
            frames: 1,
          });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const winListeners = new Map();
      const canvas = makeCanvas();
      canvas.ownerDocument.defaultView.addEventListener = (name, fn) => {
        if (!winListeners.has(name)) winListeners.set(name, []);
        winListeners.get(name).push(fn);
      };
      canvas.ownerDocument.defaultView.removeEventListener = (name, fn) => {
        const list = winListeners.get(name);
        if (list) winListeners.set(name, list.filter(f => f !== fn));
      };
      const bodyChildren = [];
      canvas.ownerDocument.body = {
        children: bodyChildren,
        appendChild(el) {
          el.parentNode = this;
          bodyChildren.push(el);
          return el;
        },
      };
      canvas.ownerDocument.createElement = tag => ({
        tagName: tag.toUpperCase(),
        style: {},
        attrs: {},
        children: [],
        textContent: "",
        parentNode: null,
        setAttribute(k, v) {
          this.attrs[k] = String(v);
        },
        getAttribute(k) {
          return this.attrs[k] ?? null;
        },
        appendChild(el) {
          el.parentNode = this;
          this.children.push(el);
          return el;
        },
        addEventListener() {},
        remove() {
          if (this.parentNode) {
            const idx = this.parentNode.children.indexOf(this);
            if (idx >= 0) this.parentNode.children.splice(idx, 1);
            this.parentNode = null;
          }
        },
      });

      const createPromise = create({
        canvas,
        files: [{path: "Data.wolf", sizeBytes: 64}],
        readFile: async (_p, _o, len) => new Uint8Array(len),
        debugHud: false,
        debugHudShortcut: "F9",
      });

      // Wait until worker receives `start` (still pre-ready), then press F9 shortcut!
      for (let i = 0; i < 20 && !emitStarted; i += 1) {
        await new Promise(r => setTimeout(r, 5));
      }
      assert.ok(emitStarted, "expected start message before ready");
      for (const fn of winListeners.get("keydown") || []) {
        fn({key: "F9", code: "F9", preventDefault() {}, stopPropagation() {}});
      }
      assert.equal(bodyChildren.length, 1, "pre-ready shortcut mounts HUD immediately");

      emitStarted();
      const session = await createPromise;
      try {
        assert.equal(session.isDebugHudVisible(), true);
        const hudMsgs = postedToWorker.map(p => p.msg).filter(m => m.type === "set-debug-hud");
        assert.deepEqual(
          hudMsgs,
          [{type: "set-debug-hud", visible: true}],
          "pre-ready shortcut toggle must sync set-debug-hud=true to worker once ready",
        );
      } finally {
        await session.close();
      }
    },
  );
});

test("v0.7 line-budget guard: wolf-worker.mjs <= 398 lines and host/*.mjs <= 600 lines", async () => {
  const workerSrc = await readFile(new URL("../platform/web/wolf-worker.mjs", import.meta.url), "utf8");
  const workerLines = workerSrc.split("\n").length - (workerSrc.endsWith("\n") ? 1 : 0);
  assert.ok(
    workerLines <= 398,
    `platform/web/wolf-worker.mjs must stay <= 398 lines (got ${workerLines})`,
  );

  const hostDir = new URL("../platform/web/host/", import.meta.url);
  for (const name of await readdir(hostDir)) {
    if (!name.endsWith(".mjs")) continue;
    const src = await readFile(new URL(name, hostDir), "utf8");
    const lines = src.split("\n").length - (src.endsWith("\n") ? 1 : 0);
    assert.ok(lines <= 600, `platform/web/host/${name} must stay <= 600 lines (got ${lines})`);
  }
});

test("wolf.mjs forwards coreOptions.textHook copy to worker without detaching caller buffer", async () => {
  const original = Uint8Array.of(0x52, 0x54, 0x58, 0x54, 0x54, 0x48, 0x4b, 0x31);
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: true,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas, postedToWorker}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        textHook: original,
      });
      try {
        const startEntry = postedToWorker.find(e => e.msg.type === "start");
        assert.ok(startEntry, "expected start message");
        assert.ok(startEntry.msg.textHook instanceof ArrayBuffer);
        assert.deepEqual(Array.from(new Uint8Array(startEntry.msg.textHook)), Array.from(original));
        assert.ok(startEntry.transfer.includes(startEntry.msg.textHook));
        assert.equal(original.byteLength, 8, "caller Uint8Array must stay intact");
      } finally {
        await session.close();
      }
    },
  );
});

test("asset-bootstrap configures textHook before boot and preloads font.ttf when text_hook_font_priority() is true", async () => {
  const posted = [];
  const callOrder = [];
  const bridge = createLazyAssetBridge({
    post: msg => posted.push(msg),
    emitDiagnostic: () => {},
  });
  let fallbackRegistered = false;
  const fakeSession = {
    set_text_hook(bytes) {
      callOrder.push(`set_text_hook:${bytes.byteLength}`);
    },
    autoload_vfs_fonts() {
      callOrder.push("autoload_vfs_fonts");
      return 1;
    },
    font_face_count() {
      return 1; // Bundled Japanese font already loaded!
    },
    text_hook_font_priority() {
      return true;
    },
    is_fallback_font_registered() {
      return fallbackRegistered;
    },
    register_font(bytes, slot) {
      callOrder.push(`register_font:${bytes.byteLength}:${slot}`);
      fallbackRegistered = true;
    },
  };

  const hookBuf = Uint8Array.of(1, 2, 3, 4).buffer;
  bridge.configureFromStart(fakeSession, {canLoadFont: true, textHook: hookBuf});
  assert.deepEqual(callOrder, ["set_text_hook:4"]);

  const preBootPromise = bridge.ensurePreBootFonts(fakeSession);
  await new Promise(r => setTimeout(r, 5));
  assert.deepEqual(posted, [{type: "need-font"}]);
  bridge.handleFontPayload(fakeSession, {buffer: Uint8Array.of(9, 8, 7).buffer}, false);
  await preBootPromise;
  assert.deepEqual(callOrder, ["set_text_hook:4", "autoload_vfs_fonts", "register_font:3:undefined"]);
});

test("issue #119: host command dispatch + session.exportNativeSave wire options and decode bytes", async () => {
  const {createHostCommandDispatcher} = await import(
    new URL("../platform/web/worker/host-command-dispatch.mjs", import.meta.url)
  );
  const posted = [];
  const dispatch = createHostCommandDispatcher({post: msg => posted.push(msg)});

  const seenCalls = [];
  const fakeBytes = new Uint8Array([0x12, 0x34, 0x00, 0x09, 0xaa, 0x56, 0x55, 0xbb, 0x03]);
  const fakeB64 = Buffer.from(fakeBytes).toString("base64");
  const fakeSession = {
    export_native_sav_with_options_json(optsJson) {
      seenCalls.push({fn: "with_options", optsJson});
      return JSON.stringify({
        data: fakeB64,
        byteLength: fakeBytes.length,
        midEventLossyWarning: false,
        filename: "SaveData02.sav",
      });
    },
  };
  const res = dispatch.exportNativeSave(fakeSession, {slot: 2});
  assert.deepEqual(seenCalls, [{fn: "with_options", optsJson: JSON.stringify({slot: 2})}]);
  assert.equal(res.filename, "SaveData02.sav");
  assert.equal(res.byteLength, fakeBytes.length);
  assert.equal(res.midEventLossyWarning, false);

  // Fallback to legacy export_native_sav_json() when options omitted.
  const legacySession = {
    export_native_sav_json() {
      return JSON.stringify({
        data: fakeB64,
        byteLength: fakeBytes.length,
        midEventLossyWarning: true,
        filename: "SaveData01.sav",
      });
    },
  };
  const legacyRes = dispatch.exportNativeSave(legacySession);
  assert.equal(legacyRes.midEventLossyWarning, true);
  assert.throws(() => dispatch.exportNativeSave(null), /WOLF_STOPPED/);

  // Verify wolf.mjs exposes session.exportNativeSave and decodes base64 to Uint8Array.
  const wolfSrc = await readFile(new URL("../platform/web/wolf.mjs", import.meta.url), "utf8");
  assert.match(wolfSrc, /exportNativeSave:\s*async\s*\(options\s*=\s*null\)/);
  assert.match(wolfSrc, /command\(\s*"export-native-save"/);
  const workerSrc = await readFile(new URL("../platform/web/wolf-worker.mjs", import.meta.url), "utf8");
  assert.match(workerSrc, /case\s*"export-native-save":/);
});

test("wolf.mjs stops frame capture and cancels frame loop after HTML5 video decode error", async () => {
  let mainWorker = null;
  const videoFrames = [];
  const videoErrors = [];
  let createdVideo = null;
  let cancelledVfc = [];
  let vfcCallback = null;

  await withMockHostEnv(
    (worker, msg) => {
      mainWorker = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      } else if (msg.type === "video-frame") {
        videoFrames.push(msg);
      } else if (msg.type === "video-error") {
        videoErrors.push(msg);
      }
    },
    async ({makeCanvas}) => {
      const canvas = makeCanvas();
      canvas.ownerDocument.createElement = tag => {
        if (tag === "video") {
          createdVideo = {
            playsInline: false,
            preload: "",
            loop: false,
            muted: false,
            src: "",
            error: null,
            readyState: 4,
            videoWidth: 16,
            videoHeight: 16,
            currentTime: 0.0,
            pausedCount: 0,
            requestVideoFrameCallback(cb) {
              vfcCallback = cb;
              return 42;
            },
            cancelVideoFrameCallback(handle) {
              cancelledVfc.push(handle);
            },
            play: () => Promise.resolve(),
            pause() {
              this.pausedCount += 1;
            },
            load() {},
            removeAttribute() {},
          };
          return createdVideo;
        }
        return {
          width: 0,
          height: 0,
          getContext: () => ({
            drawImage() {},
            getImageData: (_x, _y, w, h) => ({data: new Uint8ClampedArray(w * h * 4)}),
          }),
        };
      };

      const session = await create({
        canvas,
        files: [],
        readFile: async () => new Uint8Array(),
      });
      try {
        mainWorker.emit({
          type: "video-open",
          pictureId: 801,
          path: "Picture/suimen_loop.mp4",
          looping: true,
          buffer: new Uint8Array([0, 0, 0, 0x18, 0x66, 0x74, 0x79, 0x70]).buffer,
        });
        await new Promise(r => setTimeout(r, 10));
        // Simulate ANGLE EGL firing loadeddata (black frame) BEFORE onerror.
        createdVideo.onloadeddata();
        await new Promise(r => setTimeout(r, 5));
        assert.equal(videoFrames.length, 1, "expected pre-error frame on loadeddata");

        createdVideo.error = {code: 3, message: "PIPELINE_ERROR_DECODE"};
        createdVideo.onerror();
        await new Promise(r => setTimeout(r, 5));
        assert.deepEqual(cancelledVfc, [42], "video.onerror must cancel pending vfc handle");
        assert.equal(videoErrors.length, 1);
        assert.equal(videoErrors[0].pictureId, 801);
        assert.equal(videoErrors[0].code, "UNSUPPORTED_VIDEO_CODEC");

        // Subsequent events or stale callbacks MUST NOT upload frames after video-error.
        createdVideo.onseeked();
        createdVideo.onloadeddata();
        vfcCallback?.();
        await new Promise(r => setTimeout(r, 5));
        assert.equal(videoFrames.length, 1, "no frames may be uploaded after video.onerror");
      } finally {
        await session.close();
      }
    },
  );
});

test("v0.8 Batch A.4: viewport-manager restores initial aspectRatio on dispose and asset-loader skips 0-byte streaming chunks", async () => {
  // 1. viewport-manager.mjs saves and symmetrically restores canvas.style.aspectRatio on dispose().
  const initialStyle = {
    aspectRatio: "16 / 9",
    objectFit: "cover",
    objectPosition: "50% 50%",
    imageRendering: "auto",
    width: "640px",
    height: "360px",
  };
  const canvas = {
    width: 320,
    height: 240,
    parentElement: {
      style: {},
      getBoundingClientRect: () => ({width: 800, height: 600}),
    },
    ownerDocument: {
      defaultView: {
        devicePixelRatio: 1,
        innerWidth: 800,
        innerHeight: 600,
        addEventListener() {},
        removeEventListener() {},
      },
      addEventListener() {},
      removeEventListener() {},
    },
    style: {...initialStyle},
    getBoundingClientRect: () => ({width: 640, height: 360}),
  };
  const vm = createViewportManager(canvas, {scalingMode: "fit"});
  vm.applyLayout({width: 320, height: 240});
  assert.equal(canvas.style.aspectRatio, "320 / 240");
  vm.dispose();
  assert.equal(canvas.style.aspectRatio, "16 / 9");
  assert.equal(canvas.style.objectFit, "cover");
  assert.equal(canvas.style.width, "640px");
  assert.equal(canvas.style.height, "360px");

  // Also verify empty initial aspectRatio restores to "".
  const emptyCanvas = {...canvas, style: {...initialStyle, aspectRatio: ""}};
  const vmEmpty = createViewportManager(emptyCanvas, {scalingMode: "integer"});
  vmEmpty.applyLayout({width: 640, height: 480});
  assert.equal(emptyCanvas.style.aspectRatio, "640 / 480");
  vmEmpty.dispose();
  assert.equal(emptyCanvas.style.aspectRatio, "");

  // 2. asset-loader.mjs wrapResponseForStreamingProgress loops past 0-byte chunks without stalling.
  const minimalWasm = Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00);
  const chunkA = minimalWasm.subarray(0, 4);
  const chunkB = minimalWasm.subarray(4, 8);
  const rawChunks = [
    new Uint8Array(0),
    new Uint8Array(0),
    chunkA,
    new Uint8Array(0),
    chunkB,
    new Uint8Array(0),
  ];
  let idx = 0;
  const zeroChunkStream = new ReadableStream({
    pull(controller) {
      if (idx < rawChunks.length) {
        controller.enqueue(rawChunks[idx++]);
      } else {
        controller.close();
      }
    },
  });
  const progressEvents = [];
  let compiledBytes = null;
  const loader = createAssetLoader({
    assetCache: "off",
    onLoadProgress: ev => progressEvents.push(ev),
    fetchImpl: async () =>
      new Response(zeroChunkStream, {
        status: 200,
        headers: {"content-type": "application/wasm", "content-length": String(minimalWasm.byteLength)},
      }),
    wasmImpl: {
      async compileStreaming(respPromise) {
        const resp = await respPromise;
        compiledBytes = new Uint8Array(await resp.arrayBuffer());
        return {streaming: true};
      },
      async compile(buf) {
        compiledBytes = new Uint8Array(buf);
        return {streaming: false};
      },
    },
  });
  const result = await loader.compileWasm("https://example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.equal(result.streamed, true);
  assert.equal(result.module.streaming, true);
  assert.deepEqual(Array.from(compiledBytes), Array.from(minimalWasm));
  assert.deepEqual(
    progressEvents.map(ev => ev.loadedBytes),
    [4, 8],
    "0-byte chunks must be skipped without stalling or emitting duplicate progress events",
  );
});

test("v0.8 Batch C: asset-loader fromCache progress, monotonic video.peakResidentBytes, and browser_smoke parsers", async () => {
  const {createAssetLoader} = await import("../platform/web/host/asset-loader.mjs");
  const {sanitizeDiagnosticReport} = await import("../platform/web/host/diagnostic-report.mjs");
  const {
    assertValidSaveThumbnail,
    expectedRenderScale,
    parseArgs,
    parseBrowserInputScript,
  } = await import("./browser_smoke.mjs");

  // 1. asset-loader fromCache propagation on cache miss vs cache hit (versioned + ETag 304)
  const store = new Map();
  const mockCache = {
    async match(url) {
      const entry = store.get(url);
      return entry ? entry.clone() : undefined;
    },
    async put(url, resp) {
      const buf = await resp.arrayBuffer();
      store.set(
        url,
        new Response(buf, {status: resp.status, headers: resp.headers}),
      );
    },
  };
  const mockCaches = {
    async open() {
      return mockCache;
    },
  };
  const minimalWasm = Uint8Array.of(0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00);
  let networkCalls = 0;
  const progressA = [];
  const loaderVersioned = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v0.8.0-test",
    cachesImpl: mockCaches,
    onLoadProgress: ev => progressA.push(ev),
    fetchImpl: async () => {
      networkCalls += 1;
      return new Response(minimalWasm, {
        status: 200,
        headers: {
          "content-type": "application/wasm",
          "content-length": String(minimalWasm.byteLength),
          etag: '"v1"',
        },
      });
    },
    wasmImpl: {
      async compileStreaming(respPromise) {
        const r = await respPromise;
        await r.arrayBuffer();
        return {ok: true};
      },
      async compile(buf) {
        return {len: buf.byteLength};
      },
    },
  });

  // First load: network miss -> fromCache === false
  await loaderVersioned.compileWasm("https://example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.equal(networkCalls, 1);
  assert.ok(progressA.length > 0);
  assert.equal(progressA.every(ev => ev.fromCache === false), true);

  // Second load: Cache API hit -> fromCache === true, zero extra network calls
  const progressB = [];
  const loaderHit = createAssetLoader({
    assetCache: "auto",
    assetCacheVersion: "v0.8.0-test",
    cachesImpl: mockCaches,
    onLoadProgress: ev => progressB.push(ev),
    fetchImpl: async () => {
      networkCalls += 1;
      throw new Error("should not hit network on versioned cache hit");
    },
    wasmImpl: {
      async compileStreaming(respPromise) {
        const r = await respPromise;
        await r.arrayBuffer();
        return {ok: true};
      },
    },
  });
  await loaderHit.compileWasm("https://example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.equal(networkCalls, 1);
  assert.ok(progressB.length > 0);
  assert.equal(progressB.every(ev => ev.fromCache === true), true);

  // ETag 304 revalidation -> fromCache === true on fetchArrayBuffer
  const progress304 = [];
  const loaderEtag = createAssetLoader({
    assetCache: "auto",
    cachesImpl: mockCaches,
    onLoadProgress: ev => progress304.push(ev),
    fetchImpl: async (_url, init) => {
      if (init?.headers?.["If-None-Match"] === '"v1"') {
        return new Response(null, {status: 304});
      }
      return new Response(minimalWasm, {
        status: 200,
        headers: {"content-length": String(minimalWasm.byteLength), etag: '"v1"'},
      });
    },
  });
  await loaderEtag.fetchArrayBuffer("https://example.test/wolf_bg.wasm", {asset: "wolf_bg.wasm"});
  assert.ok(progress304.length > 0);
  assert.equal(progress304.every(ev => ev.fromCache === true), true);

  // 2. diagnostic-report video.peakResidentBytes allowlist & monotonic tracking in wolf.mjs
  const sanitizedPeak = sanitizeDiagnosticReport({
    video: {
      activeStreams: 0,
      residentBytes: 0,
      peakResidentBytes: 1_048_576,
      secretPath: "/tmp/do-not-leak.ogv",
    },
  });
  assert.deepEqual(sanitizedPeak.video, {
    activeStreams: 0,
    residentBytes: 0,
    peakResidentBytes: 1_048_576,
  });
  // If peakResidentBytes < residentBytes or missing, sanitizeDiagnosticReport promotes >= residentBytes.
  const sanitizedFloor = sanitizeDiagnosticReport({
    video: {activeStreams: 1, residentBytes: 524_288, peakResidentBytes: -5},
  });
  assert.equal(sanitizedFloor.video.peakResidentBytes, 524_288);

  // Live host session test: OGV stream peaks at 2 MiB then closes to 0 -> peakResidentBytes stays 2 MiB,
  // and load-progress message forwards `fromCache` cleanly.
  const hostProgressEvents = [];
  let ogvWorkerMock = null;
  let mainWorkerMock = null;
  await withMockHostEnv(
    (worker, msg) => {
      if (worker.opts?.name === "Retrom WOLF OGV") {
        ogvWorkerMock = worker;
        if (msg.type === "init") {
          worker.emit({type: "ready"});
        } else if (msg.type === "open") {
          worker.emit({
            type: "opened",
            pictureId: msg.pictureId,
            width: 32,
            height: 24,
            fps: 30,
            durationMs: 1000,
            hasAudio: false,
            audioSampleRate: 0,
            generation: 1,
            residentBytes: 2_097_152,
            ogvStats: {activeStreams: 1, residentBytes: 2_097_152},
          });
        } else if (msg.type === "close") {
          worker.emit({
            type: "closed",
            pictureId: msg.pictureId,
            ogvStats: {activeStreams: 0, residentBytes: 0},
          });
        }
        return;
      }
      mainWorkerMock = worker;
      if (msg.type === "start") {
        worker.emit({
          type: "load-progress",
          phase: "wasm",
          asset: "wolf_bg.wasm",
          loadedBytes: 1024,
          totalBytes: 1024,
          fromCache: true,
        });
        worker.emit({
          type: "started",
          backend: "webgl2",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 10,
        });
      } else if (msg.type === "export-diagnostic-report") {
        worker.emit({
          type: "result",
          id: msg.id,
          value: {
            wolfWebVersion: "0.7.0",
            abi: "wolf-host-v1",
            backend: "WebGL2",
            frames: 10,
            viewport: [320, 240],
          },
        });
      }
    },
    async ({makeCanvas}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [{path: "Data/Picture/intro.ogv", size: 4096}],
        readFile: async () => new Uint8Array(64),
        loadOgvDecoder: async () => minimalWasm.slice().buffer,
        onLoadProgress: ev => hostProgressEvents.push(ev),
      });
      try {
        assert.equal(hostProgressEvents.length, 1);
        assert.equal(hostProgressEvents[0].fromCache, true);
        assert.equal(hostProgressEvents[0].asset, "wolf_bg.wasm");

        // Open OGV stream -> peaks at 2 MiB
        const oggTheora = new Uint8Array(48);
        oggTheora.set([0x4f, 0x67, 0x67, 0x53], 0);
        oggTheora.set([0x80, 0x74, 0x68, 0x65, 0x6f, 0x72, 0x61], 28);
        mainWorkerMock.emit({
          type: "video-open",
          pictureId: 7,
          path: "Data/Picture/intro.ogv",
          looping: false,
          vmTimeMs: 0,
          buffer: oggTheora.buffer,
        });
        await new Promise(r => setTimeout(r, 20));
        assert.ok(ogvWorkerMock !== null);
        const midReport = await session.exportDiagnosticReport();
        assert.equal(midReport.video.activeStreams, 1);
        assert.equal(midReport.video.residentBytes, 2_097_152);
        assert.equal(midReport.video.peakResidentBytes, 2_097_152);

        // Close OGV stream -> activeStreams & residentBytes return to 0, peakResidentBytes stays 2 MiB!
        mainWorkerMock.emit({type: "video-close", pictureId: 7});
        await new Promise(r => setTimeout(r, 20));
        const postReport = await session.exportDiagnosticReport();
        assert.equal(postReport.video.activeStreams, 0);
        assert.equal(postReport.video.residentBytes, 0);
        assert.equal(postReport.video.peakResidentBytes, 2_097_152);
      } finally {
        await session.close();
      }
    },
  );

  // 3. browser_smoke.mjs parseBrowserInputScript & parseArgs unit tests
  assert.deepEqual(parseBrowserInputScript(""), {events: [], scriptEndMs: 0});
  const parsed = parseBrowserInputScript(
    "15:confirm:4, 250ms:enter:100ms, 30:key:0xD3:2, 40:mouse:160:120:6, 50:click:100:80, 60:rclick:200:90:120ms, 70:mouse:12:34:middle:3",
  );
  assert.equal(parsed.events.length, 7);
  assert.deepEqual(parsed.events[0], {
    kind: "key",
    startMs: 250,
    holdMs: 67,
    code: "KeyZ",
    key: "z",
  });
  assert.deepEqual(parsed.events[1], {
    kind: "key",
    startMs: 250,
    holdMs: 100,
    code: "Enter",
    key: "Enter",
  });
  assert.deepEqual(parsed.events[2], {
    kind: "key",
    startMs: 500,
    holdMs: 33,
    code: "Delete",
    key: "Delete",
    dik: 0xd3,
  });
  assert.deepEqual(parsed.events[3], {
    kind: "pointer",
    startMs: 667,
    holdMs: 100,
    x: 160,
    y: 120,
    button: "move",
  });
  assert.deepEqual(parsed.events[4], {
    kind: "pointer",
    startMs: 833,
    holdMs: 33,
    x: 100,
    y: 80,
    button: "left",
  });
  assert.deepEqual(parsed.events[5], {
    kind: "pointer",
    startMs: 1000,
    holdMs: 120,
    x: 200,
    y: 90,
    button: "right",
  });
  assert.deepEqual(parsed.events[6], {
    kind: "pointer",
    startMs: 1167,
    holdMs: 50,
    x: 12,
    y: 34,
    button: "middle",
  });
  assert.equal(parsed.scriptEndMs, 1217);

  for (const badSpec of [
    "10:confirm:0",
    "10:confirm:0ms",
    "10:bogus:2",
    "10:confirm",
    "10:confirm:2,",
    "-5:confirm:2",
    "10:key:999:2",
    "10:key:0x77:2",
    "10:click:NaN:10",
    "10:mouse:10:20:bogus:2",
  ]) {
    assert.throws(() => parseBrowserInputScript(badSpec), `expected syntax error for ${badSpec}`);
  }

  const parsedShort = parseArgs([
    "--candidate",
    "/tmp/cand",
    "--input-script",
    "15:confirm:4",
    "--scaling-mode",
    "integer",
    "--max-dpr",
    "2",
    "--allow-compat-warnings",
    "--http-wasm",
    "--dump-diag-report",
    "/tmp/diag.json",
    "--game-path",
    "/tmp/game.zip",
  ]);
  assert.equal(parsedShort.candidate, "/tmp/cand");
  assert.equal(parsedShort.gamePath, "/tmp/game.zip");
  assert.equal(parsedShort.gameZip, "/tmp/game.zip");
  assert.equal(parsedShort.dumpDiagReport, "/tmp/diag.json");
  assert.equal(parsedShort.scalingMode, "integer");
  assert.equal(parsedShort.maxDpr, 2);
  assert.equal(parsedShort.allowCompatWarnings, true);
  assert.equal(parsedShort.httpWasm, true);
  assert.equal(parsedShort.ticksWaitMs, 900);

  const parsedLong = parseArgs(["--candidate", "/tmp/cand", "--input-script", "60:confirm:30"]);
  assert.equal(parsedLong.ticksWaitMs, 2000);

  const parsedExplicitWait = parseArgs([
    "--candidate",
    "/tmp/cand",
    "--input-script",
    "60:confirm:30",
    "--wait-ms",
    "1200",
  ]);
  assert.equal(parsedExplicitWait.ticksWaitMs, 1200);

  for (const badArgs of [
    [],
    ["--candidate", "/tmp/cand", "--scaling-mode", "bogus"],
    ["--candidate", "/tmp/cand", "--max-dpr", "0"],
    ["--candidate", "/tmp/cand", "--encoding", "latin9"],
    ["--candidate", "/tmp/cand", "--wait-ms", "-1"],
    ["--candidate", "/tmp/cand", "--unknown-flag"],
    ["--candidate"],
  ]) {
    assert.throws(() => parseArgs(badArgs), `expected parseArgs error for ${JSON.stringify(badArgs)}`);
  }

  // Decision #3: parseArgs --encoding + createLazyAssetBridge.configureFromStart + host create() textEncoding wire-through.
  assert.equal(parseArgs(["--candidate", "/tmp/cand", "--encoding", "cp932"]).encoding, "cp932");
  assert.equal(parseArgs(["--candidate", "/tmp/cand", "--encoding", "utf-8"]).encoding, "utf8");
  assert.equal(parseArgs(["--candidate", "/tmp/cand", "--encoding", "GBK"]).encoding, "gbk");
  assert.equal(parseArgs(["--candidate", "/tmp/cand"]).encoding, null);

  const {createLazyAssetBridge} = await import("../platform/web/worker/asset-bootstrap.mjs");
  const seenEncodings = [];
  const bridge = createLazyAssetBridge({post: () => {}, emitDiagnostic: () => {}});
  bridge.configureFromStart(
    {
      set_text_encoding(enc) {
        seenEncodings.push(enc);
      },
    },
    {textEncoding: "cp932"},
  );
  assert.deepEqual(seenEncodings, ["cp932"]);
  // Gracefully skips when session lacks set_text_encoding or textEncoding is omitted.
  bridge.configureFromStart({}, {textEncoding: "gbk"});
  bridge.configureFromStart({set_text_encoding(enc) { seenEncodings.push(enc); }}, {});
  assert.deepEqual(seenEncodings, ["cp932"]);

  const startMessages = [];
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        startMessages.push(msg);
        worker.emit({
          type: "started",
          backend: "webgl2",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      }
    },
    async ({makeCanvas}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        textEncoding: "gbk",
      });
      await session.close();
      const defaultSession = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
      });
      await defaultSession.close();
    },
  );
  assert.equal(startMessages.length, 2);
  assert.equal(startMessages[0].textEncoding, "gbk");
  assert.equal(startMessages[1].textEncoding, "auto");

  // Save thumbnail render-scale validation honors runtime `diagReport.runtime.renderScale`
  // (e.g. WOLF Pro `854x480` with `cfg[14]=2` 2x supersampling -> `1708x960`) while rejecting mismatches.
  assert.equal(expectedRenderScale({width: 854, height: 480}, {runtime: {renderScale: 2}}), 2);
  assert.equal(expectedRenderScale({width: 854, height: 480}, null), 1);
  assert.equal(expectedRenderScale({width: 320, height: 240}, null), 2);
  assertValidSaveThumbnail({
    shotIsPng: true,
    size: {width: 854, height: 480},
    shotWidth: 1708,
    shotHeight: 960,
    nonBlackPixels: 500_000,
    brightPixels: 250_000,
    diagReport: {runtime: {renderScale: 2}},
  });
  assert.throws(
    () =>
      assertValidSaveThumbnail({
        shotIsPng: true,
        size: {width: 854, height: 480},
        shotWidth: 854,
        shotHeight: 480,
        nonBlackPixels: 100_000,
        brightPixels: 50_000,
        diagReport: {runtime: {renderScale: 2}},
      }),
    /expected screenshot width 1708/,
  );
  assert.throws(
    () =>
      assertValidSaveThumbnail({
        shotIsPng: true,
        size: {width: 854, height: 480},
        shotWidth: 1708,
        shotHeight: 960,
        nonBlackPixels: 500_000,
        brightPixels: 250_000,
        diagReport: {runtime: {renderScale: 1}},
      }),
    /expected screenshot width 854/,
  );
});

test("wolf-worker.mjs start() aborts cleanly without leaking WolfWebSession or ports when close arrives at any await point", async () => {
  const vm = await import("node:vm");
  const workerSrc = await loadInlinedWorkerSource("file:///wolf-worker.mjs");

  const runCloseRaceAt = async stage => {
    const events = [];
    const posted = [];
    let releaseStage = null;
    const gate = new Promise(resolve => {
      releaseStage = resolve;
    });
    let stageReachedResolve = null;
    const stageReached = new Promise(resolve => {
      stageReachedResolve = resolve;
    });
    let sessionSeq = 0;

    class RaceSession {
      constructor() {
        this.id = ++sessionSeq;
        events.push(`constructed#${this.id}`);
      }
      mount_sab_files() {
        events.push(`mount#${this.id}`);
        return "{}";
      }
      has_game_dat() {
        return true;
      }
      autoload_vfs_fonts() {}
      font_face_count() {
        return stage === "font" ? 0 : 1;
      }
      boot_game() {
        events.push(`boot#${this.id}`);
        return "{}";
      }
      target_fps() {
        return 60;
      }
      viewport_width() {
        return 640;
      }
      viewport_height() {
        return 480;
      }
      backing_width() {
        return 640;
      }
      backing_height() {
        return 480;
      }
      async attach_canvas() {
        events.push(`attach_start#${this.id}`);
        if (stage === "attach") {
          stageReachedResolve();
          await gate;
        }
        events.push(`attach_end#${this.id}`);
        return "software2d";
      }
      step_frame() {
        events.push(`step#${this.id}`);
        return 1;
      }
      render_audio(out) {
        out.fill(0);
      }
      cursor_visible() {
        return true;
      }
      poll_text_input_json() {
        return "";
      }
      take_video_commands_json() {
        return "";
      }
      take_haptic_commands_json() {
        return "";
      }
      take_stuck_reports_json() {
        return "";
      }
      needs_fallback_font() {
        return false;
      }
      needs_soundfont() {
        return false;
      }
      exit_requested() {
        return false;
      }
      save_status_json() {
        return '{"progress":false,"revision":"0","changed":false}';
      }
      is_fallback_font_registered() {
        return false;
      }
      close() {
        events.push(`close#${this.id}`);
      }
      free() {
        events.push(`free#${this.id}`);
      }
    }

    let audioPortClosed = false;
    const audioPort = {
      set onmessage(_) {},
      close() {
        audioPortClosed = true;
      },
    };
    const sandbox = {
      SharedArrayBuffer,
      Int32Array,
      Uint8Array,
      Float32Array,
      Atomics,
      Map,
      Number,
      Math,
      String,
      Boolean,
      Array,
      JSON,
      Error,
      Promise,
      performance,
      console,
      setTimeout: () => 0,
      clearTimeout: () => {},
      postMessage: m => {
        posted.push(m);
        if (stage === "font" && m.type === "need-font") {
          stageReachedResolve();
        }
      },
      onmessage: null,
      navigator:
        stage === "gpu-probe"
          ? {
              gpu: {
                async requestAdapter() {
                  stageReachedResolve();
                  await gate;
                  return null;
                },
              },
            }
          : undefined,
      __wolfBundledWasmInit: async () => {
        if (stage === "wasm") {
          stageReachedResolve();
          await gate;
        }
      },
      __wolfBundledWolfWebSession: RaceSession,
    };
    sandbox.globalThis = sandbox;
    vm.runInNewContext(workerSrc, sandbox);

    const startPromise = sandbox.onmessage({
      data: {
        type: "start",
        files: [],
        canvas: {},
        shared: new SharedArrayBuffer(16 + 1024),
        audioSab: new SharedArrayBuffer(64 * 1024),
        audioPort,
        wasmURL: "wolf.wasm",
        renderer: stage === "gpu-probe" ? "auto" : "software2d",
        canLoadFont: stage === "font",
      },
    });

    await stageReached;
    await sandbox.onmessage({data: {type: "close"}});
    releaseStage();
    await startPromise;
    return {events, posted, audioPortClosed};
  };

  // Scenario A: close while awaiting loadWasmModule() -> zero session construction/mount/leak.
  const wasmRace = await runCloseRaceAt("wasm");
  assert.deepEqual(wasmRace.events, [], `expected no session events after wasm-stage close, got ${JSON.stringify(wasmRace.events)}`);
  assert.deepEqual(wasmRace.posted, []);
  assert.equal(wasmRace.audioPortClosed, true);

  // Close while awaiting pre-boot fallback font -> constructed session is closed & freed.
  const fontRace = await runCloseRaceAt("font");
  assert.ok(fontRace.events.includes("close#1") && fontRace.events.includes("free#1"));
  assert.equal(fontRace.events.some(e => e.startsWith("boot#") || e.startsWith("step#")), false);
  assert.equal(fontRace.posted.some(m => m.type === "started" || m.type === "failure"), false);
  assert.equal(fontRace.audioPortClosed, true);

  // Close while awaiting negotiateRendererPreference() WebGPU probe -> closed & freed, no attach_canvas.
  const gpuRace = await runCloseRaceAt("gpu-probe");
  assert.ok(gpuRace.events.includes("close#1") && gpuRace.events.includes("free#1"));
  assert.equal(gpuRace.events.some(e => e.startsWith("attach_") || e.startsWith("step#")), false);
  assert.equal(gpuRace.posted.some(m => m.type === "started" || m.type === "failure"), false);
  assert.equal(gpuRace.audioPortClosed, true);

  // Scenario B: close while awaiting session.attach_canvas() -> deferred close/free after attach settles,
  // zero step_frame/null-deref, zero "started"/"failure" messages, audioPort closed.
  const attachRace = await runCloseRaceAt("attach");
  assert.ok(attachRace.events.includes("attach_start#1") && attachRace.events.includes("attach_end#1"));
  assert.ok(attachRace.events.includes("close#1") && attachRace.events.includes("free#1"));
  assert.ok(
    attachRace.events.indexOf("attach_end#1") < attachRace.events.indexOf("close#1"),
    "attach_canvas must settle before calling session.close()/free() to avoid wasm-bindgen aliasing errors",
  );
  assert.equal(attachRace.events.some(e => e.startsWith("step#")), false);
  assert.equal(attachRace.posted.some(m => m.type === "started" || m.type === "failure"), false);
  assert.equal(attachRace.audioPortClosed, true);
});

test("audio-host.mjs closes both MessageChannel ports and audio-worklet.mjs closes feedPort & stops processing on close", async () => {
  const vm = await import("node:vm");
  const {openAudio} = await import("../platform/web/host/audio-host.mjs");
  const workletSrc = await readFile(new URL("../platform/web/audio-worklet.mjs", import.meta.url), "utf8");

  let ProcessorCtor = null;
  const workletSandbox = {
    SharedArrayBuffer,
    Int32Array,
    Float32Array,
    Atomics,
    Math,
    AudioWorkletProcessor: class {
      constructor() {
        this.port = {onmessage: null};
      }
    },
    registerProcessor(_name, ctor) {
      ProcessorCtor = ctor;
    },
  };
  vm.runInNewContext(workletSrc, workletSandbox);
  assert.equal(typeof ProcessorCtor, "function");

  let p1Closed = false;
  let p2Closed = false;
  let nodePortClosed = false;
  const nodeMessages = [];
  const origAudioCtx = globalThis.AudioContext;
  const origAudioWorkletNode = globalThis.AudioWorkletNode;
  const origMessageChannel = globalThis.MessageChannel;
  const workletProc = new ProcessorCtor();

  try {
    globalThis.MessageChannel = class {
      constructor() {
        this.port1 = {
          postMessage() {},
          close() {
            p1Closed = true;
          },
        };
        this.port2 = {
          postMessage() {},
          close() {
            p2Closed = true;
          },
        };
      }
    };
    globalThis.AudioContext = class {
      constructor() {
        this.sampleRate = 48000;
        this.state = "suspended";
        this.destination = {};
        this.audioWorklet = {async addModule() {}};
      }
      createGain() {
        return {gain: {value: 1}, connect() {}, disconnect() {}};
      }
      async resume() {
        this.state = "running";
      }
      async suspend() {
        this.state = "suspended";
      }
      async close() {
        this.state = "closed";
      }
    };
    globalThis.AudioWorkletNode = class {
      constructor() {
        this.port = {
          postMessage(msg) {
            nodeMessages.push(msg);
            workletProc.port.onmessage?.({data: msg});
          },
          close() {
            nodePortClosed = true;
          },
        };
      }
      connect() {}
      disconnect() {}
    };

    const audio = await openAudio("blob:audio-worklet");
    assert.equal(p1Closed, false);
    assert.equal(p2Closed, false);
    const outL = new Float32Array(128);
    const outR = new Float32Array(128);
    assert.equal(workletProc.process([], [[outL, outR]]), true);

    await audio.close();
    assert.equal(p1Closed, true, "audio.close() must close channel.port1 (and worklet feedPort)");
    assert.equal(p2Closed, true, "audio.close() must close channel.port2");
    assert.equal(nodePortClosed, true, "audio.close() must close node.port");
    assert.equal(nodeMessages[nodeMessages.length - 1]?.type, "close");
    assert.equal(
      workletProc.process([], [[outL, outR]]),
      false,
      "AudioWorkletProcessor.process() must return false after close so browser reclaims the node",
    );
  } finally {
    globalThis.AudioContext = origAudioCtx;
    globalThis.AudioWorkletNode = origAudioWorkletNode;
    globalThis.MessageChannel = origMessageChannel;
  }
});

test("wolf.mjs forwards screenshot options and Rust wasm_api.rs exports every WolfWebSession method used by JS workers", async () => {
  // 1. wolf.mjs session.screenshot(options) forwards {format, quality} to the worker.
  const screenshotCmds = [];
  await withMockHostEnv(
    (worker, msg) => {
      if (msg.type === "start") {
        worker.emit({
          type: "started",
          backend: "software2d",
          fontLoaded: true,
          fallbackFontLoaded: false,
          progress: false,
          revision: "0",
          changed: false,
          frames: 1,
        });
      } else if (msg.type === "screenshot") {
        screenshotCmds.push(msg.options ?? null);
        worker.emit({type: "result", id: msg.id, value: new Blob([Uint8Array.of(0xff, 0xd8)], {type: "image/jpeg"})});
      }
    },
    async ({makeCanvas}) => {
      const session = await create({
        canvas: makeCanvas(),
        files: [],
        readFile: async () => new Uint8Array(),
        virtualKeys: false,
      });
      try {
        await session.screenshot();
        await session.screenshot({format: "jpeg", quality: 80});
      } finally {
        await session.close();
      }
    },
  );
  assert.deepEqual(screenshotCmds, [null, {format: "jpeg", quality: 80}]);

  // 2. Static Rust<->JS WASM ABI contract guard: every `session.<method>` / `activeSession.<method>`
  //    referenced in wolf-worker.mjs and platform/web/worker/*.mjs must exist inside a balanced
  //    `impl WolfWebSession { ... }` block in crates/wolf-web/src/wasm_api.rs (ignoring trailing pub fns).
  const extractImplBlocks = src => {
    const stripped = src.replace(/\/\*[\s\S]*?\*\//g, m => "\n".repeat((m.match(/\n/g) || []).length)).replace(/\/\/[^\n]*/g, "");
    const blocks = [];
    for (const match of stripped.matchAll(/\bimpl\s+WolfWebSession\s*\{/g)) {
      let i = match.index + match[0].length;
      let depth = 1;
      while (i < stripped.length && depth > 0) {
        const ch = stripped[i];
        if (ch === '"') {
          i += 1;
          while (i < stripped.length) {
            if (stripped[i] === "\\") { i += 2; continue; }
            if (stripped[i] === '"') { i += 1; break; }
            i += 1;
          }
          continue;
        }
        if (ch === "'" && i + 2 < stripped.length) {
          if (stripped[i + 1] === "\\" && i + 3 < stripped.length) {
            const endQ = stripped.indexOf("'", i + 2);
            if (endQ !== -1 && endQ - i <= 8) { i = endQ + 1; continue; }
          } else if (stripped[i + 2] === "'") {
            i += 3;
            continue;
          }
        }
        if (ch === "{") depth += 1;
        else if (ch === "}") {
          depth -= 1;
          if (depth === 0) { blocks.push(stripped.slice(match.index + match[0].length, i)); break; }
        }
        i += 1;
      }
    }
    return blocks;
  };
  // Verify brace-matching stops at the closing `}` and never counts trailing `pub fn` outside `impl WolfWebSession`.
  const syntheticBlocks = extractImplBlocks(
    'impl WolfWebSession { pub fn real_fn(&mut self) { let _ = "{"; } }\npub fn trailing_outside() {}\n',
  );
  assert.equal(syntheticBlocks.length, 1);
  assert.ok(syntheticBlocks[0].includes("real_fn") && !syntheticBlocks[0].includes("trailing_outside"));

  const wasmApiSrc = await readFile(
    new URL("../crates/wolf-web/src/wasm_api.rs", import.meta.url),
    "utf8",
  );
  const implBlocks = extractImplBlocks(wasmApiSrc);
  assert.ok(implBlocks.length >= 1, "wasm_api.rs must define impl WolfWebSession");
  const exported = new Set(["free"]);
  for (const block of implBlocks) {
    for (const match of block.matchAll(/\bpub\s+(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(/g)) {
      exported.add(match[1]);
    }
  }
  assert.ok(exported.has("set_viewport_layout"), "wasm_api.rs must export set_viewport_layout");
  assert.ok(exported.has("screenshot_jpeg"), "wasm_api.rs must export screenshot_jpeg");
  assert.equal(exported.has("host_abi"), false, "top-level pub fn host_abi must not be treated as WolfWebSession method");

  const workerFiles = [
    "../platform/web/wolf-worker.mjs",
    "../platform/web/worker/asset-bootstrap.mjs",
    "../platform/web/worker/audio-ring-pump.mjs",
    "../platform/web/worker/host-command-dispatch.mjs",
    "../platform/web/worker/sab-content-io.mjs",
    "../platform/web/worker/telemetry.mjs",
  ];
  for (const rel of workerFiles) {
    const src = (await readFile(new URL(rel, import.meta.url), "utf8"))
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .replace(/\/\/[^\n]*/g, "");
    for (const match of src.matchAll(/\b(?:session|activeSession)\??\.([a-z_][a-z0-9_]*)\b/g)) {
      assert.ok(
        exported.has(match[1]),
        `${rel} references WolfWebSession.${match[1]} which is missing from crates/wolf-web/src/wasm_api.rs`,
      );
    }
  }
});

test("wolf-worker.mjs defers host messages during attach_canvas() to prevent aliasing and always frees even if close() throws", async () => {
  const vm = await import("node:vm");
  const workerSrc = (await readFile(new URL("../platform/web/wolf-worker.mjs", import.meta.url), "utf8"))
    .replace(/^\s*import\s+[\s\S]*?;\s*$/gm, "")
    .replaceAll("import.meta.url", '"https://test.local/wolf-worker.mjs"');

  const makeWorkerHarness = ({closeThrows = false} = {}) => {
    const events = [];
    const posted = [];
    let inAttach = false;
    let releaseAttach = () => {};
    let markAttachEntered = () => {};
    const attachEntered = new Promise(r => { markAttachEntered = r; });

    const assertNotAliasing = method => {
      if (inAttach) {
        throw new Error(`WASM_ALIASING_REENTRANCY: ${method} called while attach_canvas() in flight`);
      }
      events.push(method);
    };

    class AliasGuardedSession {
      mount_sab_files() { return JSON.stringify({mounted: 0}); }
      autoload_vfs_fonts() { return 1; }
      needs_fallback_font() { return false; }
      font_face_count() { return 1; }
      is_fallback_font_registered() { return false; }
      boot_game() { return JSON.stringify({title: "t"}); }
      viewport_width() { return 320; }
      viewport_height() { return 240; }
      target_fps() { return 60; }
      async attach_canvas() {
        inAttach = true;
        events.push("attach_start");
        markAttachEntered();
        await new Promise(r => { releaseAttach = r; });
        events.push("attach_end");
        inAttach = false;
        return "software2d";
      }
      set_paused(v) { assertNotAliasing(`set_paused:${v}`); }
      set_volume(v) { assertNotAliasing(`set_volume:${v}`); }
      set_viewport_layout(w, h, d) { assertNotAliasing(`set_viewport_layout:${w}x${h}@${d}`); }
      acknowledge_save(r) { assertNotAliasing(`acknowledge_save:${r}`); }
      set_key(k, d) { assertNotAliasing(`set_key:${k}:${d}`); }
      export_save_json() { assertNotAliasing("export_save_json"); return JSON.stringify({revision: "1", data: "{}"}); }
      screenshot_png() { assertNotAliasing("screenshot_png"); return Uint8Array.of(0x89, 0x50, 0x4e, 0x47); }
      step_frame() { assertNotAliasing("step_frame"); return 1; }
      exit_requested() { return false; }
      save_status_json() { return JSON.stringify({progress: false, revision: "1", changed: false}); }
      close() {
        assertNotAliasing("close");
        if (closeThrows) throw new Error("close boom");
      }
      free() {
        assertNotAliasing("free");
      }
    }

    const sandbox = {
      console,
      performance,
      setTimeout,
      clearTimeout,
      SharedArrayBuffer,
      Int32Array,
      Float32Array,
      Uint8Array,
      Atomics,
      Blob,
      postMessage(msg) { posted.push(msg); },
      createSabContentIo: () => ({configure() {}, async attachSyncReaders() {}, closeSyncReaders() {}, readAt() { return 0; }}),
      createAudioRingPump: () => ({attach() {}, setActive() {}, syncAudioResetGen() {}, resetErrorBackoff() {}, pumpAudioRing() {}, close() {}, getRingStats: () => ({})}),
      createHostCommandDispatcher: () => ({
        emitDiagnostic() {},
        readSaveStatus: () => ({progress: false, revision: "1", changed: false}),
        syncViewport() {},
        applyInputEvent(sess, input) { sess?.set_key(input?.keyIndex ?? 0, Boolean(input?.down)); },
        dispatchPostTick() {},
        dispatchHapticCommands() {},
        async captureScreenshot(sess) { return new Blob([sess.screenshot_png()], {type: "image/png"}); },
      }),
      createWorkerTelemetry: () => ({setEnabled() {}, recordFrame() {}, close() {}, buildSnapshot: () => ({})}),
      applyViewportLayout: (sess, msg) => sess?.set_viewport_layout(msg.backingWidth, msg.backingHeight, msg.effectiveDpr),
      createLazyAssetBridge: () => ({
        configureFromStart() {},
        async ensurePreBootFonts() {},
        isFallbackFontLoaded: () => false,
        pollLazyRequests() {},
        rejectPendingFontWaiter() {},
      }),
      mountAndValidateGameFiles: sess => JSON.parse(sess.mount_sab_files()),
      negotiateRendererPreference: async () => "software2d",
      resolveBootViewport: () => ({initialWidth: 320, initialHeight: 240}),
      resolveTargetFps: () => 60,
      createAssetLoader: () => ({async compileWasm() { return {module: {}}; }}),
      __wolfBundledWasmInit: async () => {},
      __wolfBundledWolfWebSession: AliasGuardedSession,
    };
    sandbox.globalThis = sandbox;
    vm.runInNewContext(workerSrc, sandbox);

    const startPromise = sandbox.onmessage({
      data: {
        type: "start",
        files: [],
        canvas: {},
        shared: new SharedArrayBuffer(16 + 1024),
        audioSab: new SharedArrayBuffer(64 * 1024),
        audioPort: {close() {}},
        wasmURL: "wolf.wasm",
        renderer: "software2d",
      },
    });
    return {sandbox, startPromise, attachEntered, releaseAttach: () => releaseAttach(), events, posted};
  };

  // 1. Messages arriving during attach_canvas() are deferred until attach settles (zero aliasing),
  //    then drained cleanly in arrival order.
  const h1 = makeWorkerHarness();
  await h1.attachEntered;
  await h1.sandbox.onmessage({data: {type: "volume", value: 0.5}});
  await h1.sandbox.onmessage({data: {type: "viewport-layout", backingWidth: 640, backingHeight: 480, effectiveDpr: 2}});
  await h1.sandbox.onmessage({data: {type: "input", input: {keyIndex: 4, down: true}}});
  await h1.sandbox.onmessage({data: {type: "acknowledge", revision: "1"}});
  await h1.sandbox.onmessage({data: {type: "export", id: 10}});
  await h1.sandbox.onmessage({data: {type: "screenshot", id: 11}});
  await h1.sandbox.onmessage({data: {type: "pause", id: 12}});
  // Nothing may have touched the session before attach_canvas() settles!
  assert.deepEqual(h1.events, ["attach_start"]);
  h1.releaseAttach();
  await h1.startPromise;
  const attachEndIdx = h1.events.indexOf("attach_end");
  assert.ok(attachEndIdx > 0);
  for (const expected of [
    "set_volume:0.5",
    "set_viewport_layout:640x480@2",
    "set_key:4:true",
    "acknowledge_save:1",
    "export_save_json",
    "screenshot_png",
    "set_paused:true",
  ]) {
    assert.ok(
      h1.events.indexOf(expected) > attachEndIdx,
      `expected ${expected} to run after attach_end, events=${JSON.stringify(h1.events)}`,
    );
  }
  assert.equal(h1.posted.find(m => m.type === "result" && m.id === 10)?.value?.revision, "1");
  assert.equal(h1.posted.find(m => m.type === "result" && m.id === 11)?.value instanceof Blob, true);
  assert.equal(h1.posted.find(m => m.type === "result" && m.id === 12)?.error, undefined);
  assert.equal(h1.posted.some(m => m.type === "failure"), false);
  await h1.sandbox.onmessage({data: {type: "close", id: 13}});
  assert.ok(h1.events.includes("close") && h1.events.includes("free"));

  // 2. If close arrives while commands are queued during attachInFlight, queued command IDs are
  //    rejected with WOLF_STOPPED, and even when session.close() throws, session.free() still runs.
  const h2 = makeWorkerHarness({closeThrows: true});
  await h2.attachEntered;
  await h2.sandbox.onmessage({data: {type: "export", id: 20}});
  await h2.sandbox.onmessage({data: {type: "close", id: 21}});
  assert.deepEqual(h2.events, ["attach_start"]);
  assert.equal(h2.posted.find(m => m.type === "result" && m.id === 20)?.error, "WOLF_STOPPED");
  assert.equal(h2.posted.find(m => m.type === "result" && m.id === 21)?.error, undefined);
  h2.releaseAttach();
  await h2.startPromise;
  assert.ok(h2.events.indexOf("attach_end") < h2.events.indexOf("close"));
  assert.ok(h2.events.indexOf("close") < h2.events.indexOf("free"), "session.free() must still run when session.close() throws");
  assert.equal(h2.events.includes("export_save_json"), false);
  assert.equal(h2.posted.some(m => m.type === "started" || m.type === "failure"), false);
});
