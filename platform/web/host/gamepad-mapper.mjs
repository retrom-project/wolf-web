// W3C Standard Gamepad single-button single-target mapper, analog deadzone normalization,
// multi-pad merge, and Web Gamepad Haptics (vibrationActuator) dispatch.

export const GAMEPAD_AXIS_DEADZONE = 0.35;

// W3C Standard Gamepad button index (0..=11) -> WOLF pad_buttons bit (4..=15, codes 301..=312).
// Matches native WOLF RPG Editor's DxLib XInput mapping (Buttons[0..=9] -> PAD_INPUT_1..=10,
// plus GetJoypadXInputState LeftTrigger/RightTrigger -> PAD_INPUT_11/12 = bits 14/15):
//   0: A / Cross          -> WOLF 301 (bit  4)    6: LT / L2          -> WOLF 311 (bit 14)
//   1: B / Circle         -> WOLF 302 (bit  5)    7: RT / R2          -> WOLF 312 (bit 15)
//   2: X / Square         -> WOLF 303 (bit  6)    8: Back / Select    -> WOLF 307 (bit 10)
//   3: Y / Triangle       -> WOLF 304 (bit  7)    9: Start / Menu     -> WOLF 308 (bit 11)
//   4: LB / L1            -> WOLF 305 (bit  8)   10: L3 (Left Stick)  -> WOLF 309 (bit 12)
//   5: RB / R1            -> WOLF 306 (bit  9)   11: R3 (Right Stick) -> WOLF 310 (bit 13)
export const STANDARD_GAMEPAD_TO_WOLF_BIT = [4, 5, 6, 7, 8, 9, 14, 15, 10, 11, 12, 13];

export function normalizeAnalogAxis(raw) {
  const value = Number.isFinite(raw) ? Math.max(-1, Math.min(1, raw)) : 0;
  if (Math.abs(value) < 0.02) return 0;
  return Math.round(value * 1000);
}

export function mapStandardGamepadSources(pad) {
  if (!pad || !pad.connected) {
    return {
      connected: false,
      dpad: 0,
      povDpad: 0,
      lstickDpad: 0,
      buttons: 0,
      lx: 0,
      ly: 0,
      rx: 0,
      ry: 0,
    };
  }
  const pressed = idx => {
    const b = pad.buttons?.[idx];
    return Boolean(b && (b.pressed || (b.value ?? 0) >= 0.5));
  };
  const ax0 = pad.axes?.[0] ?? 0;
  const ax1 = pad.axes?.[1] ?? 0;
  const ax2 = pad.axes?.[2] ?? 0;
  const ax3 = pad.axes?.[3] ?? 0;
  const lx = normalizeAnalogAxis(ax0);
  const ly = normalizeAnalogAxis(ax1);
  const rx = normalizeAnalogAxis(ax2);
  const ry = normalizeAnalogAxis(ax3);
  let povDpad = 0;
  if (pressed(12)) povDpad |= 0x01; // up
  if (pressed(13)) povDpad |= 0x02; // down
  if (pressed(14)) povDpad |= 0x04; // left
  if (pressed(15)) povDpad |= 0x08; // right
  let lstickDpad = 0;
  if (ax1 < -GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x01; // up
  if (ax1 > GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x02; // down
  if (ax0 < -GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x04; // left
  if (ax0 > GAMEPAD_AXIS_DEADZONE) lstickDpad |= 0x08; // right
  const dpad = povDpad | lstickDpad;
  // Strictly single-button single-target bijection: W3C buttons 0..=11 map 1:1 onto
  // WOLF pad codes 301..=312 (bits 4..=15) following native DxLib XInput order.
  // D-pad buttons 12..=15 exclusively drive `povDpad`/`dpad` above (no dual mapping).
  let buttons = 0;
  const count = Math.min(STANDARD_GAMEPAD_TO_WOLF_BIT.length, pad.buttons?.length ?? 0);
  for (let i = 0; i < count; i += 1) {
    if (pressed(i)) {
      buttons |= 1 << STANDARD_GAMEPAD_TO_WOLF_BIT[i];
    }
  }
  return {connected: true, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
}

export function mapStandardGamepad(pad) {
  const {connected, dpad, buttons} = mapStandardGamepadSources(pad);
  return {connected, dpad, buttons};
}

export function mergeConnectedGamepadsSources(pads) {
  let connected = false;
  let dpad = 0;
  let povDpad = 0;
  let lstickDpad = 0;
  let buttons = 0;
  let lx = 0;
  let ly = 0;
  let rx = 0;
  let ry = 0;
  if (!pads) {
    return {connected, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
  }
  for (const pad of pads) {
    if (!pad || !pad.connected) continue;
    const mapped = mapStandardGamepadSources(pad);
    if (!mapped.connected) continue;
    connected = true;
    dpad |= mapped.dpad;
    povDpad |= mapped.povDpad;
    lstickDpad |= mapped.lstickDpad;
    buttons |= mapped.buttons;
    if (Math.abs(mapped.lx) > Math.abs(lx)) lx = mapped.lx;
    if (Math.abs(mapped.ly) > Math.abs(ly)) ly = mapped.ly;
    if (Math.abs(mapped.rx) > Math.abs(rx)) rx = mapped.rx;
    if (Math.abs(mapped.ry) > Math.abs(ry)) ry = mapped.ry;
  }
  return {connected, dpad, povDpad, lstickDpad, buttons, lx, ly, rx, ry};
}

export function mergeConnectedGamepads(pads) {
  const {connected, dpad, buttons} = mergeConnectedGamepadsSources(pads);
  return {connected, dpad, buttons};
}

export function applyGamepadHaptics(win, commands, onDiagnostic = null) {
  if (!Array.isArray(commands) || commands.length === 0) return;
  const nav = win?.navigator || globalThis.navigator;
  if (!nav || typeof nav.getGamepads !== "function") return;
  const pads = Array.from(nav.getGamepads() || []).filter(p => p && p.connected !== false);
  if (pads.length === 0) return;
  const reportError = (op, err) => {
    if (err?.name === "NotSupportedError" || err?.name === "AbortError") return;
    onDiagnostic?.({
      code: "WOLF_HAPTIC_ERROR",
      detail: `gamepad haptic ${op} failed: ${err?.message || err}`,
    });
  };
  for (const cmd of commands) {
    if (cmd === "Stop") {
      for (const pad of pads) {
        const actuator = pad.vibrationActuator;
        if (!actuator) continue;
        try {
          const res =
            typeof actuator.reset === "function"
              ? actuator.reset()
              : typeof actuator.playEffect === "function"
                ? actuator.playEffect("dual-rumble", {
                    startDelay: 0,
                    duration: 0,
                    strongMagnitude: 0,
                    weakMagnitude: 0,
                  })
                : null;
          if (res && typeof res.catch === "function") {
            res.catch(err => reportError("reset", err));
          }
        } catch (err) {
          reportError("reset", err);
        }
      }
    } else if (cmd && typeof cmd === "object" && cmd.Rumble) {
      const power = Number(cmd.Rumble.power) || 0;
      const duration = Math.max(0, Math.min(60000, Number(cmd.Rumble.duration_ms) || 0));
      const magnitude = Math.max(0, Math.min(1, power / 1000));
      for (const pad of pads) {
        const actuator = pad.vibrationActuator;
        if (!actuator || typeof actuator.playEffect !== "function") continue;
        try {
          const res = actuator.playEffect("dual-rumble", {
            startDelay: 0,
            duration,
            strongMagnitude: magnitude,
            weakMagnitude: magnitude,
          });
          if (res && typeof res.catch === "function") {
            res.catch(err => reportError("playEffect", err));
          }
        } catch (err) {
          reportError("playEffect", err);
        }
      }
    }
  }
}
