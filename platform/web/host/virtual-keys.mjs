// Multi-touch ref-counted virtual key overlay with full safe-area-inset avoidance
// for notches, Dynamic Island, and bottom home indicator bars.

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
  root.style.cssText = [
    "position:fixed",
    "inset:0",
    "padding:env(safe-area-inset-top, 0px) env(safe-area-inset-right, 0px) env(safe-area-inset-bottom, 0px) env(safe-area-inset-left, 0px)",
    "box-sizing:border-box",
    "pointer-events:none",
    "z-index:2147483640",
    "touch-action:none",
    "user-select:none",
    "-webkit-user-select:none",
  ].join(";");

  const padLayer = doc.createElement("div");
  padLayer.style.cssText = "position:absolute;inset:0;pointer-events:none;";

  const toggleBtn = doc.createElement("button");
  toggleBtn.type = "button";
  toggleBtn.textContent = "Keys";
  toggleBtn.setAttribute("aria-label", "Toggle virtual keys");
  toggleBtn.style.cssText = [
    "position:absolute",
    "top:calc(10px + env(safe-area-inset-top, 0px))",
    "right:calc(10px + env(safe-area-inset-right, 0px))",
    "pointer-events:auto",
    "touch-action:none",
    "padding:6px 10px",
    "border-radius:8px",
    "border:1px solid rgba(255,255,255,.35)",
    "background:rgba(16,18,24,.65)",
    "color:#fff",
    "font:600 12px/1 system-ui,sans-serif",
    "opacity:.85",
  ].join(";");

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
  dpad.style.cssText = [
    "position:absolute",
    "left:calc(14px + env(safe-area-inset-left, 0px))",
    "bottom:calc(14px + env(safe-area-inset-bottom, 0px))",
    "width:150px",
    "height:150px",
    "pointer-events:none",
  ].join(";");
  dpad.append(
    makeBtn("▲", 0xC8, "left:50px;top:0;width:50px;height:50px;"),
    makeBtn("▼", 0xD0, "left:50px;top:100px;width:50px;height:50px;"),
    makeBtn("◀", 0xCB, "left:0;top:50px;width:50px;height:50px;"),
    makeBtn("▶", 0xCD, "left:100px;top:50px;width:50px;height:50px;"),
  );

  const actions = doc.createElement("div");
  actions.style.cssText = [
    "position:absolute",
    "right:calc(14px + env(safe-area-inset-right, 0px))",
    "bottom:calc(14px + env(safe-area-inset-bottom, 0px))",
    "width:154px",
    "height:112px",
    "pointer-events:none",
  ].join(";");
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
