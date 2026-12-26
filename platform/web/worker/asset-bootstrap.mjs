// Lazy font/soundfont asset coordination and WebGPU probe for wolf-worker.mjs.
// Handles pre-boot VFS font autoload, synchronous/lazy fallback font.ttf requests,
// lazy soundfont.sf2 loading, and offscreen WebGPU device-health probing.

export async function probeWebGpuHealth() {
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

export function mountAndValidateGameFiles(session, message) {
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
  return JSON.parse(mountSummaryJson);
}

export function resolveTargetFps(session, fallbackFps = 60) {
  const raw = typeof session?.target_fps === "function" ? Number(session.target_fps()) : fallbackFps;
  return Number.isFinite(raw) && raw >= 15 && raw <= 60 ? raw : fallbackFps;
}

export function resolveBootViewport(session, message = {}) {
  const logicalWidth =
    (typeof session?.viewport_width === "function" ? Number(session.viewport_width()) : 0) ||
    Number(message?.width) ||
    640;
  const logicalHeight =
    (typeof session?.viewport_height === "function" ? Number(session.viewport_height()) : 0) ||
    Number(message?.height) ||
    480;
  const baseWidth =
    (typeof session?.backing_width === "function" ? Number(session.backing_width()) : 0) ||
    logicalWidth;
  const baseHeight =
    (typeof session?.backing_height === "function" ? Number(session.backing_height()) : 0) ||
    logicalHeight;
  const maxDpr = Number(message?.maxDevicePixelRatio);
  if (!Number.isFinite(maxDpr) || maxDpr <= 0) {
    return {initialWidth: baseWidth, initialHeight: baseHeight};
  }
  const rawDpr = Number(message?.devicePixelRatio);
  const effectiveDpr =
    Number.isFinite(rawDpr) && rawDpr > 0 ? Math.min(rawDpr, maxDpr) : maxDpr;
  const maxWidth = Math.max(1, Math.round(logicalWidth * effectiveDpr));
  const maxHeight = Math.max(1, Math.round(logicalHeight * effectiveDpr));
  return {
    initialWidth: Math.min(baseWidth, maxWidth),
    initialHeight: Math.min(baseHeight, maxHeight),
  };
}

export function applyViewportLayout(session, message) {
  if (!session || !message) return null;
  const backingWidth = Number(message.backingWidth);
  const backingHeight = Number(message.backingHeight);
  const effectiveDpr = Number(message.effectiveDpr);
  if (
    !Number.isFinite(backingWidth) ||
    backingWidth <= 0 ||
    !Number.isFinite(backingHeight) ||
    backingHeight <= 0
  ) {
    return null;
  }
  const layout = {
    effectiveDpr: Number.isFinite(effectiveDpr) && effectiveDpr > 0 ? effectiveDpr : 1,
    backingWidth: Math.max(1, Math.round(backingWidth)),
    backingHeight: Math.max(1, Math.round(backingHeight)),
  };
  if (typeof session.set_viewport_layout === "function") {
    session.set_viewport_layout(layout.backingWidth, layout.backingHeight, layout.effectiveDpr);
  }
  return layout;
}

export async function negotiateRendererPreference(rawRenderer, emitDiagnostic) {
  let requested = String(rawRenderer || "auto").trim().toLowerCase() || "auto";
  if (requested === "auto" || requested === "webgpu") {
    const explicitWebGpu = requested === "webgpu";
    const gpuProbe = await probeWebGpuHealth();
    if (!gpuProbe.ok) {
      if (explicitWebGpu) {
        emitDiagnostic(
          "WOLF_WEBGPU_DOWNGRADED",
          `requested WebGPU renderer unavailable (${gpuProbe.reason || "probe failed"}); falling back to webgl2`,
        );
      }
      requested = "webgl2";
    }
  }
  return requested;
}

export function createLazyAssetBridge({post, emitDiagnostic}) {
  let canLoadFont = false;
  let fontLoadState = "idle"; // "idle" | "requested" | "loaded" | "failed"
  let pendingFontWaiter = null;
  let canLoadSoundfont = false;
  let soundfontLoadState = "idle"; // "idle" | "requested" | "loaded" | "failed"

  function configureFromStart(session, message) {
    if (
      typeof message.textEncoding === "string" &&
      message.textEncoding.trim().length > 0 &&
      typeof session.set_text_encoding === "function"
    ) {
      session.set_text_encoding(message.textEncoding);
    }
    canLoadFont = Boolean(message.canLoadFont);
    fontLoadState = "idle";
    pendingFontWaiter = null;
    if (message.textHook !== null && message.textHook !== undefined) {
      const hookBytes =
        message.textHook instanceof Uint8Array
          ? message.textHook
          : new Uint8Array(message.textHook);
      message.textHook = null;
      if (hookBytes.byteLength > 0) {
        if (typeof session.set_text_hook !== "function") {
          throw new Error("WOLF_TEXT_HOOK_UNSUPPORTED");
        }
        session.set_text_hook(hookBytes);
      }
    }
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
  }

  function rejectPendingFontWaiter(error) {
    if (!pendingFontWaiter) return;
    const waiter = pendingFontWaiter;
    pendingFontWaiter = null;
    waiter.reject(error);
  }

  async function ensurePreBootFonts(session) {
    if (typeof session.autoload_vfs_fonts === "function") {
      session.autoload_vfs_fonts();
    }
    const preBootFontFaces =
      typeof session.font_face_count === "function" ? Number(session.font_face_count()) : -1;
    const forceFallbackFont =
      typeof session.text_hook_font_priority === "function" &&
      Boolean(session.text_hook_font_priority()) &&
      !isFallbackFontLoaded(session);
    if ((preBootFontFaces === 0 || forceFallbackFont) && canLoadFont && fontLoadState === "idle") {
      fontLoadState = "requested";
      await new Promise((resolve, reject) => {
        pendingFontWaiter = {resolve, reject};
        post({type: "need-font"});
      });
    }
  }

  function pollLazyRequests(session, stopped) {
    if (stopped || !session) return;
    if (
      canLoadFont &&
      fontLoadState === "idle" &&
      typeof session.needs_fallback_font === "function" &&
      session.needs_fallback_font()
    ) {
      fontLoadState = "requested";
      post({type: "need-font"});
    }
    if (canLoadSoundfont && soundfontLoadState === "idle" && session.needs_soundfont()) {
      soundfontLoadState = "requested";
      post({type: "need-soundfont"});
    }
  }

  function handleFontPayload(session, message, stopped) {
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
        emitDiagnostic(
          "WOLF_FONT_PARSE_ERROR",
          `failed to load fallback font (${error?.message || error})`,
        );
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
      emitDiagnostic("WOLF_FONT_EMPTY", "received empty fallback font payload");
      rejectPendingFontWaiter(new Error("WOLF_FONT_EMPTY"));
    }
  }

  function handleFontError(message) {
    fontLoadState = "failed";
    const detail = String(message.error || "WOLF_FONT_LOAD_FAILED");
    emitDiagnostic("WOLF_FONT_LOAD_ERROR", detail);
    rejectPendingFontWaiter(new Error(detail));
  }

  function handleSoundfontPayload(session, message, stopped) {
    if (session && !stopped && message.buffer && message.buffer.byteLength > 0) {
      try {
        session.load_soundfont(new Uint8Array(message.buffer));
        soundfontLoadState = "loaded";
        post({type: "soundfont-loaded"});
      } catch (error) {
        soundfontLoadState = "failed";
        emitDiagnostic(
          "WOLF_SOUNDFONT_PARSE_ERROR",
          `failed to load soundfont (${error?.message || error}); MIDI will remain silent`,
        );
      } finally {
        message.buffer = null;
      }
    } else {
      soundfontLoadState = "failed";
      emitDiagnostic("WOLF_SOUNDFONT_EMPTY", "received empty soundfont payload");
    }
  }

  function handleSoundfontError(message) {
    soundfontLoadState = "failed";
    emitDiagnostic(
      "WOLF_SOUNDFONT_LOAD_ERROR",
      String(message.error || "host failed to fetch soundfont"),
    );
  }

  function isFallbackFontLoaded(session) {
    return typeof session?.is_fallback_font_registered === "function"
      ? Boolean(session.is_fallback_font_registered())
      : fontLoadState === "loaded";
  }

  return {
    configureFromStart,
    ensurePreBootFonts,
    pollLazyRequests,
    handleFontPayload,
    handleFontError,
    handleSoundfontPayload,
    handleSoundfontError,
    rejectPendingFontWaiter,
    isFallbackFontLoaded,
  };
}
