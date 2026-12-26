#!/usr/bin/env node
// Real headless Chrome/Chromium COOP/COEP verification for built `wolf-web` candidates.
// Exercises SharedArrayBuffer, blob-URL module loading (matching retrom-runtime's loadCoreModule),
// Worker + WASM init, OffscreenCanvas rendering, AudioWorklet, Range reads, and zero console errors/warnings.

import assert from "node:assert/strict";
import {existsSync} from "node:fs";
import {mkdir, mkdtemp, readFile, rm, writeFile} from "node:fs/promises";
import http from "node:http";
import {createRequire} from "node:module";
import {tmpdir} from "node:os";
import {dirname, join, resolve} from "node:path";
import {execFile} from "node:child_process";
import {promisify} from "node:util";
import {deflateSync, gunzipSync} from "node:zlib";

const execFileAsync = promisify(execFile);

function parseArgs(argv) {
  const opts = {
    candidate: null,
    screenshot: null,
    gameZip: null,
    midiSmoke: false,
    ogvSmoke: false,
    bundledFont: false,
    legacyFontUrl: false,
    devWorkerGlue: null,
    renderer: "auto",
    ticksWaitMs: 900,
    chromiumPath: process.env.WOLF_CHROMIUM_PATH || null,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--candidate") opts.candidate = argv[++i];
    else if (arg === "--screenshot") opts.screenshot = argv[++i];
    else if (arg === "--game-zip") opts.gameZip = argv[++i];
    else if (arg === "--midi-smoke") opts.midiSmoke = true;
    else if (arg === "--ogv-smoke") opts.ogvSmoke = true;
    else if (arg === "--bundled-font") opts.bundledFont = true;
    else if (arg === "--legacy-font-url") opts.legacyFontUrl = true;
    else if (arg === "--dev-worker-glue") opts.devWorkerGlue = argv[++i];
    else if (arg === "--renderer") opts.renderer = argv[++i];
    else if (arg === "--wait-ms") opts.ticksWaitMs = Number(argv[++i]);
    else if (arg === "--chromium") opts.chromiumPath = argv[++i];
    else throw new Error(`Unknown argument: ${arg}`);
  }
  if (!opts.candidate) {
    throw new Error("Usage: browser_smoke.mjs --candidate <candidate-dir> [--screenshot <png>] [--game-zip <zip>]");
  }
  return opts;
}

function loadPlaywright() {
  const candidates = [
    process.env.NODE_PATH,
    "/home/sen/work/retrom-project/tools/host-browser-playwright-1.61.1/node_modules",
  ].filter(Boolean);
  for (const base of candidates) {
    const req = createRequire(join(base, "_placeholder.js"));
    try {
      return req("playwright");
    } catch {}
    try {
      return req("playwright-core");
    } catch {}
  }
  const req = createRequire(import.meta.url);
  return req("playwright");
}

function resolveChromiumExecutable(explicit) {
  if (explicit && existsSync(explicit)) return explicit;
  const known = [
    "/home/sen/work/retrom-project/tools/pfb-browser-playwright-1.61.1-linux-x64/retrom-chrome-for-testing",
    "/home/sen/work/retrom-project/tools/pfb-browser-node24.22.1-playwright1.61.1-linux-x64/retrom-chrome-for-testing",
  ];
  for (const p of known) {
    if (existsSync(p)) return p;
  }
  return undefined;
}

function unpackCandidateTarGz(gzBytes) {
  const tar = gunzipSync(gzBytes);
  const files = new Map();
  let offset = 0;
  while (offset + 512 <= tar.length) {
    const hdr = tar.subarray(offset, offset + 512);
    if (hdr.every(b => b === 0)) break;
    const nameEnd = hdr.indexOf(0);
    const name = hdr.subarray(0, nameEnd === -1 ? 100 : nameEnd).toString("utf8");
    const sizeEnd = hdr.subarray(124, 136).indexOf(0);
    const size = Number.parseInt(hdr.subarray(124, 124 + sizeEnd).toString("ascii").trim(), 8);
    const start = offset + 512;
    files.set(name, Buffer.from(tar.subarray(start, start + size)));
    offset = start + size + ((512 - (size % 512)) % 512);
  }
  return files;
}

// --- Tiny self-contained synthetic WOLF RPG Editor fixture (zero third-party assets) ---
function u32le(v) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(v >>> 0, 0);
  return b;
}
function i32le(v) {
  const b = Buffer.alloc(4);
  b.writeInt32LE(v | 0, 0);
  return b;
}
function i16le(v) {
  const b = Buffer.alloc(2);
  b.writeInt16LE(v | 0, 0);
  return b;
}
function pushBytes(chunks, buf) {
  chunks.push(u32le(buf.length), buf);
}
function pushStr(chunks, text) {
  const raw = Buffer.concat([Buffer.from(text, "utf8"), Buffer.from([0])]);
  pushBytes(chunks, raw);
}
function pushCmd(chunks, opcode, args, indent, strings) {
  chunks.push(Buffer.from([args.length + 1]), u32le(opcode));
  for (const a of args) chunks.push(i32le(a));
  chunks.push(Buffer.from([indent, strings.length]));
  for (const s of strings) pushStr(chunks, s);
  chunks.push(Buffer.from([0]));
}

function crc32(buf) {
  let c = 0xFFFFFFFF;
  for (let i = 0; i < buf.length; i += 1) {
    c ^= buf[i];
    for (let k = 0; k < 8; k += 1) {
      c = (c >>> 1) ^ (0xEDB88320 & -(c & 1));
    }
  }
  return (c ^ 0xFFFFFFFF) >>> 0;
}

function pngChunk(type, data) {
  const t = Buffer.from(type, "ascii");
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length, 0);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(Buffer.concat([t, data])), 0);
  return Buffer.concat([len, t, data, crc]);
}

function buildSolidPng(width, height, r, g, b, a = 255) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // RGBA
  const rowBytes = 1 + width * 4;
  const raw = Buffer.alloc(rowBytes * height);
  for (let y = 0; y < height; y += 1) {
    const row = y * rowBytes;
    raw[row] = 0;
    for (let x = 0; x < width; x += 1) {
      const p = row + 1 + x * 4;
      raw[p] = r;
      raw[p + 1] = g;
      raw[p + 2] = b;
      raw[p + 3] = a;
    }
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
    pngChunk("IHDR", ihdr),
    pngChunk("IDAT", deflateSync(raw)),
    pngChunk("IEND", Buffer.alloc(0)),
  ]);
}

function buildSyntheticSmf() {
  const track = Buffer.from([
    0x00, 0xC0, 0x00,
    0x00, 0x90, 69, 100,
    0x81, 0x70, 0x80, 69, 0,
    0x00, 0xFF, 0x2F, 0x00,
  ]);
  const hdr = Buffer.alloc(14);
  hdr.write("MThd", 0, "ascii");
  hdr.writeUInt32BE(6, 4);
  hdr.writeUInt16BE(0, 8);
  hdr.writeUInt16BE(1, 10);
  hdr.writeUInt16BE(480, 12);
  const trkHdr = Buffer.alloc(8);
  trkHdr.write("MTrk", 0, "ascii");
  trkHdr.writeUInt32BE(track.length, 4);
  return Buffer.concat([hdr, trkHdr, track]);
}

function buildSyntheticAsciiTtf(family = "SmokeAsciiFont") {
  const u16be = v => {
    const b = Buffer.alloc(2);
    b.writeUInt16BE(v & 0xffff, 0);
    return b;
  };
  const i16be = v => {
    const b = Buffer.alloc(2);
    b.writeInt16BE(v | 0, 0);
    return b;
  };
  const u32be = v => {
    const b = Buffer.alloc(4);
    b.writeUInt32BE(v >>> 0, 0);
    return b;
  };
  const head = Buffer.alloc(54);
  head.writeUInt32BE(0x00010000, 0);
  head.writeUInt32BE(0x5f0f3cf5, 12);
  head.writeUInt16BE(1000, 18);
  head.writeInt16BE(-200, 38);
  head.writeInt16BE(700, 40);
  head.writeInt16BE(800, 42);
  head.writeInt16BE(1, 50);

  const hhea = Buffer.alloc(36);
  hhea.writeUInt32BE(0x00010000, 0);
  hhea.writeInt16BE(800, 4);
  hhea.writeInt16BE(-200, 6);
  hhea.writeUInt16BE(700, 10);
  hhea.writeUInt16BE(3, 34);

  const maxp = Buffer.alloc(32);
  maxp.writeUInt32BE(0x00010000, 0);
  maxp.writeUInt16BE(3, 4);
  maxp.writeUInt16BE(4, 6);
  maxp.writeUInt16BE(1, 8);

  const hmtx = Buffer.concat([u16be(600), i16be(0), u16be(400), i16be(0), u16be(700), i16be(100)]);

  const g2Raw = Buffer.concat([
    i16be(1), i16be(100), i16be(0), i16be(600), i16be(700),
    u16be(3), u16be(0),
    Buffer.from([0x01, 0x01, 0x01, 0x01]),
    i16be(100), i16be(0), i16be(500), i16be(0),
    i16be(0), i16be(700), i16be(0), i16be(-700),
  ]);
  const g2 = Buffer.concat([g2Raw, Buffer.alloc((4 - (g2Raw.length % 4)) % 4)]);
  const loca = Buffer.concat([u32be(0), u32be(0), u32be(0), u32be(g2.length)]);

  // Format 4 cmap: ' ' (0x20) -> gid 1; printable ASCII 0x21..=0x7E -> gid 2 via glyphIdArray.
  const glyphIds = Buffer.alloc((0x7e - 0x21 + 1) * 2);
  for (let i = 0; i < 0x7e - 0x21 + 1; i += 1) glyphIds.writeUInt16BE(2, i * 2);
  const segCount = 3;
  const f4 = Buffer.concat([
    u16be(4), u16be(0), u16be(0), u16be(segCount * 2), u16be(4), u16be(1), u16be(segCount * 2 - 4),
    u16be(0x0020), u16be(0x007e), u16be(0xffff),
    u16be(0),
    u16be(0x0020), u16be(0x0021), u16be(0xffff),
    i16be((1 - 0x20) | 0), i16be(0), i16be(1),
    u16be(0), u16be(4), u16be(0), // segment 1 points 4 bytes ahead into glyphIds
    glyphIds,
  ]);
  f4.writeUInt16BE(f4.length, 2);
  const cmap = Buffer.concat([u16be(0), u16be(1), u16be(3), u16be(1), u32be(12), f4]);

  const utf16 = Buffer.alloc(family.length * 2);
  for (let i = 0; i < family.length; i += 1) utf16.writeUInt16BE(family.charCodeAt(i), i * 2);
  const name = Buffer.concat([
    u16be(0), u16be(1), u16be(18),
    u16be(3), u16be(1), u16be(0x0409), u16be(1), u16be(utf16.length), u16be(0),
    utf16,
  ]);

  const tables = [
    ["cmap", cmap], ["glyf", g2], ["head", head], ["hhea", hhea],
    ["hmtx", hmtx], ["loca", loca], ["maxp", maxp], ["name", name],
  ];
  const checksum = buf => {
    let s = 0;
    for (let i = 0; i < buf.length; i += 4) {
      const w = Buffer.alloc(4);
      buf.copy(w, 0, i, Math.min(i + 4, buf.length));
      s = (s + w.readUInt32BE(0)) >>> 0;
    }
    return s;
  };
  let cursor = 12 + tables.length * 16;
  const records = [];
  const payloads = [];
  for (const [tag, data] of tables) {
    const pad = (4 - (cursor % 4)) % 4;
    if (pad) { payloads.push(Buffer.alloc(pad)); cursor += pad; }
    records.push(Buffer.concat([Buffer.from(tag, "ascii"), u32be(checksum(data)), u32be(cursor), u32be(data.length)]));
    payloads.push(data);
    cursor += data.length;
  }
  return Buffer.concat([u32be(0x00010000), u16be(tables.length), u16be(128), u16be(3), u16be(0), ...records, ...payloads]);
}

const SYNTHETIC_MAGENTA_OGV_BASE64 = [
  "T2dnUwACAAAAAAAAAAB8F8g7AAAAAGprwFABKoB0aGVvcmEDAgEAAgACAAAgAAAgAAAAAAAKAAAAAQAAAQAAAQAAAABkwE9nZ1MA",
  "AgAAAAAAAAAAVwamCwAAAAD2FwFZAR4Bdm9yYmlzAAAAAAFAHwAAAAAAALA2AAAAAAAAmQFPZ2dTAAAAAAAAAAAAAHwXyDsBAAAA",
  "NWNPyQ4+////////////////iIF0aGVvcmEMAAAATGF2ZjYxLjcuMTAzAQAAAB8AAABlbmNvZGVyPUxhdmM2MS4xOS4xMDEgbGli",
  "dGhlb3JhgnRoZW9yYZ+TDMqqqqqqqIiIhmZmZmZkRERERERERAAAAAAAAAAAEW2uU2eSyPxWEvx4OVts5ir1aKtUKBMpJFoQ/nk5",
  "m41mUwl4slUpk4kkghkIfDwdjgajQYC8VioUCQRiIQh8PBwMhgLBQIg4FRba5TZ5LI/FYS/Hg5W2zmKvVoq1QoEykkWhD+eTmbjW",
  "ZTCXiyVSmTiSSCGQh8PB2OBqNBgLxWKhQJBGIhCHw8HAyGAsFAiDgUCw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw",
  "8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDw8PDAwPEhQUFQ0NDhESFRUUDg4PEhQVFRUOEBETFBUVFRARFBUVFRUVEhMUFR",
  "UVFRUUFRUVFRUVFRUVFRUVFRUVEAwLEBQZGxwNDQ4SFRwcGw4NEBQZHBwcDhATFhsdHRwRExkcHB4eHRQYGxwdHh4dGxwdHR4eHh",
  "4dHR0dHh4eHRALChAYKDM9DAwOExo6PDcODRAYKDlFOA4RFh0zV1A+EhYlOkRtZ00YIzdAUWhxXDFATldneXhlSFxfYnBkZ2MTEx",
  "MTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTEhIVGRoaGhoSFBYaGh",
  "oaGhUWGRoaGhoaGRoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhoaGhESFh8kJCQkEhQYIiQkJCQWGCEkJCQkJB",
  "8iJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQREhgvY2NjYxIVGkJjY2NjGBo4Y2NjY2MvQmNjY2NjY2NjY2",
  "NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjY2NjFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFRUVFR",
  "UVFRUVFRUVFRUVFRUVFRUVFRISEhUXGBkbEhIVFxgZGxwSFRcYGRscHRUXGBkbHB0dFxgZGxwdHR0YGRscHR0dHhkbHB0dHR4eGx",
  "wdHR0eHh4REREUFxocIBERFBcaHCAiERQXGhwgIiUUFxocICIlJRcaHCAiJSUlGhwgIiUlJSkcICIlJSUpKiAiJSUlKSoqEBAQFB",
  "gcICgQEBQYHCAoMBAUGBwgKDBAFBgcICgwQEAYHCAoMEBAQBwgKDBAQEBgICgwQEBAYIAoMEBAQGCAgAfF5cdH1e3Ow/L66wGmYn",
  "fIUbwdUTe3LMRbqON8B+5RJEvcGxkvrVUjTMrsXYhAnIwe0dTJfOYbWrDYyqUrz7dw/JO4hpmV2LsQQvkUeGq1BsZLx+cu5iV0e0",
  "eScJ91VIQYrmqfdVSK7GgjOU0oPaPOu5IcDK1mNvnD+K8LwS87f8Jx2mHtHnUkTGAurWZlNQa74ZLSFH9oF6FPGxzLsjQO5Qe0ed",
  "cpttd7BXBSqMCL4k/4tFrHIPuEQ7m1/uIWkbDMWVoDdOSuRQ9286kvVUlQjzOE6VrNguN4oRXYGkgcnih7t13/9kxvLYKQezwLTr",
  "O44sVmMPgMqORo1E0sm1/9SludkcWHwfJwTSybR4LeAz6ugWVgRaY8mV/9SluQmtHrzsBtRF/wPY+X0JuYTs+ltgrXAmlk10xQHm",
  "Tu9VSIAk1+vcvU4ml2oNzrNhEtQ3CysNP8UeR35wqpKUBdGdZMSjX4WVi8nJpdpHnbhzEIdx7mwf6W1FKAiucMXrWUWVjyRf23ch",
  "NtR9mIzDoT/6ZLYailAjhFlZuvPtSeZ+2oREubDoWmT3TguY+JHPdRVSLKxfKH3vgNqJ/9emeEYikGXDFNzaLjvTeGAL61mogOoe",
  "G3y6oU4rW55ydoj0lUTSR/mmRhPmF86uwIfzp3FtiufQCmppaHDlGE0r2iTzXIw3zBq5hvaTldjG4CPb9wdxAme0SyedVKczJ9At",
  "YbgPOzYKJvZZImsN7ecrxWZg5dR6ZLj/j4qpWsIA+vYwE+Tca9ounMIsrXMB4Stiib2SPQtZv+FVIpfEbzv8ncZoLBXc3YBqTG1H",
  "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",
  "YxRTSCFT1jFloXMUS4ZJCSVsTa50FkvomWOWMUYdY85aSp1j1jFFHWNSUkmhcxg6ZiVkFDpGxehifDA6laJCKL7H3lLpLYWKW4q9",
  "1xpT6y2EGEtpwQhhc+211dxKasUYY4wxxsXiUyiC0JBVAAABAABABAFCQ1YBAAoAAMJQDEVRgNCQVQBABgCAABRFcRTHcRxHkiTL",
  "AkJDVgEAQAAAAgAAKI7hKJIjSZJkWZZlWZameZaouaov+64u667t6roOhIasBADIAAAYhiGH3knMkFOQSSYpVcw5CKH1DjnlFGTS",
  "UsaYYoxRzpBTDDEFMYbQKYUQ1E45pQwiCENInWTOIEs96OBi5zgQGrIiAIgCAACMQYwhxpBzDEoGIXKOScggRM45KZ2UTEoorbSW",
  "SQktldYi55yUTkompbQWUsuklNZCKwUAAAQ4AAAEWAiFhqwIAKIAABCDkFJIKcSUYk4xh5RSjinHkFLMOcWYcowx6CBUzDHIHIRI",
  "KcUYc0455iBkDCrmHIQMMgEAAAEOAAABFkKhISsCgDgBAIMkaZqlaaJoaZooeqaoqqIoqqrleabpmaaqeqKpqqaquq6pqq5seZ5p",
  "eqaoqp4pqqqpqq5rqqrriqpqy6ar2rbpqrbsyrJuu7Ks256qyrapurJuqq5tu7Js664s27rkearqmabreqbpuqrr2rLqurLtmabr",
  "iqor26bryrLryratyrKua6bpuqKr2q6purLtyq5tu7Ks+6br6rbqyrquyrLu27au+7KtC7vourauyq6uq7Ks67It67Zs20LJ81TV",
  "M03X9UzTdVXXtW3VdW1bM03XNV1XlkXVdWXVlXVddWVb90zTdU1XlWXTVWVZlWXddmVXl0XXtW1Vln1ddWVfl23d92VZ133TdXVb",
  "lWXbV2VZ92Vd94VZt33dU1VbN11X103X1X1b131htm3fF11X11XZ1oVVlnXf1n1lmHWdMLqurqu27OuqLOu+ruvGMOu6MKy6bfyu",
  "rQvDq+vGseu+rty+j2rbvvDqtjG8um4cu7Abv+37xrGpqm2brqvrpivrumzrvm/runGMrqvrqiz7uurKvm/ruvDrvi8Mo+vquirL",
  "urDasq/Lui4Mu64bw2rbwu7aunDMsi4Mt+8rx68LQ9W2heHVdaOr28ZvC8PSN3a+AACAAQcAgAATykChISsCgDgBAAYhCBVjECrG",
  "IIQQUgohpFQxBiFjDkrGHJQQSkkhlNIqxiBkjknIHJMQSmiplNBKKKWlUEpLoZTWUmotptRaDKG0FEpprZTSWmopttRSbBVjEDLn",
  "pGSOSSiltFZKaSlzTErGoKQOQiqlpNJKSa1lzknJoKPSOUippNJSSam1UEproZTWSkqxpdJKba3FGkppLaTSWkmptdRSba21WiPG",
  "IGSMQcmck1JKSamU0lrmnJQOOiqZg5JKKamVklKsmJPSQSglg4xKSaW1kkoroZTWSkqxhVJaa63VmFJLNZSSWkmpxVBKa621GlMr",
  "NYVQUgultBZKaa21VmtqLbZQQmuhpBZLKjG1FmNtrcUYSmmtpBJbKanFFluNrbVYU0s1lpJibK3V2EotOdZaa0ot1tJSjK21mFtM",
  "ucVYaw0ltBZKaa2U0lpKrcXWWq2hlNZKKrGVklpsrdXYWow1lNJiKSm1kEpsrbVYW2w1ppZibLHVWFKLMcZYc0u11ZRai621WEsr",
  "NcYYa2415VIAAMCAAwBAgAlloNCQlQBAFAAAYAxjjEFoFHLMOSmNUs45JyVzDkIIKWXOQQghpc45CKW01DkHoZSUQikppRRbKCWl",
  "1losAACgwAEAIMAGTYnFAQoNWQkARAEAIMYoxRiExiClGIPQGKMUYxAqpRhzDkKlFGPOQcgYc85BKRljzkEnJYQQQimlhBBCKKWU",
  "AgAAChwAAAJs0JRYHKDQkBUBQBQAAGAMYgwxhiB0UjopEYRMSielkRJaCylllkqKJcbMWomtxNhICa2F1jJrJcbSYkatxFhiKgAA",
  "7MABAOzAQig0ZCUAkAcAQBijFGPOOWcQYsw5CCE0CDHmHIQQKsaccw5CCBVjzjkHIYTOOecghBBC55xzEEIIoYMQQgillNJBCCGE",
  "UkrpIIQQQimldBBCCKGUUgoAACpwAAAIsFFkc4KRoEJDVgIAeQAAgDFKOSclpUYpxiCkFFujFGMQUmqtYgxCSq3FWDEGIaXWYuwg",
  "pNRajLV2EFJqLcZaQ0qtxVhrziGl1mKsNdfUWoy15tx7ai3GWnPOuQAA3AUHALADG0U2JxgJKjRkJQCQBwBAIKQUY4w5h5RijDHn",
  "nENKMcaYc84pxhhzzjnnFGOMOeecc4wx55xzzjnGmHPOOeecc84556CDkDnnnHPQQeicc845CCF0zjnnHIQQCgAAKnAAAAiwUWRz",
  "gpGgQkNWAgDhAACAMZRSSimllFJKqKOUUkoppZRSAiGllFJKKaWUUkoppZRSSimllFJKKaWUUkoppZRSSimllFJKKaWUUkoppZRS",
  "SimllFJKKaWUUkoppZRSSimllFJKKaWUUkoppZRSSimllFJKKaWUUkoppZRSSimllFJKKaWUUkoppZRSSimVUkoppZRSSimllFJK",
  "KaUAIN8KBwD/BxtnWEk6KxwNLjRkJQAQDgAAGMMYhIw5JyWlhjEIpXROSkklNYxBKKVzElJKKYPQWmqlpNJSShmElGILIZWUWgql",
  "tFZrKam1lFIoKcUaS0qppdYy5ySkklpLrbaYOQelpNZaaq3FEEJKsbXWUmuxdVJSSa211lptLaSUWmstxtZibCWlllprqcXWWkyp",
  "tRZbSy3G1mJLrcXYYosxxhoLAOBucACASLBxhpWks8LR4EJDVgIAIQEABDJKOeecgxBCCCFSijHnoIMQQgghREox5pyDEEIIIYSM",
  "MecghBBCCKGUkDHmHIQQQgghhFI65yCEUEoJpZRSSucchBBCCKWUUkoJIYQQQiillFJKKSGEEEoppZRSSiklhBBCKKWUUkoppYQQ",
  "QiillFJKKaWUEEIopZRSSimllBJCCKGUUkoppZRSQgillFJKKaWUUkooIYRSSimllFJKCSWUUkoppZRSSikhlFJKKaWUUkoppQAA",
  "gAMHAIAAI+gko8oibDThwgMQAAAAAgACTACBAYKCUQgChBEIAAAAAAAIAPgAAEgKgIiIaOYMDhASFBYYGhweICIkAAAAAAAAAAAA",
  "AAAABE9nZ1MABEAAAAAAAAAAfBfIOwIAAACY7k89AQ4Zn4g+ZC2jvCYaQYeAAE9nZ1MABIAMAAAAAAAAVwamCwIAAABt1FMVDhIQ",
  "EBEREBEREBEREBMZnpiZdeUN7CsAAACiotKMjb8AppmZs5NXALAFAAAAAIhwCaKZmXXlFQAoAAAAAICwUgCmmZmzk1cA0AUAAAAA",
  "yOadAqaZmbOTVwBwBQAAAADoh5kAppmZs5NXAHABAAAAAP18BqaZmbOTVwBwJQAAAADoh5kEppmZs5NXANAlAAAAACjkHRKimZl1",
  "5RUAKAEAAACAzIUEppmZs5NXALAlAAAAAIitKQGmmZlzJ68A4EkAAAAAMMvHJaaZmbOTVwDwAAAAAACzehyiz1D0nFcA8AQAAABC",
  "LINc7EwLjkytxjmvALCvGQACAIiiKIqe+2/82GlfDA==",
].join("");

function buildSyntheticWolfGame({withMidiBgm = false, withBundledFont = false, withOgvVideo = false} = {}) {
  const gameDat = (() => {
    const c = [Buffer.from([0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55])];
    const cfg = Buffer.alloc(40);
    cfg[0] = 32;
    cfg[1] = 4;
    cfg[7] = 3;
    cfg[8] = 1;
    cfg[36] = 2;
    pushBytes(c, cfg);
    c.push(u32le(8));
    pushStr(c, "WolfChromeSmoke");
    pushStr(c, "0000-0000");
    pushBytes(c, Buffer.from("KEY"));
    pushStr(c, "Noto Sans SC");
    pushStr(c, "");
    pushStr(c, "");
    pushStr(c, "");
    pushStr(c, "CharaChip/hero.png");
    const pre = Buffer.concat(c);
    const post = [];
    post.push(u32le(0), u32le(0), u32le(24));
    const words = new Array(24).fill(0);
    words[15] = 350;
    words[16] = 320;
    words[17] = 240;
    words[22] = 1000;
    for (const w of words) post.push(i16le(w));
    post.push(u32le(0), u32le(0));
    const full = Buffer.concat([pre, ...post]);
    full.writeUInt32LE(full.length - 1, pre.length);
    return full;
  })();

  const pushDbType = (c, fields, rows) => {
    // Native WOLF `.dat` tags in `100_000..200_000` carry an extra metadata string;
    // standard unlinked types use `tag = 0` (`Game.exe` 3.72 `0x6aeea8` / `woditor.wasm:f10224`).
    c.push(Buffer.from([0xFE, 0xFF, 0xFF, 0xFF]), u32le(0), u32le(fields.length));
    for (const f of fields) c.push(u32le(f));
    c.push(u32le(rows.length));
    for (const [ints, strs] of rows) {
      for (const n of ints) c.push(i32le(n));
      for (const s of strs) pushStr(c, s);
    }
  };
  const buildDb = fn => {
    const ver = 0xC3;
    const c = [Buffer.from([0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, ver])];
    fn(c);
    c.push(Buffer.from([ver]));
    return Buffer.concat(c);
  };

  const sysDb = buildDb(c => {
    c.push(u32le(8));
    pushDbType(
      c,
      [2000, 1000, 1001, 1002, 1003, 2001, 2002],
      [[[withMidiBgm ? 0 : -1, -2, 0, 0], ["MapData/Map000.mps", "", ""]]],
    );
    pushDbType(
      c,
      [2000, 1000, 1001, 1002],
      withMidiBgm ? [[[90, 100, 0], ["BGM/theme.mid"]]] : [],
    );
    pushDbType(c, [2000, 1000, 1001, 1002], []);
    pushDbType(c, [2000, 1000, 1001, 1002], []);
    for (let i = 4; i <= 6; i += 1) pushDbType(c, [1000], [[[0], []]]);
    pushDbType(c, [1000, 1001, 1002], [[[0, 4, 3], []]]);
  });
  const emptyDb = buildDb(c => {
    c.push(u32le(1));
    pushDbType(c, [1000, 2000], [[[0], [""]]]);
  });
  const tileset = (() => {
    const ver = 0xD3;
    const c = [Buffer.from([0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, ver]), u32le(1)];
    pushStr(c, "SmokeTiles");
    pushStr(c, "MapChip/base.png");
    for (let i = 1; i < 32; i += 1) pushStr(c, "");
    c.push(Buffer.from([0xFF]), u32le(40), Buffer.alloc(40));
    c.push(Buffer.from([0xFF]), u32le(40));
    for (let i = 0; i < 40; i += 1) c.push(i32le(0));
    c.push(Buffer.from([ver]));
    return Buffer.concat(c);
  })();
  const common = Buffer.concat([
    Buffer.from([0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x43, 0x00, 0x92]),
    u32le(0),
    Buffer.from([0x92]),
  ]);
  const map0 = (() => {
    const cmds = [];
    pushCmd(cmds, 121, [2_000_001, 1, 0, 0x04 | 0x08], 0, []);
    if (withOgvVideo) {
      pushCmd(cmds, 150, [0, 1, 0, 1, 1, 1, 255, 0, 0, 400, 0], 0, ["Picture/intro_loop.ogv"]);
    }
    pushCmd(cmds, 101, [], 0, ["Hello WOLF Web!"]);
    const cmdBuf = Buffer.concat(cmds);
    const width = 10, height = 8;
    const c = [
      Buffer.alloc(10),
      Buffer.from("WOLFM\0", "ascii"),
      Buffer.from([0x55, 0, 0, 0]),
      u32le(100),
      Buffer.from([0x66]),
    ];
    pushStr(c, "SmokeMap");
    c.push(u32le(0), u32le(width), u32le(height), u32le(1));
    const cells = width * height;
    for (let i = 0; i < cells; i += 1) c.push(i32le(0));
    for (let i = 0; i < cells * 2; i += 1) c.push(i32le(100_000));
    c.push(Buffer.from([0x6F, 0x39, 0x30, 0x00, 0x00]), u32le(0));
    pushStr(c, "SmokeAutorun");
    c.push(u32le(0), u32le(0), u32le(2), Buffer.alloc(4));
    // Page 0
    c.push(Buffer.from([0x79]), i32le(-1));
    pushStr(c, "");
    c.push(Buffer.from([2, 1, 255, 0]));
    const cond0 = Buffer.alloc(37);
    cond0[0] = 1;
    c.push(cond0, Buffer.from([2, 3, 3, 0, 0x02, 0x00]), u32le(0), u32le(withOgvVideo ? 3 : 2), cmdBuf, u32le(4), Buffer.alloc(4), Buffer.from([0x7A]));
    // Page 1
    c.push(Buffer.from([0x79]), i32le(-1));
    pushStr(c, "");
    c.push(Buffer.from([2, 1, 255, 0]));
    const cond1 = Buffer.alloc(37);
    cond1[1] = (1 << 4) | 1;
    cond1.writeInt32LE(2_000_001, 5);
    cond1.writeInt32LE(1, 21);
    c.push(cond1, Buffer.from([2, 3, 3, 0, 0x02, 0x00]), u32le(0), u32le(0), u32le(4), Buffer.alloc(4), Buffer.from([0x7A]));
    c.push(Buffer.from([0x70, 0x66]));
    return Buffer.concat(c);
  })();

  const map = new Map([
    ["Data/BasicData/Game.dat", gameDat],
    ["Data/BasicData/SysDatabase.dat", sysDb],
    ["Data/BasicData/DataBase.dat", emptyDb],
    ["Data/BasicData/CDataBase.dat", emptyDb],
    ["Data/BasicData/CommonEvent.dat", common],
    ["Data/BasicData/TileSetData.dat", tileset],
    ["Data/MapData/Map000.mps", map0],
    ["Data/MapChip/base.png", buildSolidPng(256, 32, 42, 168, 84)],
    ["Data/CharaChip/hero.png", buildSolidPng(96, 128, 224, 64, 64)],
  ]);
  if (withMidiBgm) {
    map.set("Data/BGM/theme.mid", buildSyntheticSmf());
  }
  if (withBundledFont) {
    map.set("Data/Fonts/SmokeAsciiFont.ttf", buildSyntheticAsciiTtf("SmokeAsciiFont"));
  }
  if (withOgvVideo) {
    map.set("Data/Picture/intro_loop.ogv", Buffer.from(SYNTHETIC_MAGENTA_OGV_BASE64, "base64"));
  }
  return map;
}

async function extractZipToMap(zipPath) {
  const dir = await mkdtemp(join(tmpdir(), "wolf-smoke-zip-"));
  try {
    await execFileAsync("python3", [
      "-c",
      `import sys, zipfile, pathlib
z, out = sys.argv[1], pathlib.Path(sys.argv[2])
with zipfile.ZipFile(z) as zf:
    zf.extractall(out)`,
      zipPath,
      dir,
    ]);
    const out = new Map();
    const walk = async (cur, prefix) => {
      const {readdir, lstat} = await import("node:fs/promises");
      for (const entry of await readdir(cur, {withFileTypes: true})) {
        const full = join(cur, entry.name);
        const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
        const info = await lstat(full);
        if (info.isDirectory()) {
          await walk(full, rel);
        } else if (info.isFile()) {
          out.set(rel, await readFile(full));
        }
      }
    };
    await walk(dir, "");
    return out;
  } finally {
    await rm(dir, {recursive: true, force: true});
  }
}

function expectedRenderScale(size) {
  return size.width <= 480 && size.height <= 360 ? 2 : 1;
}

function assertValidSaveThumbnail(result) {
  assert.equal(result.shotIsPng, true, "expected PNG magic header from session.screenshot()");
  const scale = expectedRenderScale(result.size);
  const expectedWidth = result.size.width * scale;
  const expectedHeight = result.size.height * scale;
  assert.equal(
    result.shotWidth,
    expectedWidth,
    `expected screenshot width ${expectedWidth} (${result.size.width}x${scale}), got ${result.shotWidth}`,
  );
  assert.equal(
    result.shotHeight,
    expectedHeight,
    `expected screenshot height ${expectedHeight} (${result.size.height}x${scale}), got ${result.shotHeight}`,
  );
  const totalPixels = Math.max(result.shotWidth * result.shotHeight, 1);
  const minVisiblePixels = Math.max(100, Math.floor(totalPixels * 0.01));
  assert.ok(
    result.nonBlackPixels >= minVisiblePixels,
    `expected non-black save thumbnail (>= ${minVisiblePixels} px, 1% of ${totalPixels}), got ${result.nonBlackPixels}`,
  );
  assert.ok(
    result.brightPixels > 0,
    `expected visible bright pixels in save thumbnail, got ${result.brightPixels}`,
  );
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const candDir = resolve(opts.candidate);
  const tarGz = await readFile(join(candDir, "wolf-web.tar.gz"));
  const distFiles = unpackCandidateTarGz(tarGz);
  const devWorkerGlueBytes = opts.devWorkerGlue ? await readFile(resolve(opts.devWorkerGlue)) : null;
  const repoPlatformWebDir = resolve(dirname(new URL(import.meta.url).pathname), "../platform/web");
  const devWorkerRequests = new Set();
  const devNotFoundPaths = [];
  const gameFiles = opts.gameZip
    ? await extractZipToMap(resolve(opts.gameZip))
    : buildSyntheticWolfGame({withMidiBgm: opts.midiSmoke, withBundledFont: opts.bundledFont, withOgvVideo: opts.ogvSmoke});
  const manifest = [...gameFiles.entries()].map(([path, buf]) => ({path, sizeBytes: buf.length}));

  let rangeRequests = 0;
  let rangeBytes = 0;
  let fontRequests = 0;
  let soundfontRequests = 0;
  let ogvDecoderRequests = 0;

  const html = `<!doctype html>
<html>
<head><meta charset="utf-8"><link rel="icon" href="data:,"><title>wolf-web COOP/COEP smoke</title></head>
<body style="margin:0;background:#111;display:flex;align-items:center;justify-content:center;min-height:100vh;">
<canvas id="screen" width="320" height="240" style="width:640px;height:480px;image-rendering:pixelated;"></canvas>
<script type="module">
window.__smokeRun = async (rendererPref, waitMs, useLegacyFontUrl, useDevWorker) => {
  if (!window.crossOriginIsolated) throw new Error("NOT_CROSS_ORIGIN_ISOLATED");
  const loadBlob = async (url, type) => {
    const res = await fetch(url);
    if (!res.ok) throw new Error("ASSET_FETCH_FAILED:" + url);
    return URL.createObjectURL(new Blob([await res.arrayBuffer()], {type}));
  };
  // Load startup browser assets as blob: URLs, matching retrom-runtime's loadCoreModule
  // (font.ttf and soundfont.sf2 are NOT downloaded eagerly at startup!).
  const [blobWolfURL, blobWorkerURL, wasmURL, workletURL] = await Promise.all([
    useDevWorker ? Promise.resolve(null) : loadBlob("/assets/wolf.mjs", "text/javascript"),
    useDevWorker ? Promise.resolve(null) : loadBlob("/assets/wolf-worker.mjs", "text/javascript"),
    loadBlob("/assets/wolf_bg.wasm", "application/wasm"),
    loadBlob("/assets/audio-worklet.mjs", "text/javascript"),
  ]);
  const wolfURL = useDevWorker ? "/dev/wolf.mjs" : blobWolfURL;
  const workerURL = useDevWorker ? "/dev/wolf-worker.mjs" : blobWorkerURL;
  const wasmGlueOption = useDevWorker ? {wasmGlueURL: "/dev/pkg/wolf_web.js"} : {};

  const mod = await import(wolfURL);
  if (mod.abi !== "wolf-host-v1") throw new Error("ABI_MISMATCH:" + mod.abi);
  if (!globalThis.retromWolf || globalThis.retromWolf.abi !== "wolf-host-v1") {
    throw new Error("GLOBAL_REG_MISMATCH");
  }

  const files = await (await fetch("/game-manifest.json")).json();
  const readFile = async (path, offset, length) => {
    const res = await fetch("/game/" + encodeURIComponent(path), {
      headers: {Range: "bytes=" + offset + "-" + (offset + length - 1)},
    });
    if (res.status !== 206 && res.status !== 200) {
      throw new Error("RANGE_HTTP_" + res.status + ":" + path);
    }
    return new Uint8Array(await res.arrayBuffer());
  };

  let failure = null;
  let lastSize = null;
  let loadFontCalls = 0;
  let loadSoundfontCalls = 0;
  let loadOgvDecoderCalls = 0;
  const canvas = document.getElementById("screen");
  const fontOption = useLegacyFontUrl
    ? {fontURL: "/assets/font.ttf"}
    : {
        loadFont: async () => {
          loadFontCalls += 1;
          const res = await fetch("/assets/font.ttf");
          if (!res.ok) throw new Error("FONT_HTTP_" + res.status);
          return new Uint8Array(await res.arrayBuffer());
        },
      };
  const session = await mod.create({
    canvas,
    files,
    readFile,
    workerURL,
    wasmURL,
    ...wasmGlueOption,
    audioWorkletURL: workletURL,
    ...fontOption,
    loadSoundfont: async () => {
      loadSoundfontCalls += 1;
      const res = await fetch("/assets/soundfont.sf2");
      if (!res.ok) throw new Error("SF2_HTTP_" + res.status);
      return new Uint8Array(await res.arrayBuffer());
    },
    loadOgvDecoder: async () => {
      loadOgvDecoderCalls += 1;
      const res = await fetch("/assets/wolf-ogv.wasm");
      if (!res.ok) throw new Error("OGV_WASM_HTTP_" + res.status);
      return new Uint8Array(await res.arrayBuffer());
    },
    identity: "chrome-smoke",
    executionMode: "compat",
    renderer: rendererPref,
    onSize: (w, h) => { lastSize = {w, h}; },
    onFailure: err => { failure = String(err?.stack || err); },
  });

  await new Promise(r => setTimeout(r, waitMs));
  // Verify Batch D.1/D.2 zero-overhead hidden HUD + on-demand sanitized report + HUD toggle.
  const hudHiddenCountBefore = document.querySelectorAll("[data-wolf-debug-hud]").length;
  const hudVisibleBefore = session.isDebugHudVisible();
  const diagReport = await session.exportDiagnosticReport();
  session.setDebugHudVisible(true);
  await new Promise(r => setTimeout(r, 80));
  const hudVisibleDuring = session.isDebugHudVisible();
  const hudShownCount = document.querySelectorAll("[data-wolf-debug-hud]").length;
  const hudPerfText =
    document.querySelector('[data-wolf-debug-hud] [data-wolf-hud-row="perf"]')?.textContent || "";
  session.setDebugHudVisible(false);
  const hudHiddenCountAfter = document.querySelectorAll("[data-wolf-debug-hud]").length;
  const hudVisibleAfter = session.isDebugHudVisible();

  // Capture screenshot asynchronously between frames so WebGL2/WebGPU backbuffer-clearing
  // regressions are caught reliably by this gate.
  const shotBlob = await session.screenshot();
  const shotPngBytes = new Uint8Array(await shotBlob.arrayBuffer());
  const pngMagic = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
  const shotIsPng =
    shotPngBytes.length >= pngMagic.length &&
    pngMagic.every((byte, idx) => shotPngBytes[idx] === byte);
  const bitmap = await createImageBitmap(shotBlob);
  const probe = new OffscreenCanvas(bitmap.width, bitmap.height);
  const ctx = probe.getContext("2d");
  ctx.drawImage(bitmap, 0, 0);
  const rgba = ctx.getImageData(0, 0, bitmap.width, bitmap.height).data;
  let nonBlack = 0;
  let brightPixels = 0;
  let magentaPixels = 0;
  for (let i = 0; i < rgba.length; i += 4) {
    const r = rgba[i], g = rgba[i + 1], b = rgba[i + 2];
    if (r > 0 || g > 0 || b > 0) nonBlack += 1;
    if (r + g + b > 60) brightPixels += 1;
    if (r > 180 && g < 80 && b > 180) magentaPixels += 1;
  }
  const result = {
    crossOriginIsolated: window.crossOriginIsolated,
    abi: mod.abi,
    backend: session.backend(),
    frames: session.frames(),
    size: session.size(),
    lastSize,
    status: session.status(),
    fontLoaded: session.fontLoaded(),
    fallbackFontLoaded: session.fallbackFontLoaded(),
    loadFontCalls,
    soundfontLoaded: session.soundfontLoaded(),
    loadSoundfontCalls,
    ogvDecoderLoaded: session.ogvDecoderLoaded(),
    loadOgvDecoderCalls,
    magentaPixels,
    shotIsPng,
    shotWidth: bitmap.width,
    shotHeight: bitmap.height,
    nonBlackPixels: nonBlack,
    brightPixels,
    nonBlackRatio: Number((nonBlack / Math.max(bitmap.width * bitmap.height, 1)).toFixed(4)),
    shotBase64: btoa(Array.from(shotPngBytes, b => String.fromCharCode(b)).join("")),
    hudHiddenCountBefore,
    hudVisibleBefore,
    hudVisibleDuring,
    hudShownCount,
    hudPerfText,
    hudHiddenCountAfter,
    hudVisibleAfter,
    diagReportSchema: diagReport?.schemaVersion || null,
    diagReportBackend: diagReport?.renderer?.backend || null,
    diagReportEncoding: diagReport?.gameMetadata?.inferredEncoding || null,
    failure,
  };
  await session.close();
  for (const u of [blobWolfURL, blobWorkerURL, wasmURL, workletURL]) {
    if (u) URL.revokeObjectURL(u);
  }
  return result;
};
</script>
</body>
</html>`;

  const server = http.createServer((req, res) => {
    res.setHeader("Cross-Origin-Opener-Policy", "same-origin");
    res.setHeader("Cross-Origin-Embedder-Policy", "require-corp");
    res.setHeader("Cross-Origin-Resource-Policy", "same-origin");
    res.setHeader("Cache-Control", "no-store");

    const url = new URL(req.url, "http://127.0.0.1");
    if (url.pathname === "/") {
      res.writeHead(200, {"Content-Type": "text/html; charset=utf-8"});
      res.end(html);
      return;
    }
    if (url.pathname === "/favicon.ico") {
      res.writeHead(204);
      res.end();
      return;
    }
    if (url.pathname === "/game-manifest.json") {
      res.writeHead(200, {"Content-Type": "application/json; charset=utf-8"});
      res.end(JSON.stringify(manifest));
      return;
    }
    if (url.pathname === "/dev/pkg/wolf_web.js" && devWorkerGlueBytes) {
      devWorkerRequests.add("pkg/wolf_web.js");
      res.writeHead(200, {
        "Content-Type": "text/javascript; charset=utf-8",
        "Content-Length": devWorkerGlueBytes.length,
      });
      res.end(devWorkerGlueBytes);
      return;
    }
    if (url.pathname.startsWith("/dev/") && devWorkerGlueBytes) {
      const rel = url.pathname.slice("/dev/".length);
      const target = resolve(repoPlatformWebDir, rel);
      if (
        (rel === "wolf.mjs" ||
          rel === "dialogs.mjs" ||
          rel === "wolf-worker.mjs" ||
          rel === "ogv-worker.mjs" ||
          /^(?:worker|host)\/[a-z0-9_-]+\.mjs$/.test(rel)) &&
        target.startsWith(repoPlatformWebDir + "/") &&
        existsSync(target)
      ) {
        readFile(target).then(
          data => {
            devWorkerRequests.add(rel);
            res.writeHead(200, {
              "Content-Type": "text/javascript; charset=utf-8",
              "Content-Length": data.length,
            });
            res.end(data);
          },
          () => {
            devNotFoundPaths.push(url.pathname);
            res.writeHead(404);
            res.end("not found");
          },
        );
        return;
      }
      devNotFoundPaths.push(url.pathname);
      res.writeHead(404);
      res.end("not found");
      return;
    }
    if (url.pathname.startsWith("/assets/")) {
      const name = url.pathname.slice("/assets/".length);
      if (name === "font.ttf") fontRequests += 1;
      if (name === "soundfont.sf2") soundfontRequests += 1;
      if (name === "wolf-ogv.wasm") ogvDecoderRequests += 1;
      const data = distFiles.get(name);
      if (!data) {
        res.writeHead(404);
        res.end("not found");
        return;
      }
      const mime = name.endsWith(".wasm")
        ? "application/wasm"
        : name.endsWith(".mjs")
          ? "text/javascript; charset=utf-8"
          : "application/octet-stream";
      res.writeHead(200, {"Content-Type": mime, "Content-Length": data.length});
      res.end(data);
      return;
    }
    if (url.pathname.startsWith("/game/")) {
      const rel = decodeURIComponent(url.pathname.slice("/game/".length));
      const data = gameFiles.get(rel);
      if (!data) {
        res.writeHead(404);
        res.end("not found");
        return;
      }
      const range = req.headers.range;
      if (range && range.startsWith("bytes=")) {
        const [startStr, endStr] = range.slice(6).split("-");
        const start = Number(startStr);
        const end = Math.min(Number(endStr), data.length - 1);
        const slice = data.subarray(start, end + 1);
        rangeRequests += 1;
        rangeBytes += slice.length;
        res.writeHead(206, {
          "Content-Type": "application/octet-stream",
          "Content-Range": `bytes ${start}-${end}/${data.length}`,
          "Content-Length": slice.length,
        });
        res.end(slice);
        return;
      }
      rangeRequests += 1;
      rangeBytes += data.length;
      res.writeHead(200, {"Content-Type": "application/octet-stream", "Content-Length": data.length});
      res.end(data);
      return;
    }
    res.writeHead(404);
    res.end("not found");
  });

  await new Promise(resolveListen => server.listen(0, "127.0.0.1", resolveListen));
  const {port} = server.address();
  const baseUrl = `http://127.0.0.1:${port}/`;

  const {chromium} = loadPlaywright();
  const executablePath = resolveChromiumExecutable(opts.chromiumPath);
  const consoleIssues = [];
  const pageErrors = [];

  const browser = await chromium.launch({
    headless: true,
    ...(executablePath ? {executablePath} : {}),
    args: [
      "--no-sandbox",
      "--use-gl=angle",
      "--use-angle=swiftshader-webgl",
      "--enable-webgl",
      "--enable-unsafe-swiftshader",
      "--autoplay-policy=no-user-gesture-required",
    ],
  });

  try {
    const context = await browser.newContext({viewport: {width: 800, height: 600}});
    const page = await context.newPage();
    page.on("console", msg => {
      const type = msg.type();
      if (type === "error" || type === "warning") {
        consoleIssues.push({type, text: msg.text()});
      }
    });
    page.on("pageerror", err => {
      pageErrors.push(String(err?.stack || err));
    });

    await page.goto(baseUrl, {waitUntil: "domcontentloaded"});
    const result = await page.evaluate(
      ({renderer, waitMs, legacyFontUrl, devWorker}) =>
        window.__smokeRun(renderer, waitMs, legacyFontUrl, devWorker),
      {
        renderer: opts.renderer,
        waitMs: opts.ticksWaitMs,
        legacyFontUrl: opts.legacyFontUrl,
        devWorker: Boolean(devWorkerGlueBytes),
      },
    );

    if (opts.screenshot) {
      const outPath = resolve(opts.screenshot);
      await mkdir(dirname(outPath), {recursive: true});
      await writeFile(outPath, Buffer.from(result.shotBase64, "base64"));
    }

    const totalGameBytes = [...gameFiles.values()].reduce((acc, b) => acc + b.length, 0);
    const summary = {
      crossOriginIsolated: result.crossOriginIsolated,
      abi: result.abi,
      backend: result.backend,
      frames: result.frames,
      size: result.size,
      status: result.status,
      shotIsPng: result.shotIsPng,
      shotDimensions: [result.shotWidth, result.shotHeight],
      nonBlackPixels: result.nonBlackPixels,
      brightPixels: result.brightPixels,
      nonBlackRatio: result.nonBlackRatio,
      fontRequests,
      loadFontCalls: result.loadFontCalls,
      fontLoaded: result.fontLoaded,
      fallbackFontLoaded: result.fallbackFontLoaded,
      soundfontRequests,
      loadSoundfontCalls: result.loadSoundfontCalls,
      soundfontLoaded: result.soundfontLoaded,
      ogvDecoderRequests,
      loadOgvDecoderCalls: result.loadOgvDecoderCalls,
      ogvDecoderLoaded: result.ogvDecoderLoaded,
      magentaPixels: result.magentaPixels,
      rangeRequests,
      rangeBytes,
      totalGameBytes,
      hudHiddenCountBefore: result.hudHiddenCountBefore,
      hudShownCount: result.hudShownCount,
      hudHiddenCountAfter: result.hudHiddenCountAfter,
      diagReportSchema: result.diagReportSchema,
      diagReportBackend: result.diagReportBackend,
      diagReportEncoding: result.diagReportEncoding,
      ...(devWorkerGlueBytes
        ? {devWorkerRequests: [...devWorkerRequests].sort(), devNotFoundPaths}
        : {}),
      consoleIssues,
      pageErrors,
      failure: result.failure,
    };
    console.log(JSON.stringify(summary, null, 2));

    assert.equal(result.crossOriginIsolated, true, "expected crossOriginIsolated");
    assert.equal(result.failure, null, `session failure: ${result.failure}`);
    assert.equal(pageErrors.length, 0, `unexpected page errors: ${JSON.stringify(pageErrors)}`);
    assert.equal(consoleIssues.length, 0, `unexpected browser console warnings/errors: ${JSON.stringify(consoleIssues)}`);
    if (devWorkerGlueBytes) {
      assert.deepEqual(devNotFoundPaths, [], `unexpected 404s in dev worker HTTP mode: ${JSON.stringify(devNotFoundPaths)}`);
      for (const reqPath of [
        "wolf.mjs",
        "dialogs.mjs",
        "host/asset-loader.mjs",
        "host/audio-host.mjs",
        "host/diagnostic-report.mjs",
        "host/diagnostics-hud.mjs",
        "host/gamepad-mapper.mjs",
        "host/input-controller.mjs",
        "host/viewport-manager.mjs",
        "host/virtual-keys.mjs",
        "wolf-worker.mjs",
        "worker/sab-content-io.mjs",
        "worker/audio-ring-pump.mjs",
        "worker/host-command-dispatch.mjs",
        "worker/asset-bootstrap.mjs",
        "worker/telemetry.mjs",
        "pkg/wolf_web.js",
      ]) {
        assert.ok(
          devWorkerRequests.has(reqPath),
          `expected dev worker HTTP request for ${reqPath}; got ${JSON.stringify([...devWorkerRequests])}`,
        );
      }
    }
    assert.ok(result.frames > 0, `expected rendered frames > 0, got ${result.frames}`);
    assert.equal(result.hudHiddenCountBefore, 0, "expected 0 HUD DOM nodes when hidden by default");
    assert.equal(result.hudVisibleBefore, false, "expected isDebugHudVisible() === false by default");
    assert.equal(
      result.diagReportSchema,
      "wolf-diagnostic-report/v1",
      `expected wolf-diagnostic-report/v1, got ${result.diagReportSchema}`,
    );
    assert.equal(result.hudVisibleDuring, true, "expected isDebugHudVisible() === true after toggle on");
    assert.equal(result.hudShownCount, 1, "expected 1 HUD DOM node when visible");
    assert.match(result.hudPerfText, /^FPS:/, `expected HUD perf row populated, got ${result.hudPerfText}`);
    assert.equal(result.hudVisibleAfter, false, "expected isDebugHudVisible() === false after toggle off");
    assert.equal(result.hudHiddenCountAfter, 0, "expected 0 HUD DOM nodes after hiding");
    assert.equal(
      result.status?.progress,
      false,
      `expected passive boot without player input to keep progress === false, got ${JSON.stringify(result.status)}`,
    );
    assertValidSaveThumbnail(result);
    if (!opts.gameZip) {
      assert.equal(result.fontLoaded, true, "expected fontLoaded() === true");
      if (opts.bundledFont) {
        assert.equal(fontRequests, 0, "expected 0 font.ttf requests when game bundles a covering font");
        assert.equal(result.loadFontCalls, 0, "expected 0 loadFont() invocations when game bundles a covering font");
        assert.equal(result.fallbackFontLoaded, false, "expected fallbackFontLoaded() === false when bundled font covers text");
      } else {
        assert.equal(fontRequests, 1, "expected 1 lazy font.ttf request when game has 0 bundled fonts");
        assert.equal(result.fallbackFontLoaded, true, "expected fallbackFontLoaded() === true when game has 0 bundled fonts");
        if (!opts.legacyFontUrl) {
          assert.equal(result.loadFontCalls, 1, "expected 1 loadFont() invocation when game has 0 bundled fonts");
        }
      }
    }
    if (opts.midiSmoke) {
      assert.equal(soundfontRequests, 1, "expected exactly 1 lazy soundfont.sf2 request for MIDI game");
      assert.equal(result.loadSoundfontCalls, 1, "expected exactly 1 loadSoundfont() invocation for MIDI game");
      assert.equal(result.soundfontLoaded, true, "expected TimGM6mb.sf2 to load and activate RustySynthMidi");
    } else if (!opts.gameZip) {
      assert.equal(soundfontRequests, 0, "expected 0 soundfont.sf2 requests for non-MIDI fixture");
      assert.equal(result.loadSoundfontCalls, 0, "expected 0 loadSoundfont() invocations for non-MIDI fixture");
      assert.equal(result.soundfontLoaded, false, "expected soundfont to stay unloaded for non-MIDI fixture");
    }
    if (opts.ogvSmoke) {
      assert.equal(ogvDecoderRequests, 1, "expected exactly 1 lazy wolf-ogv.wasm request for OGV game");
      assert.equal(result.loadOgvDecoderCalls, 1, "expected exactly 1 loadOgvDecoder() invocation for OGV game");
      assert.equal(result.ogvDecoderLoaded, true, "expected wolf-ogv.wasm to load on demand");
      assert.ok(
        result.magentaPixels >= 4000,
        `expected visible decoded magenta .ogv pixels (>= 4000), got ${result.magentaPixels}`,
      );
    } else if (!opts.gameZip) {
      assert.equal(ogvDecoderRequests, 0, "expected 0 wolf-ogv.wasm requests for non-OGV fixture");
      assert.equal(result.loadOgvDecoderCalls, 0, "expected 0 loadOgvDecoder() invocations for non-OGV fixture");
      assert.equal(result.ogvDecoderLoaded, false, "expected wolf-ogv.wasm to stay unloaded for non-OGV fixture");
    }
  } finally {
    await browser.close();
    server.close();
  }
}

await main();
