// Viewport scaling ("fit" | "integer" | "stretch"), devicePixelRatio clamping,
// native + CSS pseudo-fullscreen + optional landscape orientation lock, pointer
// coordinate mapping, move coalescing, and canvas cursor visibility control.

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

export function normalizeScalingMode(raw) {
  const mode = String(raw || "fit").trim().toLowerCase();
  if (mode === "integer" || mode === "stretch" || mode === "fit") return mode;
  return "fit";
}

export function clampDevicePixelRatio(rawDpr, maxDevicePixelRatio = null) {
  const base = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
  if (Number.isFinite(maxDevicePixelRatio) && maxDevicePixelRatio > 0) {
    return Math.min(base, maxDevicePixelRatio);
  }
  return base;
}

export function computeCanvasViewportLayout({
  containerWidth,
  containerHeight,
  logicalWidth,
  logicalHeight,
  scalingMode = "fit",
  devicePixelRatio = 1,
  maxDevicePixelRatio = null,
}) {
  const cw = Math.max(Number(containerWidth) || 0, 0);
  const ch = Math.max(Number(containerHeight) || 0, 0);
  const lw = Math.max(Number(logicalWidth) || 1, 1);
  const lh = Math.max(Number(logicalHeight) || 1, 1);
  const mode = normalizeScalingMode(scalingMode);
  const effectiveDpr = clampDevicePixelRatio(devicePixelRatio, maxDevicePixelRatio);

  if (cw <= 0 || ch <= 0) {
    return {
      cssWidth: lw,
      cssHeight: lh,
      offsetX: 0,
      offsetY: 0,
      scaleX: 1,
      scaleY: 1,
      effectiveMode: mode === "stretch" ? "stretch" : "fit",
      effectiveDpr,
      backingWidth: Math.max(1, Math.round(lw * effectiveDpr)),
      backingHeight: Math.max(1, Math.round(lh * effectiveDpr)),
      pixelated: mode === "integer",
    };
  }

  let cssWidth = cw;
  let cssHeight = ch;
  let effectiveMode = mode;
  let pixelated = false;

  if (mode === "stretch") {
    cssWidth = cw;
    cssHeight = ch;
    effectiveMode = "stretch";
  } else if (mode === "integer") {
    const intFactor = Math.floor(Math.min(cw / lw, ch / lh));
    if (intFactor >= 1) {
      cssWidth = lw * intFactor;
      cssHeight = lh * intFactor;
      effectiveMode = "integer";
      pixelated = true;
    } else {
      const scale = Math.min(cw / lw, ch / lh);
      cssWidth = lw * scale;
      cssHeight = lh * scale;
      effectiveMode = "fit";
    }
  } else {
    const scale = Math.min(cw / lw, ch / lh);
    cssWidth = lw * scale;
    cssHeight = lh * scale;
    effectiveMode = "fit";
  }

  const offsetX = mode === "stretch" ? 0 : (cw - cssWidth) * 0.5;
  const offsetY = mode === "stretch" ? 0 : (ch - cssHeight) * 0.5;
  return {
    cssWidth,
    cssHeight,
    offsetX,
    offsetY,
    scaleX: cssWidth / lw,
    scaleY: cssHeight / lh,
    effectiveMode,
    effectiveDpr,
    backingWidth: Math.max(1, Math.round(cssWidth * effectiveDpr)),
    backingHeight: Math.max(1, Math.round(cssHeight * effectiveDpr)),
    pixelated,
  };
}

/**
 * Map DOM client pointer coordinates to logical WOLF game coordinates while accurately
 * accounting for CSS border, padding, CSS transforms, `object-fit` (`contain`, `cover`,
 * `scale-down`, `none`, `fill`), `object-position`, and explicit `scalingMode`
 * (`"fit"`, `"integer"`, `"stretch"`).
 */
export function mapClientPointToLogical(
  clientX,
  clientY,
  rect,
  logicalSize,
  style = null,
  layoutSize = null,
  options = null,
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

  const explicitMode =
    options && typeof options.scalingMode === "string"
      ? normalizeScalingMode(options.scalingMode)
      : null;

  let drawnW = boxW;
  let drawnH = boxH;
  let objectFit = String(style?.objectFit || "fill").trim().toLowerCase();

  if (explicitMode === "integer") {
    const intFactor = Math.floor(Math.min(boxW / w, boxH / h));
    if (intFactor >= 1) {
      drawnW = w * intFactor;
      drawnH = h * intFactor;
    } else {
      const scale = Math.min(boxW / w, boxH / h);
      drawnW = w * scale;
      drawnH = h * scale;
    }
    objectFit = "contain";
  } else if (explicitMode === "fit") {
    const scale = Math.min(boxW / w, boxH / h);
    drawnW = w * scale;
    drawnH = h * scale;
    objectFit = "contain";
  } else if (explicitMode === "stretch") {
    drawnW = boxW;
    drawnH = boxH;
    objectFit = "fill";
  } else if (objectFit === "contain" || (objectFit === "scale-down" && (w > boxW || h > boxH))) {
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

const PSEUDO_FS_STYLES = {
  position: "fixed",
  inset: "0",
  width: "100vw",
  height: "100vh",
  maxWidth: "none",
  maxHeight: "none",
  margin: "0",
  padding: "0",
  background: "#000000",
  zIndex: "2147483630",
  display: "flex",
  alignItems: "center",
  justifyContent: "center",
  boxSizing: "border-box",
};

export function createViewportManager(canvas, config = {}) {
  const doc = canvas?.ownerDocument || globalThis.document || null;
  const win = doc?.defaultView || globalThis;
  let explicitScalingMode = config.scalingMode !== undefined && config.scalingMode !== null;
  let scalingMode = normalizeScalingMode(config.scalingMode);
  const maxDevicePixelRatio =
    Number.isFinite(config.maxDevicePixelRatio) && config.maxDevicePixelRatio > 0
      ? config.maxDevicePixelRatio
      : null;
  const lockLandscapeOnFullscreen = Boolean(config.lockLandscapeOnFullscreen);
  const fullscreenTarget = config.fullscreenTarget || canvas?.parentElement || canvas || null;

  let logicalSize = {
    width: Math.max(Number(canvas?.width) || 640, 1),
    height: Math.max(Number(canvas?.height) || 480, 1),
  };
  let pseudoFullscreen = false;
  let savedTargetStyles = null;
  let orientationLocked = false;
  let disposed = false;
  const bindings = [];

  const hasCanvasStyle = Boolean(canvas?.style);
  const savedCanvasStyles = hasCanvasStyle
    ? {
        aspectRatio: canvas.style.aspectRatio,
        objectFit: canvas.style.objectFit,
        objectPosition: canvas.style.objectPosition,
        imageRendering: canvas.style.imageRendering,
        width: canvas.style.width,
        height: canvas.style.height,
      }
    : null;

  function getEffectiveDpr() {
    return clampDevicePixelRatio(win?.devicePixelRatio ?? 1, maxDevicePixelRatio);
  }

  function readContainerRect() {
    if (pseudoFullscreen) {
      const vw = Number(win?.innerWidth) || 0;
      const vh = Number(win?.innerHeight) || 0;
      if (vw > 0 && vh > 0) return {width: vw, height: vh};
    }
    const parent = canvas?.parentElement;
    if (parent && typeof parent.getBoundingClientRect === "function") {
      const r = parent.getBoundingClientRect();
      if (r && r.width > 0 && r.height > 0) return {width: r.width, height: r.height};
    }
    if (canvas && typeof canvas.getBoundingClientRect === "function") {
      const r = canvas.getBoundingClientRect();
      if (r && r.width > 0 && r.height > 0) return {width: r.width, height: r.height};
    }
    return {
      width: Number(win?.innerWidth) || logicalSize.width,
      height: Number(win?.innerHeight) || logicalSize.height,
    };
  }

  function applyLayout(nextLogicalSize = null) {
    if (nextLogicalSize && nextLogicalSize.width > 0 && nextLogicalSize.height > 0) {
      logicalSize = {width: nextLogicalSize.width, height: nextLogicalSize.height};
    }
    const container = readContainerRect();
    const layout = computeCanvasViewportLayout({
      containerWidth: container.width,
      containerHeight: container.height,
      logicalWidth: logicalSize.width,
      logicalHeight: logicalSize.height,
      scalingMode,
      devicePixelRatio: win?.devicePixelRatio ?? 1,
      maxDevicePixelRatio,
    });
    if (hasCanvasStyle) {
      const inFullscreen = isFullscreen();
      canvas.style.aspectRatio = `${logicalSize.width} / ${logicalSize.height}`;
      if (!explicitScalingMode && !inFullscreen) {
        canvas.style.objectFit = savedCanvasStyles.objectFit ?? "";
        canvas.style.objectPosition = savedCanvasStyles.objectPosition ?? "";
        canvas.style.imageRendering = savedCanvasStyles.imageRendering ?? "";
        canvas.style.width = savedCanvasStyles.width ?? "";
        canvas.style.height = savedCanvasStyles.height ?? "";
      } else if (scalingMode === "integer") {
        canvas.style.objectFit = "contain";
        canvas.style.objectPosition = "50% 50%";
        canvas.style.imageRendering = layout.pixelated
          ? "pixelated"
          : savedCanvasStyles.imageRendering ?? "";
        if (layout.effectiveMode === "integer") {
          canvas.style.width = `${layout.cssWidth}px`;
          canvas.style.height = `${layout.cssHeight}px`;
        } else {
          canvas.style.width = inFullscreen ? "100%" : savedCanvasStyles.width ?? "";
          canvas.style.height = inFullscreen ? "100%" : savedCanvasStyles.height ?? "";
        }
      } else {
        canvas.style.objectFit = scalingMode === "stretch" ? "fill" : "contain";
        canvas.style.objectPosition = "50% 50%";
        canvas.style.imageRendering = savedCanvasStyles.imageRendering ?? "";
        canvas.style.width = inFullscreen ? "100%" : savedCanvasStyles.width ?? "";
        canvas.style.height = inFullscreen ? "100%" : savedCanvasStyles.height ?? "";
      }
    }
    config.onLayout?.(layout);
    return layout;
  }

  function isNativeFullscreen() {
    if (!doc || !fullscreenTarget) return false;
    const fsEl = doc.fullscreenElement || doc.webkitFullscreenElement || null;
    if (!fsEl) return false;
    if (fsEl === fullscreenTarget || fsEl === canvas) return true;
    return typeof fsEl.contains === "function" && canvas ? fsEl.contains(canvas) : false;
  }

  function isFullscreen() {
    return isNativeFullscreen() || pseudoFullscreen;
  }

  function activatePseudoFullscreen() {
    if (!fullscreenTarget?.style) return false;
    if (!pseudoFullscreen) {
      savedTargetStyles = {};
      for (const key of Object.keys(PSEUDO_FS_STYLES)) {
        savedTargetStyles[key] = fullscreenTarget.style[key];
        fullscreenTarget.style[key] = PSEUDO_FS_STYLES[key];
      }
      if (fullscreenTarget.dataset) {
        fullscreenTarget.dataset.wolfPseudoFullscreen = "true";
      }
      pseudoFullscreen = true;
    }
    return true;
  }

  function deactivatePseudoFullscreen() {
    if (!pseudoFullscreen) return;
    pseudoFullscreen = false;
    if (fullscreenTarget?.style && savedTargetStyles) {
      for (const [key, prevVal] of Object.entries(savedTargetStyles)) {
        fullscreenTarget.style[key] = prevVal ?? "";
      }
    }
    savedTargetStyles = null;
    if (fullscreenTarget?.dataset) {
      delete fullscreenTarget.dataset.wolfPseudoFullscreen;
    }
  }

  async function tryLockLandscape() {
    if (!lockLandscapeOnFullscreen) return false;
    const orientation = win?.screen?.orientation;
    if (!orientation || typeof orientation.lock !== "function") return false;
    try {
      await orientation.lock("landscape");
      orientationLocked = true;
      return true;
    } catch {
      return false;
    }
  }

  function tryUnlockOrientation() {
    if (!orientationLocked) return;
    orientationLocked = false;
    try {
      win?.screen?.orientation?.unlock?.();
    } catch {}
  }

  async function enterFullscreen() {
    if (disposed || !fullscreenTarget) return false;
    let entered = isNativeFullscreen();
    if (!entered) {
      const req =
        fullscreenTarget.requestFullscreen || fullscreenTarget.webkitRequestFullscreen || null;
      if (typeof req === "function") {
        try {
          await req.call(fullscreenTarget);
          entered = true;
        } catch {
          entered = false;
        }
      }
    }
    if (!entered) {
      entered = activatePseudoFullscreen();
    }
    if (entered) {
      await tryLockLandscape();
      applyLayout();
    }
    return entered;
  }

  async function exitFullscreen() {
    tryUnlockOrientation();
    if (isNativeFullscreen()) {
      const exitFn = doc?.exitFullscreen || doc?.webkitExitFullscreen || null;
      if (typeof exitFn === "function") {
        try {
          await exitFn.call(doc);
        } catch {}
      }
    }
    deactivatePseudoFullscreen();
    applyLayout();
    return false;
  }

  function toggleFullscreen() {
    return isFullscreen() ? exitFullscreen() : enterFullscreen();
  }

  const onViewportChange = () => {
    if (disposed) return;
    if (!isFullscreen()) {
      tryUnlockOrientation();
    }
    applyLayout();
  };
  if (typeof win?.addEventListener === "function") {
    win.addEventListener("resize", onViewportChange);
    bindings.push(() => win.removeEventListener("resize", onViewportChange));
  }
  if (typeof doc?.addEventListener === "function") {
    for (const evName of ["fullscreenchange", "webkitfullscreenchange"]) {
      doc.addEventListener(evName, onViewportChange);
      bindings.push(() => doc.removeEventListener(evName, onViewportChange));
    }
  }

  return {
    applyLayout,
    getEffectiveDpr,
    getScalingMode: () => scalingMode,
    setScalingMode(next) {
      explicitScalingMode = next !== undefined && next !== null;
      scalingMode = normalizeScalingMode(next);
      return applyLayout();
    },
    enterFullscreen,
    exitFullscreen,
    toggleFullscreen,
    isFullscreen,
    isPseudoFullscreen: () => pseudoFullscreen,
    dispose() {
      disposed = true;
      tryUnlockOrientation();
      deactivatePseudoFullscreen();
      for (const remove of bindings) remove();
      bindings.length = 0;
      if (hasCanvasStyle && savedCanvasStyles) {
        canvas.style.aspectRatio = savedCanvasStyles.aspectRatio ?? "";
        canvas.style.objectFit = savedCanvasStyles.objectFit ?? "";
        canvas.style.objectPosition = savedCanvasStyles.objectPosition ?? "";
        canvas.style.imageRendering = savedCanvasStyles.imageRendering ?? "";
        canvas.style.width = savedCanvasStyles.width ?? "";
        canvas.style.height = savedCanvasStyles.height ?? "";
      }
    },
  };
}
