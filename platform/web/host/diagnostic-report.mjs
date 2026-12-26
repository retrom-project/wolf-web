// Privacy-safe, strict explicit allowlist diagnostic report builder for wolf-web (`wolf-host-v1`).
// Pure leaf ESM helper (zero relative imports so build_retrom_candidate.py inlines cleanly).
//
// SECURITY / PRIVACY INVARIANT:
// Every field in the output report is constructed exclusively from an explicit allowlist of
// typed numeric/boolean/enum/regex-validated values. Free-form text, `op=122` player input,
// save variable values, dialogue strings, host disk paths, URLs with query strings, and auth
// headers/tokens are NEVER copied into the report.

export const DIAGNOSTIC_REPORT_SCHEMA_VERSION = "wolf-diagnostic-report/v1";

const MAX_RECENT_DIAGNOSTICS = 20;
const MAX_WAIT_STACK_ENTRIES = 16;

const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]{1,32})?$/;
const ISO_UTC_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,3})?Z$/;
const DIAG_CODE_RE = /^[A-Z][A-Z0-9_]{1,63}$/;
const FIBER_KIND_RE = /^(?:Main|ParallelCommon:\d+|ParallelMap:\d+:\d+:\d+)$/;
const PROGRAM_ID_RE = /^(?:CE:\d+|Map:\d+:Ev\d+:P\d+|Named)$/;

const ALLOWED_BACKENDS = new Map([
  ["WebGPU", "WebGPU"],
  ["webgpu", "WebGPU"],
  ["WebGL2", "WebGL2"],
  ["webgl2", "WebGL2"],
  ["Software2D", "Software2D"],
  ["software2d", "Software2D"],
]);
const ALLOWED_SOUNDFONT_STATUS = new Set(["loaded", "builtin", "none"]);
const ALLOWED_DIAG_SEVERITIES = new Set(["warning", "error", "info"]);
const ALLOWED_DIAG_RISKS = new Set(["cosmetic", "assetMissing", "logicHazard"]);
const ALLOWED_STUCK_SEVERITIES = new Set(["stuck", "idle_wait"]);
const ALLOWED_WAIT_TYPES = new Set([
  "Ready",
  "Ticks",
  "Input",
  "Message",
  "Choice",
  "TextInput",
  "MoveRoute",
  "CameraScroll",
  "Retry",
  "Done",
  "Fault",
]);
const ALLOWED_WOLF_GENERATIONS = new Set([
  "v2.01",
  "v2.10",
  "v2.20",
  "v2.225",
  "v3.00",
  "v3.14",
  "v3.31",
  "v3.50",
  "pro",
  "chacha20",
  "unencrypted",
  "loose",
  "unknown",
]);
const ALLOWED_ARCHIVE_FORMATS = new Set(["loose", "single_dxa", "split_dxa", "unknown"]);
const ALLOWED_ENCRYPTION_PROFILES = new Set([
  "dxa_v5",
  "dxa_v6",
  "dxa_v8_key7",
  "dxa_v8_wolfcrypt",
  "dxa_v8_pro",
  "dxa_v8_chacha20",
  "dxa_v8_plain",
]);
const ALLOWED_ENCODINGS = new Set(["auto", "utf-8", "cp932", "gbk", "big5", "cp1252"]);

function toNonNegInt(value, max = Number.MAX_SAFE_INTEGER) {
  const num = Number(value);
  if (!Number.isFinite(num) || num <= 0) return 0;
  return Math.min(max, Math.trunc(num));
}

function toOptionalInt(value, min = -32768, max = 32767) {
  if (value === null || value === undefined) return null;
  const num = Number(value);
  if (!Number.isFinite(num)) return null;
  const int = Math.trunc(num);
  return int >= min && int <= max ? int : null;
}

function toRatio(value) {
  const num = Number(value);
  if (!Number.isFinite(num) || num <= 0) return 0;
  if (num >= 1) return 1;
  return Math.round(num * 10000) / 10000;
}

function toNonNegFloat(value) {
  const num = Number(value);
  if (!Number.isFinite(num) || num <= 0) return 0;
  return Math.round(num * 100) / 100;
}

function allowEnum(value, allowed, fallback) {
  return typeof value === "string" && allowed.has(value) ? value : fallback;
}

function sanitizeDiagnosticEntry(entry) {
  if (!entry || typeof entry !== "object") return null;
  const rawCode = typeof entry.code === "string" ? entry.code.trim() : "";
  const code = DIAG_CODE_RE.test(rawCode) ? rawCode : "UNKNOWN_CODE";
  const severity = allowEnum(entry.severity, ALLOWED_DIAG_SEVERITIES, "warning");
  const risk = allowEnum(entry.risk, ALLOWED_DIAG_RISKS, "logicHazard");
  const count = Math.max(1, toNonNegInt(entry.count, 0xffffffff));
  const out = {code, severity, risk, count};
  if (entry.opcode !== undefined && entry.opcode !== null) {
    const opcode = toOptionalInt(entry.opcode, 0, 1_000_000);
    if (opcode !== null) {
      out.opcode = opcode;
    }
  }
  return out;
}

function sanitizeWaitStackEntry(entry) {
  if (!entry || typeof entry !== "object") return null;
  const kind =
    typeof entry.kind === "string" && FIBER_KIND_RE.test(entry.kind) ? entry.kind : "Unknown";
  const waitType = allowEnum(entry.waitType, ALLOWED_WAIT_TYPES, "Unknown");
  const programId =
    typeof entry.programId === "string" && PROGRAM_ID_RE.test(entry.programId)
      ? entry.programId
      : null;
  const pc = entry.pc === null || entry.pc === undefined ? null : toNonNegInt(entry.pc, 0xffffffff);
  return {
    fiberId: toNonNegInt(entry.fiberId),
    kind,
    waitType,
    programId,
    pc,
    stackDepth: toNonNegInt(entry.stackDepth, 1024),
  };
}

function sanitizeStuckDetector(raw) {
  if (!raw || typeof raw !== "object") return null;
  const rawStack = Array.isArray(raw.waitStack) ? raw.waitStack : [];
  const waitStack = [];
  for (let i = 0; i < rawStack.length && waitStack.length < MAX_WAIT_STACK_ENTRIES; i += 1) {
    const item = sanitizeWaitStackEntry(rawStack[i]);
    if (item) waitStack.push(item);
  }
  return {
    thresholdTicks: toNonNegInt(raw.thresholdTicks),
    consecutiveStuckTicks: toNonNegInt(raw.consecutiveStuckTicks),
    unansweredInputTicks: toNonNegInt(raw.unansweredInputTicks),
    reportedCount: toNonNegInt(raw.reportedCount, 0xffffffff),
    lastSeverity: allowEnum(raw.lastSeverity, ALLOWED_STUCK_SEVERITIES, null),
    activeFiberCount: toNonNegInt(raw.activeFiberCount, 4096),
    waitStack,
  };
}

function sanitizeGameMetadata(raw) {
  if (!raw || typeof raw !== "object") return null;
  const rawProfiles = Array.isArray(raw.encryptionProfiles) ? raw.encryptionProfiles : [];
  const encryptionProfiles = [];
  for (const prof of rawProfiles) {
    if (
      typeof prof === "string" &&
      ALLOWED_ENCRYPTION_PROFILES.has(prof) &&
      !encryptionProfiles.includes(prof)
    ) {
      encryptionProfiles.push(prof);
    }
  }
  return {
    binaryHeaderVersion: toOptionalInt(raw.binaryHeaderVersion, -32768, 32767),
    behaviorVersion: toOptionalInt(raw.behaviorVersion, -32768, 32767),
    wolfGeneration: allowEnum(raw.wolfGeneration, ALLOWED_WOLF_GENERATIONS, "unknown"),
    isUtf8: Boolean(raw.isUtf8),
    hadGuidelinesNotice: Boolean(raw.hadGuidelinesNotice),
    archiveFormat: allowEnum(raw.archiveFormat, ALLOWED_ARCHIVE_FORMATS, "unknown"),
    encryptionProfiles,
    archiveCount: toNonNegInt(raw.archiveCount, 4096),
    hasWolfxFiles: Boolean(raw.hasWolfxFiles),
    inferredEncoding: allowEnum(raw.inferredEncoding, ALLOWED_ENCODINGS, "auto"),
  };
}

/**
 * Probes privacy-safe browser feature capabilities (strictly booleans and bounded numeric hints;
 * never exports raw User-Agent strings, origins, URLs, query parameters, or paths).
 */
export function probeBrowserCapabilities(win = globalThis) {
  const nav = win?.navigator;
  let webgl2 = false;
  try {
    webgl2 = typeof win?.WebGL2RenderingContext === "function";
  } catch {}
  let cacheApi = false;
  try {
    cacheApi = Boolean(win?.caches && typeof win.caches.open === "function");
  } catch {}
  const rawDpr = Number(win?.devicePixelRatio);
  const devicePixelRatio =
    Number.isFinite(rawDpr) && rawDpr > 0
      ? Math.round(Math.max(0.25, Math.min(16, rawDpr)) * 100) / 100
      : 1;
  return {
    webgpu: Boolean(nav?.gpu && typeof nav.gpu.requestAdapter === "function"),
    webgl2,
    offscreenCanvas: typeof win?.OffscreenCanvas === "function",
    sharedArrayBuffer: typeof win?.SharedArrayBuffer === "function",
    crossOriginIsolated: Boolean(win?.crossOriginIsolated),
    audioWorklet: typeof win?.AudioWorkletNode === "function",
    cacheApi,
    hardwareConcurrency: toNonNegInt(nav?.hardwareConcurrency, 1024),
    devicePixelRatio,
  };
}

function sanitizeCapabilities(raw) {
  const src = raw && typeof raw === "object" ? raw : {};
  const rawDpr = Number(src.devicePixelRatio);
  const devicePixelRatio =
    Number.isFinite(rawDpr) && rawDpr > 0
      ? Math.round(Math.max(0.25, Math.min(16, rawDpr)) * 100) / 100
      : 1;
  return {
    webgpu: Boolean(src.webgpu),
    webgl2: Boolean(src.webgl2),
    offscreenCanvas: Boolean(src.offscreenCanvas),
    sharedArrayBuffer: Boolean(src.sharedArrayBuffer),
    crossOriginIsolated: Boolean(src.crossOriginIsolated),
    audioWorklet: Boolean(src.audioWorklet),
    cacheApi: Boolean(src.cacheApi),
    hardwareConcurrency: toNonNegInt(src.hardwareConcurrency, 1024),
    devicePixelRatio,
  };
}

/**
 * Constructs a strictly allowlisted `wolf-diagnostic-report/v1` JSON object from raw worker + host
 * telemetry inputs. Any unrecognized keys or non-allowlisted strings are dropped unconditionally.
 */
export function sanitizeDiagnosticReport(raw) {
  const src = raw && typeof raw === "object" ? raw : {};
  const generatedAt =
    typeof src.generatedAt === "string" && ISO_UTC_RE.test(src.generatedAt)
      ? src.generatedAt
      : new Date().toISOString();
  const wolfWebVersion =
    typeof src.wolfWebVersion === "string" && SEMVER_RE.test(src.wolfWebVersion.trim())
      ? src.wolfWebVersion.trim()
      : "0.0.0";
  const backend = ALLOWED_BACKENDS.get(String(src.backend || "")) || "Software2D";
  const viewportRaw = Array.isArray(src.viewport) ? src.viewport : [0, 0];
  const texCache = src.textureCache && typeof src.textureCache === "object" ? src.textureCache : {};
  const atlas = src.textureAtlas && typeof src.textureAtlas === "object" ? src.textureAtlas : {};
  const filter =
    src.bakedFilterCache && typeof src.bakedFilterCache === "object" ? src.bakedFilterCache : {};
  const perf = src.performance && typeof src.performance === "object" ? src.performance : {};
  const audioRing = src.audioRing && typeof src.audioRing === "object" ? src.audioRing : {};
  const video = src.video && typeof src.video === "object" ? src.video : {};
  const compatRaw = src.compat && typeof src.compat === "object" ? src.compat : {};

  const recentRaw = Array.isArray(compatRaw.recent) ? compatRaw.recent : [];
  const recent = [];
  const startIdx = Math.max(0, recentRaw.length - MAX_RECENT_DIAGNOSTICS);
  for (let i = startIdx; i < recentRaw.length && recent.length < MAX_RECENT_DIAGNOSTICS; i += 1) {
    const item = sanitizeDiagnosticEntry(recentRaw[i]);
    if (item) recent.push(item);
  }

  return {
    schemaVersion: DIAGNOSTIC_REPORT_SCHEMA_VERSION,
    generatedAt,
    runtime: {
      wolfWebVersion,
      abi: src.abi === "wolf-host-v1" ? "wolf-host-v1" : "wolf-host-v1",
      frames: toNonNegInt(src.frames),
      targetFps: Math.max(1, Math.min(240, toNonNegInt(src.targetFps, 240) || 60)),
      viewport: [toNonNegInt(viewportRaw[0], 16384), toNonNegInt(viewportRaw[1], 16384)],
      renderScale: Math.max(1, Math.min(4, toNonNegInt(src.renderScale, 4) || 1)),
    },
    renderer: {
      backend,
      deviceRecoveryCount: toNonNegInt(src.deviceRecoveryCount, 0xffffffff),
      textureCache: {
        usedBytes: toNonNegInt(texCache.usedBytes),
        budgetBytes: toNonNegInt(texCache.budgetBytes),
        residentEntries: toNonNegInt(texCache.residentEntries),
        hits: toNonNegInt(texCache.hits),
        evictionCount: toNonNegInt(texCache.evictionCount),
      },
      textureAtlas: {
        enabled: Boolean(atlas.enabled),
        activePages: toNonNegInt(atlas.activePages, 1024),
        maxPages: toNonNegInt(atlas.maxPages, 1024),
        residentBytes: toNonNegInt(atlas.residentBytes),
        packedEntries: toNonNegInt(atlas.packedEntries),
        utilization: toRatio(atlas.utilization),
      },
      bakedFilterCache: {
        usedBytes: toNonNegInt(filter.usedBytes),
        hits: toNonNegInt(filter.hits),
        misses: toNonNegInt(filter.misses),
        hitRate: toRatio(filter.hitRate),
        evictions: toNonNegInt(filter.evictions),
      },
    },
    performance: {
      fps: toNonNegFloat(perf.fps),
      avgFrameMs: toNonNegFloat(perf.avgFrameMs),
      p95FrameMs: toNonNegFloat(perf.p95FrameMs),
      sampleCount: toNonNegInt(perf.sampleCount, 10000),
    },
    audio: {
      ringFillFrames: toNonNegInt(audioRing.fillFrames),
      ringCapacityFrames: toNonNegInt(audioRing.capacityFrames),
      ringFillRatio: toRatio(audioRing.fillRatio),
      underrunCount: toNonNegInt(audioRing.underrunCount, 0xffffffff),
      soundfontStatus: allowEnum(src.soundfontStatus, ALLOWED_SOUNDFONT_STATUS, "none"),
    },
    video: {
      activeStreams: toNonNegInt(video.activeStreams, 4096),
      residentBytes: toNonNegInt(video.residentBytes),
      peakResidentBytes: Math.max(
        toNonNegInt(video.residentBytes),
        toNonNegInt(video.peakResidentBytes),
      ),
    },
    compat: {
      cosmetic: toNonNegInt(compatRaw.cosmetic),
      assetMissing: toNonNegInt(compatRaw.assetMissing),
      logicHazard: toNonNegInt(compatRaw.logicHazard),
      recent,
    },
    stuckDetector: sanitizeStuckDetector(src.stuckDetector),
    gameMetadata: sanitizeGameMetadata(src.gameMetadata),
    capabilities: sanitizeCapabilities(src.capabilities),
  };
}
