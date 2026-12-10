// Retrom wolf-web AudioWorklet processor (`wolf-output`).
// Pulls interleaved stereo f32 PCM chunks directly from the dedicated Worker
// into a fixed-capacity ring buffer with zero per-quantum allocations.

const RING_FRAMES = 16384;
const CHUNK_FRAMES = 2048;
const LOW_WATER_FRAMES = 4096;

class WolfOutputProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ring = new Float32Array(RING_FRAMES * 2);
    this.readIndex = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.feedPort = null;
    this.waitingForChunk = false;

    this.port.onmessage = event => {
      const msg = event.data;
      if (!msg) return;
      if (msg.type === "reset") {
        this.resetRing();
        return;
      }
      if (msg.port) {
        this.feedPort = msg.port;
        this.feedPort.onmessage = feedEvent => {
          this.waitingForChunk = false;
          const chunk = feedEvent.data;
          if (chunk instanceof Float32Array) {
            this.pushInterleaved(chunk);
          }
        };
        this.requestMoreIfNeeded();
      }
    };
  }

  resetRing() {
    this.readIndex = 0;
    this.writeIndex = 0;
    this.queuedFrames = 0;
    this.waitingForChunk = false;
  }

  pushInterleaved(chunk) {
    const incomingFrames = Math.floor(chunk.length / 2);
    const freeFrames = RING_FRAMES - this.queuedFrames;
    const toWrite = Math.min(incomingFrames, freeFrames);
    for (let i = 0; i < toWrite; i += 1) {
      const dst = this.writeIndex * 2;
      const src = i * 2;
      this.ring[dst] = chunk[src];
      this.ring[dst + 1] = chunk[src + 1];
      this.writeIndex += 1;
      if (this.writeIndex >= RING_FRAMES) this.writeIndex = 0;
    }
    this.queuedFrames += toWrite;
  }

  requestMoreIfNeeded() {
    if (
      this.feedPort &&
      !this.waitingForChunk &&
      this.queuedFrames < LOW_WATER_FRAMES &&
      RING_FRAMES - this.queuedFrames >= CHUNK_FRAMES
    ) {
      this.waitingForChunk = true;
      this.feedPort.postMessage(CHUNK_FRAMES);
    }
  }

  process(_inputs, outputs) {
    const output = outputs[0];
    if (!output || output.length === 0) return true;
    const left = output[0];
    const right = output[1];
    const count = left.length;

    for (let i = 0; i < count; i += 1) {
      if (this.queuedFrames > 0) {
        const src = this.readIndex * 2;
        left[i] = this.ring[src];
        if (right) right[i] = this.ring[src + 1];
        this.readIndex += 1;
        if (this.readIndex >= RING_FRAMES) this.readIndex = 0;
        this.queuedFrames -= 1;
      } else {
        left[i] = 0;
        if (right) right[i] = 0;
      }
    }

    this.requestMoreIfNeeded();
    return true;
  }
}

registerProcessor("wolf-output", WolfOutputProcessor);
