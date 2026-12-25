// Retrom wolf-web AudioWorklet processor (`wolf-output`).
// Consumes interleaved stereo f32 PCM from a fixed 64 KiB SharedArrayBuffer
// lock-free SPSC ring with generation-fenced reset and zero per-quantum allocations.

const AUDIO_SAB_BYTES = 64 * 1024;
const AUDIO_CTRL_BYTES = 64;
const AUDIO_RING_FRAMES = (AUDIO_SAB_BYTES - AUDIO_CTRL_BYTES) / 8; // 8184 stereo f32 frames
const AUDIO_CTRL_WRITE_POS = 0;
const AUDIO_CTRL_READ_POS = 1;
const AUDIO_CTRL_RESET_GEN = 2;
const AUDIO_CTRL_ACK_GEN = 3;
const AUDIO_CTRL_RESET_BASE = 4;
const AUDIO_CTRL_ACTIVE = 5;
const AUDIO_CTRL_UNDERRUNS = 6;

const LOW_WATER_FRAMES = 3072;
const WAKE_INTERVAL_QUANTA = 6;

class WolfOutputProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ctrl = null;
    this.ring = null;
    this.feedPort = null;
    this.seenResetGen = 0;
    this.quantaSinceWake = WAKE_INTERVAL_QUANTA;

    this.port.onmessage = event => {
      const msg = event.data;
      if (!msg || typeof msg !== "object") return;
      if (msg.audioSab instanceof SharedArrayBuffer && msg.audioSab.byteLength >= AUDIO_SAB_BYTES) {
        this.ctrl = new Int32Array(msg.audioSab, 0, AUDIO_CTRL_BYTES / 4);
        this.ring = new Float32Array(msg.audioSab, AUDIO_CTRL_BYTES, AUDIO_RING_FRAMES * 2);
        this.seenResetGen = Atomics.load(this.ctrl, AUDIO_CTRL_RESET_GEN);
        this.quantaSinceWake = WAKE_INTERVAL_QUANTA;
      }
      if (msg.port) {
        this.feedPort = msg.port;
        this.notifyProducer();
      }
      if (msg.type === "reset" && this.ctrl) {
        // Immediate local drain hint; authoritative fence is CTRL_RESET_GEN / CTRL_ACK_GEN.
        const w = Atomics.load(this.ctrl, AUDIO_CTRL_WRITE_POS);
        Atomics.store(this.ctrl, AUDIO_CTRL_READ_POS, w);
        this.quantaSinceWake = WAKE_INTERVAL_QUANTA;
      }
    };
  }

  notifyProducer() {
    if (!this.feedPort) return;
    this.quantaSinceWake = 0;
    try {
      this.feedPort.postMessage(1);
    } catch {}
  }

  fillSilence(left, right, start, count) {
    for (let i = start; i < count; i += 1) {
      left[i] = 0;
      if (right) right[i] = 0;
    }
  }

  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length === 0) return true;
    const left = output[0];
    const right = output[1];
    const count = left.length;

    const ctrl = this.ctrl;
    const ring = this.ring;
    if (!ctrl || !ring) {
      this.fillSilence(left, right, 0, count);
      return true;
    }

    const resetGen = Atomics.load(ctrl, AUDIO_CTRL_RESET_GEN);
    if (resetGen !== this.seenResetGen) {
      if (Atomics.load(ctrl, AUDIO_CTRL_ACK_GEN) === resetGen) {
        const base = Atomics.load(ctrl, AUDIO_CTRL_RESET_BASE);
        const safeBase = base >= 0 && base < AUDIO_RING_FRAMES ? base : 0;
        Atomics.store(ctrl, AUDIO_CTRL_READ_POS, safeBase);
        this.seenResetGen = resetGen;
      } else {
        // Producer has not yet acknowledged the reset generation: drain stale frames and output silence.
        const w = Atomics.load(ctrl, AUDIO_CTRL_WRITE_POS);
        const safeW = w >= 0 && w < AUDIO_RING_FRAMES ? w : 0;
        Atomics.store(ctrl, AUDIO_CTRL_READ_POS, safeW);
        this.fillSilence(left, right, 0, count);
        this.quantaSinceWake += 1;
        if (this.quantaSinceWake >= WAKE_INTERVAL_QUANTA) {
          this.notifyProducer();
        }
        return true;
      }
    }

    if (Atomics.load(ctrl, AUDIO_CTRL_ACTIVE) === 0) {
      this.fillSilence(left, right, 0, count);
      return true;
    }

    const w = Atomics.load(ctrl, AUDIO_CTRL_WRITE_POS);
    let r = Atomics.load(ctrl, AUDIO_CTRL_READ_POS);
    if (w < 0 || w >= AUDIO_RING_FRAMES || r < 0 || r >= AUDIO_RING_FRAMES) {
      this.fillSilence(left, right, 0, count);
      return true;
    }

    const avail = w >= r ? w - r : AUDIO_RING_FRAMES - r + w;
    const take = avail < count ? avail : count;

    for (let i = 0; i < take; i += 1) {
      const src = r * 2;
      left[i] = ring[src];
      if (right) right[i] = ring[src + 1];
      r += 1;
      if (r >= AUDIO_RING_FRAMES) r = 0;
    }

    if (take > 0) {
      Atomics.store(ctrl, AUDIO_CTRL_READ_POS, r);
    }

    if (take < count) {
      this.fillSilence(left, right, take, count);
      Atomics.add(ctrl, AUDIO_CTRL_UNDERRUNS, 1);
    }

    const remaining = avail - take;
    this.quantaSinceWake += 1;
    if (remaining < LOW_WATER_FRAMES && this.quantaSinceWake >= WAKE_INTERVAL_QUANTA) {
      this.notifyProducer();
    }

    return true;
  }
}

registerProcessor("wolf-output", WolfOutputProcessor);
