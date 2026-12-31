// WebAudio AudioWorklet ring controller and non-fatal autoplay unlock coordinator.

export const AUDIO_SAB_BYTES = 64 * 1024;
export const AUDIO_CTRL_BYTES = 64;
export const AUDIO_CTRL_RESET_GEN = 2;
export const AUDIO_CTRL_ACTIVE = 5;

export async function openAudio(workletURL) {
  const AudioCtx = globalThis.AudioContext || globalThis.webkitAudioContext;
  if (typeof AudioCtx !== "function") {
    throw new Error("WOLF_AUDIO_UNSUPPORTED");
  }
  const context = new AudioCtx();
  const gain = context.createGain();
  let channel = null;
  try {
    await context.audioWorklet.addModule(workletURL);
    const node = new AudioWorkletNode(context, "wolf-output", {outputChannelCount: [2]});
    node.connect(gain);
    gain.connect(context.destination);
    channel = new MessageChannel();
    const audioSab = new SharedArrayBuffer(AUDIO_SAB_BYTES);
    const audioCtrl = new Int32Array(audioSab, 0, AUDIO_CTRL_BYTES / 4);
    // Keep inactive until the worker finishes WASM boot and pre-fills the ring so startup
    // never accumulates false underruns while the AudioContext is already running.
    Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
    node.port.postMessage({audioSab, port: channel.port1}, [channel.port1]);
    return {
      port: channel.port2,
      audioSab,
      sampleRate: context.sampleRate,
      state: () => context.state,
      resume: () => context.resume(),
      setActive: active => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, active ? 1 : 0);
      },
      resetRing: () => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
        const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
        node.port.postMessage({type: "reset", resetGen});
      },
      pause: async () => {
        if (Atomics.load(audioCtrl, AUDIO_CTRL_ACTIVE) !== 0) {
          Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
          const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
          node.port.postMessage({type: "reset", resetGen});
        }
        try {
          await context.suspend();
        } catch {}
      },
      volume: value => {
        const clamped = Math.max(0, Math.min(1, Number(value) || 0));
        gain.gain.value = clamped;
      },
      connectMediaElement: el => {
        if (typeof context.createMediaElementSource !== "function") {
          return () => {};
        }
        const source = context.createMediaElementSource(el);
        source.connect(gain);
        return () => {
          try {
            source.disconnect();
          } catch {}
        };
      },
      createPcmStream: () => {
        if (
          typeof context.createGain !== "function" ||
          typeof context.createBuffer !== "function" ||
          typeof context.createBufferSource !== "function"
        ) {
          return null;
        }
        const streamGain = context.createGain();
        streamGain.gain.value = 1;
        streamGain.connect(gain);
        const activeSources = new Set();
        let nextStartTime = 0;
        let disposed = false;
        const stopSources = () => {
          for (const src of activeSources) {
            src.onended = null;
            try {
              src.stop();
            } catch {}
            try {
              src.disconnect();
            } catch {}
          }
          activeSources.clear();
          nextStartTime = 0;
        };
        return {
          setVolume: value => {
            if (!disposed) {
              streamGain.gain.value = Math.max(0, Math.min(1, Number(value) || 0));
            }
          },
          getState: () => (disposed ? "closed" : context.state),
          bufferedSec: () => {
            if (disposed || nextStartTime <= 0) return 0;
            return Math.max(0, nextStartTime - context.currentTime);
          },
          scheduleInterleaved: (sampleRate, pcm, playbackRate, onEnded) => {
            if (disposed || context.state !== "running") return false;
            const frames = (pcm.length / 2) | 0;
            if (frames <= 0 || !sampleRate) return false;
            const rate = Math.max(0.0625, Math.min(16, Number(playbackRate) || 1));
            const audioBuf = context.createBuffer(2, frames, sampleRate);
            const ch0 = audioBuf.getChannelData(0);
            const ch1 = audioBuf.getChannelData(1);
            for (let i = 0; i < frames; i += 1) {
              ch0[i] = pcm[i * 2];
              ch1[i] = pcm[i * 2 + 1];
            }
            const src = context.createBufferSource();
            src.buffer = audioBuf;
            src.playbackRate.value = rate;
            src.connect(streamGain);
            const now = context.currentTime;
            const startAt = nextStartTime > now + 0.005 ? nextStartTime : now + 0.02;
            src.start(startAt);
            nextStartTime = startAt + frames / sampleRate / rate;
            activeSources.add(src);
            src.onended = () => {
              activeSources.delete(src);
              try {
                src.disconnect();
              } catch {}
              if (!disposed) onEnded?.();
            };
            return true;
          },
          stopSources,
          dispose: () => {
            if (disposed) return;
            disposed = true;
            stopSources();
            try {
              streamGain.disconnect();
            } catch {}
          },
        };
      },
      close: async () => {
        Atomics.store(audioCtrl, AUDIO_CTRL_ACTIVE, 0);
        const resetGen = Atomics.add(audioCtrl, AUDIO_CTRL_RESET_GEN, 1) + 1;
        try {
          node.port.postMessage({type: "close", resetGen});
        } catch {}
        node.disconnect();
        gain.disconnect();
        try {
          channel.port1.close();
        } catch {}
        try {
          channel.port2.close();
        } catch {}
        try {
          node.port.close?.();
        } catch {}
        try {
          await context.close();
        } catch {}
      },
    };
  } catch (error) {
    try {
      channel?.port1?.close();
    } catch {}
    try {
      channel?.port2?.close();
    } catch {}
    try {
      await context.close();
    } catch {}
    throw error;
  }
}

/**
 * Non-fatal WebAudio unlock coordinator (#110).
 * Swallows autoplay/policy rejections from `AudioContext.resume()` so the session
 * stays alive muted and retries automatically on the next user gesture.
 */
export function createAudioUnlocker(audio, onUnlocked, onWarn) {
  let inFlight = null;
  let warned = false;
  return {
    tryUnlock() {
      if (!audio) {
        onUnlocked?.();
        return Promise.resolve(true);
      }
      if (typeof audio.state === "function" && audio.state() === "running") {
        onUnlocked?.();
        return Promise.resolve(true);
      }
      if (inFlight) return inFlight;
      inFlight = Promise.resolve()
        .then(() => audio.resume())
        .then(() => {
          inFlight = null;
          onUnlocked?.();
          return true;
        })
        .catch(error => {
          inFlight = null;
          if (!warned) {
            warned = true;
            if (typeof onWarn === "function") {
              onWarn(error);
            } else {
              try {
                console.warn("[wolf-web] audio unlock deferred:", error);
              } catch {}
            }
          }
          return false;
        });
      return inFlight;
    },
  };
}
