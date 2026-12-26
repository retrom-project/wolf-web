import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";
import {fileURLToPath} from "node:url";

import {
  createHostCommandDispatcher,
  OGV_STREAMING_THRESHOLD_BYTES,
} from "../../../platform/web/worker/host-command-dispatch.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../../..");
const OGV_WORKER_PATH = path.join(REPO_ROOT, "platform/web/ogv-worker.mjs");

function createMockStreamingWasm({audioFramesPerPull = 512} = {}) {
  const memory = new WebAssembly.Memory({initial: 8});
  const staging = new Map();
  let nextBufId = 1;
  let nextHandle = 1;
  let heapCursor = 1024;
  const rgbaPtr = 32768;
  const audioPtr = 65536;
  const players = new Map();

  const exports = {
    memory,
    ogv_last_error_len: () => 0,
    ogv_last_error_ptr: () => 0,
    ogv_buf_alloc: len => {
      const id = nextBufId++;
      const ptr = heapCursor;
      heapCursor += (len + 15) & ~15;
      staging.set(id, {ptr, len});
      return id;
    },
    ogv_buf_len: id => staging.get(id)?.len ?? 0,
    ogv_buf_ptr: id => staging.get(id)?.ptr ?? 0,
    ogv_buf_free: id => {
      staging.delete(id);
    },
    ogv_stream_open: (lo, hi) => {
      const id = nextHandle++;
      players.set(id, {
        totalBytes: lo + hi * 0x100000000,
        headersReady: false,
        seeking: false,
        seekAcknowledged: true,
        seekTargetOffset: 0,
        queuedAudioChunks: 0,
        queuedVideoFrames: 0,
        ptsMs: 0,
        audioPtsMs: 0,
        eof: false,
      });
      return id;
    },
    ogv_stream_push_chunk: (handle, bufId) => {
      staging.delete(bufId);
      const p = players.get(handle);
      if (!p) return -1;
      p.headersReady = true;
      p.queuedVideoFrames += 1;
      p.queuedAudioChunks += 1;
      if (p.seeking) {
        if (!p.seekAcknowledged) {
          p.seekAcknowledged = true;
          // Require a second chunk after reload acknowledgement to finish seeking so concurrent
          // audio-pull queueing while seekReloading === true is thoroughly exercised.
          return 0;
        }
        p.seeking = false;
        return 1; // StreamPushOutcome::SeekFrameReady
      }
      return 0;
    },
    ogv_stream_set_eof: handle => {
      const p = players.get(handle);
      if (!p) return -1;
      p.eof = true;
      if (p.seeking) {
        p.seeking = false;
        return 1;
      }
      return 0;
    },
    ogv_stream_buffer_state: handle => {
      const p = players.get(handle);
      if (!p) return -1;
      if (p.seeking && !p.seekAcknowledged) return 3; // NeedSeekReload
      if (p.eof && p.queuedVideoFrames === 0 && p.queuedAudioChunks === 0) return 4; // Eof
      if (p.queuedAudioChunks === 0 || p.queuedVideoFrames === 0 || p.seeking) return 0; // NeedMoreData
      return 1; // Ready
    },
    ogv_stream_target_byte_offset: handle => players.get(handle)?.seekTargetOffset ?? -1,
    ogv_close: handle => {
      players.delete(handle);
    },
    ogv_width: handle => (players.get(handle)?.headersReady ? 32 : 0),
    ogv_height: handle => (players.get(handle)?.headersReady ? 32 : 0),
    ogv_fps_num: () => 10,
    ogv_fps_den: () => 1,
    ogv_duration_ms: () => 4000,
    ogv_has_audio: () => 1,
    ogv_audio_sample_rate: () => 8000,
    ogv_audio_channels: () => 2,
    ogv_decode_video_frame: handle => {
      const p = players.get(handle);
      if (!p) return -1;
      if (!p.headersReady || p.seeking || p.queuedVideoFrames <= 0) {
        return p.eof ? 0 : 3; // NeedMoreData
      }
      p.queuedVideoFrames -= 1;
      p.ptsMs += 100;
      return 1;
    },
    ogv_video_rgba_len: () => 32 * 32 * 4,
    ogv_video_rgba_ptr: () => rgbaPtr,
    ogv_video_pts_ms: handle => players.get(handle)?.ptsMs ?? 0,
    ogv_next_video_pts_ms: handle => (players.get(handle)?.ptsMs ?? 0) + 100,
    ogv_seek_video_ms: (handle, targetMs) => {
      const p = players.get(handle);
      if (!p) return -1;
      p.seeking = true;
      p.seekAcknowledged = false;
      p.seekTargetOffset = targetMs > 0 ? 4096 : 0;
      p.queuedVideoFrames = 0;
      p.queuedAudioChunks = 0;
      p.ptsMs = targetMs;
      p.eof = false;
      return 2; // VIDEO_SEEK_RELOAD_REQUIRED
    },
    ogv_seek_audio_ms: (handle, targetMs) => {
      const p = players.get(handle);
      if (!p) return -1;
      p.audioPtsMs = targetMs;
      return 0;
    },
    ogv_decode_audio: (handle, maxFrames) => {
      const p = players.get(handle);
      if (!p) return -1;
      if (!p.headersReady || p.seeking || p.queuedAudioChunks <= 0) {
        return p.eof ? 0 : -2; // AUDIO_DECODE_NEED_MORE_DATA
      }
      p.queuedAudioChunks -= 1;
      const frames = Math.min(maxFrames, audioFramesPerPull);
      p.audioPtsMs += (frames * 1000) / 8000;
      return frames;
    },
    ogv_audio_pcm_ptr: () => audioPtr,
    ogv_audio_pts_ms: handle => players.get(handle)?.audioPtsMs ?? 0,
    ogv_active_players: () => players.size,
    ogv_resident_bytes: () => {
      let total = 0;
      for (const s of staging.values()) total += s.len;
      for (const p of players.values()) {
        total += 4096 + p.queuedVideoFrames * 1024 + p.queuedAudioChunks * 1024;
      }
      return total;
    },
  };

  return {exports, players};
}

async function createWorkerHarness(mockExports) {
  const workerSrc = fs.readFileSync(OGV_WORKER_PATH, "utf8");
  const posted = [];
  const sandbox = {
    console,
    performance,
    setTimeout,
    clearTimeout,
    Uint8Array,
    Float32Array,
    TextDecoder,
    Map,
    Number,
    Math,
    Boolean,
    String,
    Error,
    WebAssembly: {
      instantiate: async () => ({instance: {exports: mockExports}}),
    },
    postMessage: msg => posted.push(msg),
  };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(workerSrc, sandbox);
  await sandbox.onmessage({data: {type: "init", wasmBytes: new Uint8Array([0, 97, 115, 109]).buffer}});
  assert.equal(posted.pop()?.type, "ready");
  return {sandbox, posted};
}

test("ogv-worker FIFO pendingAudioPulls preserves exact audioInFlight credit parity across NeedMoreData and seekReloading", async () => {
  const {exports} = createMockStreamingWasm({audioFramesPerPull: 512});
  const {sandbox, posted} = await createWorkerHarness(exports);

  const feedPendingChunk = () => {
    const idx = posted.findIndex(m => m.type === "need-chunk");
    if (idx < 0) return null;
    const req = posted.splice(idx, 1)[0];
    const chunk = new Uint8Array(1024).buffer;
    sandbox.onmessage({
      data: {
        type: "stream-chunk",
        pictureId: req.pictureId,
        generation: req.generation,
        offset: req.offset,
        buffer: chunk,
        eof: false,
      },
    });
    return req;
  };

  // Open stream with 1 initial chunk (headers ready + 1 audio chunk queued).
  sandbox.onmessage({
    data: {
      type: "open-stream",
      pictureId: 7,
      path: "Video/huge.ogv",
      totalBytes: 16 * 1024 * 1024,
      looping: true,
      paused: false,
      playbackRate: 1,
      vmTimeMs: 0,
      initialChunk: new Uint8Array(1024).buffer,
      initialEof: false,
    },
  });
  const opened = posted.find(m => m.type === "opened");
  assert.ok(opened);
  let gen = opened.generation;

  // 1. Send 2 back-to-back audio-pulls: 1st succeeds immediately, 2nd hits AUDIO_DECODE_NEED_MORE_DATA
  //    and queues into pendingAudioPulls; next chunk MUST fulfill the 2nd pull (zero credit leak).
  let audioInFlight = 2;
  sandbox.onmessage({data: {type: "audio-pull", pictureId: 7, generation: gen, maxFrames: 512}});
  sandbox.onmessage({data: {type: "audio-pull", pictureId: 7, generation: gen, maxFrames: 512}});
  const immediateAudio = posted.filter(m => m.type === "audio-chunk" && m.generation === gen);
  assert.equal(immediateAudio.length, 1);
  audioInFlight -= immediateAudio.length;
  assert.equal(audioInFlight, 1);

  assert.ok(feedPendingChunk(), "expected need-chunk triggered by 2nd audio-pull NeedMoreData");
  const afterChunkAudio = posted.filter(m => m.type === "audio-chunk" && m.generation === gen);
  assert.equal(afterChunkAudio.length, 2);
  audioInFlight = 2 - afterChunkAudio.length;
  assert.equal(audioInFlight, 0);

  // 2. Run 3 consecutive seeks sending 2 concurrent audio-pulls while s.seekReloading === true,
  //    plus intervening vm-clock ticks verifying reloadRequested anti-starvation guard.
  for (const targetMs of [1200, 2400, 0]) {
    posted.length = 0;
    sandbox.onmessage({data: {type: "seek", pictureId: 7, timeMs: targetMs}});
    const reset = posted.find(m => m.type === "audio-reset");
    assert.ok(reset, `expected audio-reset for seek ${targetMs}`);
    gen = reset.generation;

    // Intervening vm-clock ticks before reload chunk returns MUST NOT spawn duplicate need-chunks.
    sandbox.onmessage({data: {type: "vm-clock", vmTimeMs: 16}});
    sandbox.onmessage({data: {type: "vm-clock", vmTimeMs: 32}});
    const reloadReqs = posted.filter(m => m.type === "need-chunk");
    assert.equal(reloadReqs.length, 1, "expected exactly 1 need-chunk during in-flight seek reload");
    assert.equal(reloadReqs[0].offset, targetMs > 0 ? 4096 : 0);

    // Send BOTH concurrent audio-pulls while seekReloading === true (exact wolf.mjs behavior).
    audioInFlight = 2;
    sandbox.onmessage({data: {type: "audio-pull", pictureId: 7, generation: gen, maxFrames: 512}});
    sandbox.onmessage({data: {type: "audio-pull", pictureId: 7, generation: gen, maxFrames: 512}});
    assert.equal(
      posted.filter(m => m.type === "audio-chunk" && m.generation === gen).length,
      0,
      "no audio-chunk should emit before seek reload completes",
    );

    // Feed chunks until both queued pulls resolve (1st chunk acks reload, 2nd finishes seek +
    // serves pull #1, 3rd serves pull #2).
    for (let step = 0; step < 5; step++) {
      if (posted.filter(m => m.type === "audio-chunk" && m.generation === gen).length >= 2) break;
      assert.ok(feedPendingChunk(), `expected need-chunk at step ${step}`);
    }
    const replies = posted.filter(m => m.type === "audio-chunk" && m.generation === gen);
    assert.equal(replies.length, 2, `expected 2 matching audio-chunk replies for seek ${targetMs}`);
    audioInFlight -= replies.length;
    assert.equal(audioInFlight, 0, `leaked audioInFlight after seek ${targetMs}`);
    assert.ok(posted.some(m => m.type === "frame"), `expected seeked frame for seek ${targetMs}`);
  }

  sandbox.onmessage({data: {type: "close", pictureId: 7}});
  const closedMsg = posted.find(m => m.type === "closed" && m.pictureId === 7);
  assert.ok(closedMsg?.ogvStats, "expected ogvStats on closed message");
  assert.equal(closedMsg?.ogvStats?.activeStreams, 0);
  assert.equal(closedMsg?.ogvStats?.residentBytes, 0);
});

test("ogv-worker reports live ogvStats from ogv_active_players and ogv_resident_bytes on opened, frame, and closed", async () => {
  const {exports} = createMockStreamingWasm({audioFramesPerPull: 512});
  const {sandbox, posted} = await createWorkerHarness(exports);

  sandbox.onmessage({
    data: {
      type: "open-stream",
      pictureId: 9,
      path: "Video/ledger.ogv",
      totalBytes: 4 * 1024 * 1024,
      looping: false,
      paused: false,
      playbackRate: 1,
      vmTimeMs: 0,
      initialChunk: new Uint8Array(1024).buffer,
      initialEof: false,
    },
  });

  const opened = posted.find(m => m.type === "opened" && m.pictureId === 9);
  assert.ok(opened?.ogvStats, "expected ogvStats on opened");
  assert.equal(opened.ogvStats.activeStreams, 1);
  assert.ok(opened.ogvStats.residentBytes > 0);

  const frame = posted.find(m => m.type === "frame" && m.pictureId === 9);
  assert.ok(frame?.ogvStats, "expected ogvStats on frame");
  assert.equal(frame.ogvStats.activeStreams, 1);
  assert.ok(frame.ogvStats.residentBytes > 0);

  posted.length = 0;
  sandbox.onmessage({data: {type: "close", pictureId: 9}});
  const closedMsg = posted.find(m => m.type === "closed" && m.pictureId === 9);
  assert.equal(closedMsg?.ogvStats?.activeStreams, 0);
  assert.equal(closedMsg?.ogvStats?.residentBytes, 0);
});

test("host-command-dispatch routes >2 MiB .ogv via ranged stream without read_vfs_file and keeps <=2 MiB single-shot", () => {
  const posted = [];
  const dispatcher = createHostCommandDispatcher({post: msg => posted.push(msg)});
  let fullReads = 0;
  let chunkReads = 0;
  let closedStreams = [];
  const largeBytes = OGV_STREAMING_THRESHOLD_BYTES + 65_536;

  const session = {
    take_video_commands_json: () =>
      JSON.stringify([
        {Open: {picture_id: 1, path: "Video/small.ogv", looping: false}},
        {Open: {picture_id: 2, path: "Video/huge_loop.ogv", looping: true}},
        {Close: {picture_id: 2}},
      ]),
    open_video_stream: (pid, p) => (p.includes("huge") ? largeBytes : 4096),
    read_video_chunk: (pid, off, len) => {
      chunkReads += 1;
      return new Uint8Array(Math.min(len, 2048)).fill(pid);
    },
    read_vfs_file: p => {
      fullReads += 1;
      assert.equal(p, "Video/small.ogv", "read_vfs_file must only be used for <=2 MiB .ogv");
      return new Uint8Array(4096).fill(1);
    },
    close_video_stream: pid => closedStreams.push(pid),
  };

  dispatcher.dispatchVideoCommands(session, 500);
  assert.equal(fullReads, 1);
  assert.equal(chunkReads, 1);
  assert.equal(posted[0].type, "video-open");
  assert.equal(posted[0].streamMode, undefined);
  assert.equal(posted[1].type, "video-open");
  assert.equal(posted[1].streamMode, true);
  assert.equal(posted[1].totalBytes, largeBytes);
  assert.equal(posted[2].type, "video-close");
  assert.deepEqual(closedStreams, [1, 2]);

  posted.length = 0;
  dispatcher.handleVideoChunkRequest(
    session,
    {pictureId: 2, generation: 3, offset: 4096, length: 1024},
    false,
  );
  assert.equal(posted[0].type, "video-chunk-res");
  assert.equal(posted[0].pictureId, 2);
  assert.equal(posted[0].generation, 3);
  assert.equal(posted[0].offset, 4096);
  assert.equal(posted[0].eof, false);
});
