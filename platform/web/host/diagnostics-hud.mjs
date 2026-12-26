// Zero-overhead on-demand Diagnostics HUD overlay for wolf-web (`wolf-host-v1`).
// Pure leaf ESM helper (zero relative imports so build_retrom_candidate.py inlines cleanly).
//
// ZERO-OVERHEAD GUARANTEE:
// When hidden (default), ZERO HUD DOM nodes are created or attached to the document, and the
// worker does not serialize or post telemetry snapshots.

const HUD_ROOT_ATTR = "data-wolf-debug-hud";
const MIB = 1024 * 1024;
const MAX_HUD_RECENT_CODES = 20;
const HUD_DIAG_CODE_RE = /^[A-Z][A-Z0-9_]{1,63}$/;

function formatMiB(bytes) {
  const num = Number(bytes);
  if (!Number.isFinite(num) || num <= 0) return "0.0";
  return (num / MIB).toFixed(1);
}

function formatPct(ratio) {
  const num = Number(ratio);
  if (!Number.isFinite(num) || num <= 0) return "0%";
  return `${Math.round(Math.min(1, num) * 100)}%`;
}

function formatFixed1(value) {
  const num = Number(value);
  return Number.isFinite(num) && num >= 0 ? num.toFixed(1) : "0.0";
}

function isEditableTarget(target) {
  if (!target || typeof target !== "object") return false;
  const tag = String(target.tagName || "").toUpperCase();
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || Boolean(target.isContentEditable);
}

/**
 * Parses an optional keyboard shortcut specification (e.g. `"Ctrl+Shift+D"`, `"F9"`).
 * Returns `null` when disabled (`null`, `undefined`, `false`, or empty string).
 */
export function parseHudShortcut(shortcut) {
  if (typeof shortcut !== "string") return null;
  const trimmed = shortcut.trim();
  if (!trimmed) return null;
  const parts = trimmed
    .split("+")
    .map(p => p.trim())
    .filter(Boolean);
  if (parts.length === 0) return null;

  let ctrl = false;
  let shift = false;
  let alt = false;
  let meta = false;
  let key = "";
  for (const part of parts) {
    const lower = part.toLowerCase();
    if (lower === "ctrl" || lower === "control") ctrl = true;
    else if (lower === "shift") shift = true;
    else if (lower === "alt" || lower === "option") alt = true;
    else if (lower === "meta" || lower === "cmd" || lower === "command" || lower === "super") {
      meta = true;
    } else {
      key = lower;
    }
  }
  if (!key) return null;
  return {ctrl, shift, alt, meta, key};
}

/**
 * Returns `true` when `event` matches the parsed shortcut descriptor.
 */
export function matchesHudShortcut(event, parsed) {
  if (!parsed || !event) return false;
  if (
    Boolean(event.ctrlKey) !== parsed.ctrl ||
    Boolean(event.shiftKey) !== parsed.shift ||
    Boolean(event.altKey) !== parsed.alt ||
    Boolean(event.metaKey) !== parsed.meta
  ) {
    return false;
  }
  const evKey = typeof event.key === "string" ? event.key.toLowerCase() : "";
  if (evKey === parsed.key) return true;
  if (parsed.key.length === 1 && typeof event.code === "string") {
    return event.code.toLowerCase() === `key${parsed.key}`;
  }
  return false;
}

function applyRootStyle(el) {
  el.style.position = "fixed";
  el.style.top = "max(8px, env(safe-area-inset-top, 0px))";
  el.style.right = "max(8px, env(safe-area-inset-right, 0px))";
  el.style.zIndex = "2147483645";
  el.style.maxWidth = "min(360px, calc(100vw - 16px - env(safe-area-inset-left, 0px) - env(safe-area-inset-right, 0px)))";
  el.style.padding = "8px 10px";
  el.style.borderRadius = "6px";
  el.style.border = "1px solid rgba(148, 163, 184, 0.35)";
  el.style.background = "rgba(15, 23, 42, 0.86)";
  el.style.color = "#e2e8f0";
  el.style.fontFamily = "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace";
  el.style.fontSize = "11px";
  el.style.lineHeight = "1.4";
  el.style.pointerEvents = "auto";
  el.style.userSelect = "text";
  el.style.boxShadow = "0 4px 16px rgba(0, 0, 0, 0.45)";
}

function makeButton(doc, label, action) {
  const btn = doc.createElement("button");
  btn.type = "button";
  btn.textContent = label;
  btn.setAttribute("data-wolf-hud-action", action);
  btn.style.fontFamily = "inherit";
  btn.style.fontSize = "10px";
  btn.style.padding = "2px 6px";
  btn.style.borderRadius = "4px";
  btn.style.border = "1px solid rgba(148, 163, 184, 0.45)";
  btn.style.background = "rgba(30, 41, 59, 0.9)";
  btn.style.color = "#f8fafc";
  btn.style.cursor = "pointer";
  return btn;
}

/**
 * Creates a lazily mounted Diagnostics HUD controller for `canvas`.
 * Hidden by default (`0` DOM nodes until `setVisible(true)` is called).
 */
export function createDiagnosticsHud(canvas, options = {}) {
  const doc = canvas?.ownerDocument || globalThis.document;
  const win = doc?.defaultView || globalThis;
  const parsedShortcut = parseHudShortcut(options.shortcut ?? null);
  const onVisibilityChange =
    typeof options.onVisibilityChange === "function" ? options.onVisibilityChange : null;
  const exportReport = typeof options.exportReport === "function" ? options.exportReport : null;
  const isDialogOpen = typeof options.isDialogOpen === "function" ? options.isDialogOpen : null;

  let visible = false;
  let disposed = false;
  let rootEl = null;
  let rows = null;
  let statusEl = null;
  let latestSnapshot = null;

  function setStatus(text) {
    if (statusEl) {
      statusEl.textContent = text;
    }
  }

  function renderSnapshot(snap) {
    if (!visible || !rows) return;
    if (!snap || typeof snap !== "object") {
      rows.perf.textContent = "FPS: -- | Avg: -- ms | P95: -- ms";
      rows.backend.textContent = "Backend: --";
      rows.vram.textContent = "VRAM: --";
      rows.audio.textContent = "Audio/OGV: --";
      rows.compat.textContent = "Compat: --";
      rows.recent.textContent = "Recent: none";
      rows.game.textContent = "Game: --";
      return;
    }

    const perf = snap.performance || {};
    rows.perf.textContent =
      `FPS: ${formatFixed1(perf.fps)} | Avg: ${formatFixed1(perf.avgFrameMs)}ms | P95: ${formatFixed1(perf.p95FrameMs)}ms`;

    const vp = Array.isArray(snap.viewport) ? `${snap.viewport[0]}x${snap.viewport[1]}` : "--";
    const scale = Number(snap.renderScale) || 1;
    rows.backend.textContent =
      `Backend: ${snap.backend || "Software2D"} (rec: ${snap.deviceRecoveryCount || 0}) | ${vp} @${scale}x`;

    const tc = snap.textureCache || {};
    const at = snap.textureAtlas || {};
    const bf = snap.bakedFilterCache || {};
    rows.vram.textContent =
      `Tex: ${formatMiB(tc.usedBytes)}/${formatMiB(tc.budgetBytes)}MiB (ev:${tc.evictionCount || 0})` +
      ` | Atlas: ${at.activePages || 0}/${at.maxPages || 0}p ${formatPct(at.utilization)}` +
      ` | Flt: ${formatMiB(bf.usedBytes)}MiB (${formatPct(bf.hitRate)})`;

    const ar = snap.audioRing || {};
    const vid = snap.video || {};
    rows.audio.textContent =
      `SAB: ${ar.fillFrames || 0}/${ar.capacityFrames || 0} (${formatPct(ar.fillRatio)}, ur:${ar.underrunCount || 0})` +
      ` | SF2: ${snap.soundfontStatus || "none"}` +
      ` | OGV: ${vid.activeStreams || 0} (${formatMiB(vid.residentBytes)}MiB)`;

    const cm = snap.compat || {};
    const st = snap.stuckDetector;
    const stuckText = st
      ? `${st.consecutiveStuckTicks || 0}/${st.thresholdTicks || 0}${st.lastSeverity ? ` (${st.lastSeverity})` : ""}`
      : "n/a";
    rows.compat.textContent =
      `Compat: cosm:${cm.cosmetic || 0} miss:${cm.assetMissing || 0} haz:${cm.logicHazard || 0} | Stuck: ${stuckText}`;

    const recentList = Array.isArray(cm.recent) ? cm.recent : [];
    if (recentList.length === 0) {
      rows.recent.textContent = "Recent: none";
    } else {
      const start = Math.max(0, recentList.length - MAX_HUD_RECENT_CODES);
      const formatted = [];
      for (let i = start; i < recentList.length && formatted.length < MAX_HUD_RECENT_CODES; i += 1) {
        const entry = recentList[i];
        if (!entry || typeof entry !== "object") continue;
        const rawCode = typeof entry.code === "string" ? entry.code.trim() : "";
        const code = HUD_DIAG_CODE_RE.test(rawCode) ? rawCode : "UNKNOWN_CODE";
        const op =
          Number.isFinite(Number(entry.opcode)) && entry.opcode !== null && entry.opcode !== undefined
            ? `(op=${Math.trunc(Number(entry.opcode))})`
            : "";
        const cnt = Number(entry.count) > 1 ? `×${Math.trunc(Number(entry.count))}` : "";
        formatted.push(`${code}${op}${cnt}`);
      }
      rows.recent.textContent = formatted.length > 0 ? `Recent: ${formatted.join(", ")}` : "Recent: none";
    }

    const gm = snap.gameMetadata;
    if (gm && typeof gm === "object") {
      const hdr = gm.binaryHeaderVersion != null ? ` (${gm.binaryHeaderVersion})` : "";
      const prof =
        Array.isArray(gm.encryptionProfiles) && gm.encryptionProfiles.length > 0
          ? ` [${gm.encryptionProfiles.join(",")}]`
          : "";
      rows.game.textContent =
        `Game: ${gm.wolfGeneration || "unknown"}${hdr} | ${gm.archiveFormat || "unknown"}${prof} | ${gm.inferredEncoding || "auto"}`;
    } else {
      rows.game.textContent = "Game: unmounted";
    }
  }

  async function handleCopyJson() {
    if (!exportReport) return;
    try {
      const report = await exportReport();
      const text = JSON.stringify(report, null, 2);
      const clipboard = win?.navigator?.clipboard;
      if (clipboard && typeof clipboard.writeText === "function") {
        await clipboard.writeText(text);
        setStatus("Copied sanitized JSON report");
      } else {
        setStatus("Clipboard API unavailable");
      }
    } catch {
      setStatus("Report export failed");
    }
  }

  async function handleDownloadJson() {
    if (!exportReport || !doc || typeof Blob !== "function" || typeof URL?.createObjectURL !== "function") {
      return;
    }
    try {
      const report = await exportReport();
      const text = JSON.stringify(report, null, 2);
      const blob = new Blob([text], {type: "application/json"});
      const url = URL.createObjectURL(blob);
      const link = doc.createElement("a");
      link.href = url;
      link.download = "wolf-diagnostic-report.json";
      link.style.display = "none";
      (doc.body || rootEl)?.appendChild?.(link);
      link.click?.();
      link.remove?.();
      setTimeout(() => {
        try {
          URL.revokeObjectURL(url);
        } catch {}
      }, 0);
      setStatus("Downloaded sanitized JSON report");
    } catch {
      setStatus("Report download failed");
    }
  }

  function mountDom() {
    if (rootEl || !doc || typeof doc.createElement !== "function") return;
    const hostParent = doc.body || canvas?.parentElement;
    if (!hostParent || typeof hostParent.appendChild !== "function") return;

    const root = doc.createElement("div");
    root.setAttribute(HUD_ROOT_ATTR, "true");
    root.setAttribute("role", "status");
    root.setAttribute("aria-live", "off");
    applyRootStyle(root);

    const header = doc.createElement("div");
    header.style.display = "flex";
    header.style.alignItems = "center";
    header.style.justifyContent = "space-between";
    header.style.gap = "6px";
    header.style.marginBottom = "4px";
    header.style.borderBottom = "1px solid rgba(148, 163, 184, 0.25)";
    header.style.paddingBottom = "4px";

    const title = doc.createElement("strong");
    title.textContent = "wolf-web HUD";
    title.style.fontSize = "11px";

    const actions = doc.createElement("div");
    actions.style.display = "flex";
    actions.style.gap = "4px";

    const copyBtn = makeButton(doc, "Copy JSON", "copy");
    copyBtn.addEventListener("click", () => {
      void handleCopyJson();
    });
    const downloadBtn = makeButton(doc, "Download JSON", "download");
    downloadBtn.addEventListener("click", () => {
      void handleDownloadJson();
    });
    const closeBtn = makeButton(doc, "×", "close");
    closeBtn.setAttribute("aria-label", "Hide diagnostics HUD");
    closeBtn.addEventListener("click", () => {
      setVisible(false);
    });

    actions.appendChild(copyBtn);
    actions.appendChild(downloadBtn);
    actions.appendChild(closeBtn);
    header.appendChild(title);
    header.appendChild(actions);
    root.appendChild(header);

    const makeRow = key => {
      const row = doc.createElement("div");
      row.setAttribute("data-wolf-hud-row", key);
      row.style.whiteSpace = "nowrap";
      row.style.overflow = "hidden";
      row.style.textOverflow = "ellipsis";
      root.appendChild(row);
      return row;
    };
    const makeRecentRow = () => {
      const row = doc.createElement("div");
      row.setAttribute("data-wolf-hud-row", "recent");
      row.style.whiteSpace = "normal";
      row.style.wordBreak = "break-word";
      row.style.maxHeight = "48px";
      row.style.overflowY = "auto";
      row.style.fontSize = "10px";
      row.style.color = "#cbd5e1";
      root.appendChild(row);
      return row;
    };

    rows = {
      perf: makeRow("perf"),
      backend: makeRow("backend"),
      vram: makeRow("vram"),
      audio: makeRow("audio"),
      compat: makeRow("compat"),
      recent: makeRecentRow(),
      game: makeRow("game"),
    };

    statusEl = doc.createElement("div");
    statusEl.setAttribute("data-wolf-hud-status", "true");
    statusEl.style.marginTop = "3px";
    statusEl.style.fontSize = "10px";
    statusEl.style.color = "#93c5fd";
    root.appendChild(statusEl);

    hostParent.appendChild(root);
    rootEl = root;
    renderSnapshot(latestSnapshot);
  }

  function unmountDom() {
    if (rootEl) {
      try {
        rootEl.remove?.();
      } catch {}
      rootEl = null;
    }
    rows = null;
    statusEl = null;
    latestSnapshot = null;
  }

  function setVisible(nextVisible, {notify = true} = {}) {
    if (disposed) return false;
    const want = Boolean(nextVisible);
    if (want === visible) return visible;
    visible = want;
    if (visible) {
      mountDom();
    } else {
      unmountDom();
    }
    if (notify) {
      onVisibilityChange?.(visible);
    }
    return visible;
  }

  function update(snapshot) {
    latestSnapshot = snapshot;
    if (visible) {
      renderSnapshot(snapshot);
    }
  }

  const onKeyDown = event => {
    if (disposed || !parsedShortcut) return;
    if (isDialogOpen?.() || isEditableTarget(event?.target)) return;
    if (!matchesHudShortcut(event, parsedShortcut)) return;
    event.preventDefault?.();
    event.stopPropagation?.();
    setVisible(!visible);
  };

  if (parsedShortcut && typeof win?.addEventListener === "function") {
    win.addEventListener("keydown", onKeyDown, true);
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    visible = false;
    unmountDom();
    if (parsedShortcut && typeof win?.removeEventListener === "function") {
      win.removeEventListener("keydown", onKeyDown, true);
    }
  }

  return {
    setVisible,
    isVisible: () => visible,
    update,
    dispose,
  };
}
