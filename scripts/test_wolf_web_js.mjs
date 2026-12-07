import test from "node:test";
import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {readFile, readdir} from "node:fs/promises";
import {join} from "node:path";
import {gunzipSync} from "node:zlib";

import {abi, create, mapClientPointToLogical, mapStandardGamepad} from "../platform/web/wolf.mjs";

function makePad({connected = true, pressed = [], axes = [0, 0]} = {}) {
  const buttons = Array.from({length: 16}, (_, idx) => ({pressed: pressed.includes(idx)}));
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

  // Face buttons A(0)->301 (bit 4), B(1)->302 (bit 5), X(2)->303 (bit 6) map 1:1 with zero dpad side effects.
  for (let i = 0; i < 12; i += 1) {
    assert.deepEqual(mapStandardGamepad(makePad({pressed: [i]})), {
      connected: true,
      dpad: 0,
      buttons: 1 << (i + 4),
    });
  }

  // Left stick respects deadzone (0.35) and drives dpad only.
  assert.deepEqual(mapStandardGamepad(makePad({axes: [0.2, -0.2]})), {connected: true, dpad: 0, buttons: 0});
  assert.deepEqual(mapStandardGamepad(makePad({axes: [0.8, -0.8]})), {
    connected: true,
    dpad: 0x01 | 0x08,
    buttons: 0,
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
  assert.equal(manifest.files.length, 11);
  for (const row of manifest.files) {
    const payload = entries.get(row.path);
    assert.ok(payload);
    assert.equal(payload.length, row.size);
    assert.equal(createHash("sha256").update(payload).digest("hex"), row.sha256);
  }
  const sf2Row = manifest.files.find(r => r.path === "soundfont.sf2");
  assert.equal(sf2Row.sha256, "c5378b62028c920cb11e4803327983fee2f2cdff5dc89c708e39da417e51c854");

  // Verify self-contained blob-URL compatibility: zero top-level import statements in bundled JS!
  const wolfJs = entries.get("wolf.mjs").toString("utf8");
  const workerJs = entries.get("wolf-worker.mjs").toString("utf8");
  assert.equal(/^\s*import\b/m.test(wolfJs), false, "wolf.mjs must have zero static imports for blob: URLs");
  assert.equal(/^\s*import\b/m.test(workerJs), false, "wolf-worker.mjs must have zero static imports for blob: URLs");
  assert.ok(wolfJs.includes("createDialogController"), "wolf.mjs must inline dialogs.mjs");
  assert.ok(workerJs.includes("__wolfBundledWasmInit"), "wolf-worker.mjs must inline wasm-bindgen glue");
});
