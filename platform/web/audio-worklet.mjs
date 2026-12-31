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
const AUDIO_CTRL_CONSUMED_GEN = 7;

const LOW_WATER_FRAMES = 3072;
const WAKE_INTERVAL_QUANTA = 6;
const FADE_OUT_SAMPLES = 16;

class WolfOutputProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ctrl = null;
    this.ring = null;
    this.feedPort = null;
    this.seenResetGen = 0;
    this.quantaSinceWake = WAKE_INTERVAL_QUANTA;
    this.lastL = 0;
    this.lastR = 0;
    this.closed = false;

    this.port.onmessage = event => {
      const msg = event.data;
      if (!msg || typeof msg !== "object") return;
      if (msg.audioSab instanceof SharedArrayBuffer && msg.audioSab.byteLength >= AUDIO_SAB_BYTES) {
        this.ctrl = new Int32Array(msg.audioSab, 0, AUDIO_CTRL_BYTES / 4);
        this.ring = new Float32Array(msg.audioSab, AUDIO_CTRL_BYTES, AUDIO_RING_FRAMES * 2);
        this.seenResetGen = Atomics.load(this.ctrl, AUDIO_CTRL_RESET_GEN);
        Atomics.store(this.ctrl, AUDIO_CTRL_CONSUMED_GEN, this.seenResetGen);
        this.quantaSinceWake = WAKE_INTERVAL_QUANTA;
      }
      if (msg.port) {
        this.feedPort = msg.port;
        this.notifyProducer();
      }
      if ((msg.type === "reset" || msg.type === "close") && this.ctrl) {
        // Only drain locally if this reset generation is still current and not yet acknowledged
        // by the producer; stale reset messages arriving after resume must never discard fresh frames.
        const curResetGen = Atomics.load(this.ctrl, AUDIO_CTRL_RESET_GEN);
        const ackGen = Atomics.load(this.ctrl, AUDIO_CTRL_ACK_GEN);
        const msgGen = typeof msg.resetGen === "number" ? msg.resetGen : curResetGen;
        if (msgGen === curResetGen && ackGen !== curResetGen) {
          const w = Atomics.load(this.ctrl, AUDIO_CTRL_WRITE_POS);
          if (w >= 0 && w < AUDIO_RING_FRAMES) {
            Atomics.store(this.ctrl, AUDIO_CTRL_READ_POS, w);
          }
          this.quantaSinceWake = WAKE_INTERVAL_QUANTA;
        }
      }
      if (msg.type === "close") {
        this.closed = true;
        try {
          this.feedPort?.close?.();
        } catch {}
        this.feedPort = null;
        this.port.onmessage = null;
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
    let i = start;
    if (this.lastL !== 0 || this.lastR !== 0) {
      const ramp = Math.min(FADE_OUT_SAMPLES, count - start);
      const startL = this.lastL;
      const startR = this.lastR;
      for (let k = 0; k < ramp; k += 1) {
        const gain = (ramp - 1 - k) / ramp;
        left[i] = startL * gain;
        if (right) right[i] = startR * gain;
        i += 1;
      }
      this.lastL = ramp > 0 ? left[i - 1] : 0;
      this.lastR = ramp > 0 && right ? right[i - 1] : 0;
      if (ramp === FADE_OUT_SAMPLES || Math.abs(this.lastL) < 1e-6) {
        this.lastL = 0;
      }
      if (ramp === FADE_OUT_SAMPLES || Math.abs(this.lastR) < 1e-6) {
        this.lastR = 0;
      }
    }
    for (; i < count; i += 1) {
      left[i] = 0;
      if (right) right[i] = 0;
    }
  }

  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length === 0) return !this.closed;
    const left = output[0];
    const right = output[1];
    const count = left.length;

    if (this.closed) {
      this.fillSilence(left, right, 0, count);
      return false;
    }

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
        Atomics.store(ctrl, AUDIO_CTRL_CONSUMED_GEN, resetGen);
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
      const sampleL = ring[src];
      const sampleR = ring[src + 1];
      left[i] = sampleL;
      if (right) right[i] = sampleR;
      this.lastL = sampleL;
      this.lastR = sampleR;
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
