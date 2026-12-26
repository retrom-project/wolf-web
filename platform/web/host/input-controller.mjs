// Keyboard (DIK_*), pointer, multi-touch, wheel, and gamepad polling attachment for wolf.mjs.

// DOM KeyboardEvent.code -> WOLF RPG Editor / DirectInput scan codes (0..=255).
export const DIK_MAP = Object.freeze({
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
export const KEY_FALLBACK_MAP = Object.freeze({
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

export function resolveDikCode(event) {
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

export function attachInput(
  canvas,
  send,
  gesture,
  getSize,
  isDialogOpen,
  isPaused = () => false,
  deps = {},
) {
  const {
    mapClientPointToLogical,
    createPointerMoveCoalescer,
    mergeConnectedGamepadsSources,
    getPointerOptions = null,
  } = deps;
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
      getPointerOptions ? getPointerOptions() : null,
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
