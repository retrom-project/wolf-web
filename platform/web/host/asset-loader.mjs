// Streaming WebAssembly compilation, optional Cache API cross-session caching,
// and ReadableStream download progress reporting for wolf.mjs and wolf-worker.mjs.

export const DEFAULT_ASSET_CACHE_PREFIX = "wolf-web-assets";

export function toTransferableBuffer(raw) {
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

export function isCacheableHttpUrl(url) {
  if (typeof url !== "string" || url.length === 0) return false;
  try {
    const base = typeof globalThis.location?.href === "string" ? globalThis.location.href : undefined;
    const parsed = base ? new URL(url, base) : new URL(url);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

export function resolveAssetCacheName(version, prefix = DEFAULT_ASSET_CACHE_PREFIX) {
  const tag = typeof version === "string" && version.trim().length > 0 ? version.trim() : "default";
  return `${prefix}:${tag}`;
}

function parseContentLength(response) {
  try {
    const raw = response?.headers?.get?.("content-length");
    if (raw === null || raw === undefined || raw === "") return null;
    const parsed = Number.parseInt(String(raw), 10);
    return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
  } catch {
    return null;
  }
}

function parseMimeType(response) {
  try {
    const raw = response?.headers?.get?.("content-type");
    return typeof raw === "string" ? raw.split(";")[0].trim().toLowerCase() : "";
  } catch {
    return "";
  }
}

function safeReportProgress(onLoadProgress, payload) {
  if (typeof onLoadProgress !== "function") return;
  try {
    onLoadProgress(payload);
  } catch {}
}

export async function readResponseBytesWithProgress(
  response,
  {phase = "download", asset = "", fromCache = false, onLoadProgress = null} = {},
) {
  const cachedFlag = Boolean(fromCache);
  const totalBytes = parseContentLength(response);
  if (
    typeof onLoadProgress === "function" &&
    response?.body &&
    typeof response.body.getReader === "function"
  ) {
    const reader = response.body.getReader();
    const chunks = [];
    let loadedBytes = 0;
    try {
      for (;;) {
        const {done, value} = await reader.read();
        if (done) break;
        if (value && value.byteLength > 0) {
          const view =
            value instanceof Uint8Array
              ? value
              : new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
          chunks.push(view);
          loadedBytes += view.byteLength;
          safeReportProgress(onLoadProgress, {
            phase,
            asset,
            loadedBytes,
            totalBytes,
            fromCache: cachedFlag,
          });
        }
      }
    } finally {
      try {
        reader.releaseLock?.();
      } catch {}
    }
    if (chunks.length === 0) {
      safeReportProgress(onLoadProgress, {
        phase,
        asset,
        loadedBytes: 0,
        totalBytes: totalBytes ?? 0,
        fromCache: cachedFlag,
      });
      return new ArrayBuffer(0);
    }
    if (chunks.length === 1 && chunks[0].byteOffset === 0 && chunks[0].byteLength === chunks[0].buffer.byteLength) {
      return chunks[0].buffer;
    }
    const merged = new Uint8Array(loadedBytes);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return merged.buffer;
  }

  const buffer = await response.arrayBuffer();
  safeReportProgress(onLoadProgress, {
    phase,
    asset,
    loadedBytes: buffer.byteLength,
    totalBytes: totalBytes ?? buffer.byteLength,
    fromCache: cachedFlag,
  });
  return buffer;
}

function wrapResponseForStreamingProgress(
  response,
  {phase = "download", asset = "", fromCache = false, onLoadProgress = null} = {},
) {
  if (
    typeof onLoadProgress !== "function" ||
    !response?.body ||
    typeof response.body.getReader !== "function" ||
    typeof ReadableStream !== "function" ||
    typeof Response !== "function"
  ) {
    return response;
  }
  const cachedFlag = Boolean(fromCache);
  const totalBytes = parseContentLength(response);
  const reader = response.body.getReader();
  let loadedBytes = 0;
  const stream = new ReadableStream({
    async pull(controller) {
      for (;;) {
        const {done, value} = await reader.read();
        if (done) {
          if (loadedBytes === 0) {
            safeReportProgress(onLoadProgress, {
              phase,
              asset,
              loadedBytes: 0,
              totalBytes: totalBytes ?? 0,
              fromCache: cachedFlag,
            });
          }
          controller.close();
          return;
        }
        if (value && value.byteLength > 0) {
          loadedBytes += value.byteLength;
          safeReportProgress(onLoadProgress, {
            phase,
            asset,
            loadedBytes,
            totalBytes,
            fromCache: cachedFlag,
          });
          controller.enqueue(value);
          return;
        }
      }
    },
    cancel(reason) {
      return reader.cancel?.(reason);
    },
  });
  return new Response(stream, {
    status: response.status || 200,
    statusText: response.statusText || "OK",
    headers: response.headers,
  });
}

export function createAssetLoader(options = {}) {
  const assetCache = options.assetCache === "off" ? "off" : "auto";
  const assetCacheVersion =
    typeof options.assetCacheVersion === "string" && options.assetCacheVersion.trim().length > 0
      ? options.assetCacheVersion.trim()
      : null;
  const onLoadProgress = typeof options.onLoadProgress === "function" ? options.onLoadProgress : null;
  const onDiagnostic = typeof options.onDiagnostic === "function" ? options.onDiagnostic : null;
  const fetchImpl = typeof options.fetchImpl === "function" ? options.fetchImpl : (...args) => globalThis.fetch(...args);
  const getCaches = () =>
    options.cachesImpl !== undefined ? options.cachesImpl : globalThis.caches;
  const getWasm = () =>
    options.wasmImpl !== undefined ? options.wasmImpl : globalThis.WebAssembly;

  async function tryOpenCache() {
    if (assetCache === "off") return null;
    const storage = getCaches();
    if (!storage || typeof storage.open !== "function") return null;
    try {
      return await storage.open(resolveAssetCacheName(assetCacheVersion));
    } catch {
      return null;
    }
  }

  function startCacheWrite(cache, url, response) {
    if (!cache || !response?.ok || typeof response.clone !== "function") {
      return Promise.resolve();
    }
    try {
      const cloned = response.clone();
      return Promise.resolve(cache.put(url, cloned)).catch(() => {});
    } catch {
      return Promise.resolve();
    }
  }

  async function fetchCachedEntry(url) {
    const canCache = assetCache !== "off" && isCacheableHttpUrl(url);
    const cache = canCache ? await tryOpenCache() : null;
    let cached = null;
    if (cache) {
      try {
        cached = (await cache.match(url)) || null;
      } catch {
        cached = null;
      }
    }

    if (cached) {
      if (assetCacheVersion !== null) {
        return {response: cached, cacheWritePromise: Promise.resolve(), fromCache: true};
      }
      let cachedEtag = null;
      try {
        cachedEtag = cached.headers?.get?.("etag") || null;
      } catch {
        cachedEtag = null;
      }
      if (!cachedEtag) {
        return {response: cached, cacheWritePromise: Promise.resolve(), fromCache: true};
      }
      try {
        const revalidated = await fetchImpl(url, {headers: {"If-None-Match": cachedEtag}});
        if (revalidated.status === 304) {
          return {response: cached, cacheWritePromise: Promise.resolve(), fromCache: true};
        }
        if (revalidated.ok) {
          return {
            response: revalidated,
            cacheWritePromise: startCacheWrite(cache, url, revalidated),
            fromCache: false,
          };
        }
        return {response: revalidated, cacheWritePromise: Promise.resolve(), fromCache: false};
      } catch {
        return {response: cached, cacheWritePromise: Promise.resolve(), fromCache: true};
      }
    }

    const response = await fetchImpl(url);
    return {
      response,
      cacheWritePromise: startCacheWrite(cache, url, response),
      fromCache: false,
    };
  }

  async function fetchCachedResponse(url) {
    const {response} = await fetchCachedEntry(url);
    return response;
  }

  async function fetchArrayBuffer(url, {phase = "download", asset = "", errorPrefix = "WOLF_ASSET"} = {}) {
    const {response, cacheWritePromise, fromCache} = await fetchCachedEntry(url);
    if (!response.ok) {
      await cacheWritePromise;
      throw new Error(`${errorPrefix}_HTTP_${response.status}`);
    }
    try {
      return await readResponseBytesWithProgress(response, {
        phase,
        asset: asset || url,
        fromCache,
        onLoadProgress,
      });
    } finally {
      await cacheWritePromise;
    }
  }

  function emitStreamingFallback(asset, reason) {
    onDiagnostic?.({
      code: "WOLF_WASM_STREAMING_FALLBACK",
      severity: "cosmetic",
      detail: `streaming WASM compilation unavailable for ${asset} (${reason}); fell back to ArrayBuffer compilation`,
    });
  }

  async function loadWasmInternal(
    url,
    {mode, imports = {}, phase = "wasm", asset = "", errorPrefix = "WOLF_WASM"} = {},
  ) {
    const assetName = asset || url;
    const {response, cacheWritePromise, fromCache} = await fetchCachedEntry(url);
    if (!response.ok) {
      await cacheWritePromise;
      throw new Error(`${errorPrefix}_HTTP_${response.status}`);
    }
    let unusedFallbackClone = null;
    try {
      const wasm = getWasm();
      const mime = parseMimeType(response);
      const streamingFn =
        mode === "instantiate" ? wasm?.instantiateStreaming : wasm?.compileStreaming;

      if (typeof streamingFn === "function" && mime === "application/wasm") {
        const fallbackClone = typeof response.clone === "function" ? response.clone() : null;
        unusedFallbackClone = fallbackClone;
        const streamingResponse = wrapResponseForStreamingProgress(response, {
          phase,
          asset: assetName,
          fromCache,
          onLoadProgress,
        });
        try {
          if (mode === "instantiate") {
            const result = await streamingFn.call(wasm, Promise.resolve(streamingResponse), imports);
            return {module: result.module, instance: result.instance, streamed: true};
          }
          const module = await streamingFn.call(wasm, Promise.resolve(streamingResponse));
          return {module, streamed: true};
        } catch (streamErr) {
          emitStreamingFallback(assetName, String(streamErr?.message || streamErr));
          unusedFallbackClone = null;
          const fallbackResp = fallbackClone || (await fetchImpl(url));
          if (!fallbackResp.ok) {
            throw new Error(`${errorPrefix}_HTTP_${fallbackResp.status}`);
          }
          const bytes = await readResponseBytesWithProgress(fallbackResp, {
            phase,
            asset: assetName,
            fromCache: Boolean(fallbackClone && fromCache),
            onLoadProgress,
          });
          if (mode === "instantiate") {
            const result = await wasm.instantiate(bytes, imports);
            return {module: result.module, instance: result.instance, streamed: false};
          }
          const module = await wasm.compile(bytes);
          return {module, streamed: false};
        }
      }

      const reason =
        typeof streamingFn !== "function"
          ? "WebAssembly streaming API unavailable"
          : `MIME type "${mime || "missing"}" is not application/wasm`;
      emitStreamingFallback(assetName, reason);
      const bytes = await readResponseBytesWithProgress(response, {
        phase,
        asset: assetName,
        fromCache,
        onLoadProgress,
      });
      if (mode === "instantiate") {
        const result = await wasm.instantiate(bytes, imports);
        return {module: result.module, instance: result.instance, streamed: false};
      }
      const module = await wasm.compile(bytes);
      return {module, streamed: false};
    } finally {
      if (unusedFallbackClone?.body && typeof unusedFallbackClone.body.cancel === "function") {
        try {
          await unusedFallbackClone.body.cancel();
        } catch {}
      }
      await cacheWritePromise;
    }
  }

  return {
    fetchCachedResponse,
    fetchArrayBuffer,
    compileWasm(url, opts = {}) {
      return loadWasmInternal(url, {...opts, mode: "compile"});
    },
    instantiateWasm(url, imports = {}, opts = {}) {
      return loadWasmInternal(url, {...opts, mode: "instantiate", imports});
    },
  };
}
