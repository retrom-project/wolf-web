// Synchronous Content I/O bridge for wolf-worker.mjs.
// Uses Retrom direct sync-group readers when available; otherwise performs chunked
// SharedArrayBuffer + Atomics.wait handshakes with SAB_WRITING_GRACE_MS timeout and
// SAB_STATE_ABORT cancellation safety (backing wolf_web::JsSabRangeReader's 64 KiB block cache).

export const SAB_STATE_IDLE = 0;
export const SAB_STATE_REQUEST = 1;
export const SAB_STATE_READY = 2;
export const SAB_STATE_WRITING = 3;
export const SAB_STATE_ERROR = 4;
export const SAB_STATE_ABORT = -2;
export const SAB_REQ_ID_MASK = 0x0fffffff;
export const SAB_DEFAULT_WAIT_SLICE_MS = 500;
export const SAB_DEFAULT_TIMEOUT_MS = 15000;
export const SAB_WRITING_GRACE_MS = 2000;

export function packSabWord(requestId, state) {
  return ((requestId & SAB_REQ_ID_MASK) << 3) | (state & 0x7);
}

export function createSabContentIo({
  post,
  now = () => performance.now(),
  wait = (arr, index, value, timeout) => Atomics.wait(arr, index, value, timeout),
}) {
  let sabState = null;
  let sabData = null;
  let sabRequestSeq = 0;
  let sabReadTimeoutMs = SAB_DEFAULT_TIMEOUT_MS;
  let sabWaitSliceMs = SAB_DEFAULT_WAIT_SLICE_MS;
  let syncReaders = [];
  const syncByFile = new Map();

  function configure({shared, sabTimeoutMs, sabWaitSliceMs: waitSliceMs}) {
    sabState = new Int32Array(shared, 0, 4);
    sabData = new Uint8Array(shared, 16);
    sabRequestSeq = 0;
    sabReadTimeoutMs =
      Number.isFinite(sabTimeoutMs) && sabTimeoutMs >= 50
        ? sabTimeoutMs
        : SAB_DEFAULT_TIMEOUT_MS;
    sabWaitSliceMs =
      Number.isFinite(waitSliceMs) && waitSliceMs >= 5
        ? waitSliceMs
        : SAB_DEFAULT_WAIT_SLICE_MS;
  }

  async function attachSyncReaders(message) {
    if (!message.syncClientURL || !Array.isArray(message.syncGroups) || !message.syncGroups.length) {
      return;
    }
    const {createSyncGroupContentReader} = await import(/* @vite-ignore */ message.syncClientURL);
    const indexByPath = new Map(message.files.map((file, index) => [file.path, index]));
    for (const group of message.syncGroups) {
      const reader = createSyncGroupContentReader({
        files: group.files.map(({fileId, objectKey, sizeBytes}) => ({fileId, objectKey, sizeBytes})),
        port: group.port,
        buffer: group.buffer,
        sessionId: group.sessionId,
        channelId: group.channelId,
        epoch: group.epoch,
        l1BudgetBytes: group.l1BudgetBytes,
      });
      syncReaders.push(reader);
      for (const entry of group.files) {
        const index = indexByPath.get(entry.path);
        if (index !== undefined) {
          syncByFile.set(index, {reader, fileId: entry.fileId});
        }
      }
    }
  }

  function closeSyncReaders() {
    for (const reader of syncReaders) {
      try {
        reader.close();
      } catch {}
    }
    syncReaders = [];
    syncByFile.clear();
  }

  function readAt(fileId, offset, out) {
    const direct = syncByFile.get(fileId);
    if (direct) {
      return direct.reader.readInto(direct.fileId, offset, out);
    }
    if (!sabState || !sabData) {
      throw new Error("WOLF_SAB_UNINITIALIZED");
    }
    for (let copied = 0; copied < out.length;) {
      if (Atomics.load(sabState, 0) === SAB_STATE_ABORT) {
        throw new Error("WOLF_READ_ABORTED");
      }
      const length = Math.min(out.length - copied, sabData.length);
      sabRequestSeq = (sabRequestSeq + 1) & SAB_REQ_ID_MASK;
      if (sabRequestSeq === 0) sabRequestSeq = 1;
      const reqId = sabRequestSeq;
      const expectedReqWord = packSabWord(reqId, SAB_STATE_REQUEST);
      const writingWord = packSabWord(reqId, SAB_STATE_WRITING);
      const readyWord = packSabWord(reqId, SAB_STATE_READY);
      const errorWord = packSabWord(reqId, SAB_STATE_ERROR);

      Atomics.store(sabState, 1, 0);
      Atomics.store(sabState, 2, reqId);
      for (;;) {
        const curWord = Atomics.load(sabState, 0);
        if (curWord === SAB_STATE_ABORT) {
          throw new Error("WOLF_READ_ABORTED");
        }
        if (Atomics.compareExchange(sabState, 0, curWord, expectedReqWord) === curWord) {
          break;
        }
      }
      post({type: "read", file: fileId, offset: offset + copied, length, requestId: reqId});

      const deadline = now() + sabReadTimeoutMs;
      const writingDeadline = deadline + SAB_WRITING_GRACE_MS;
      for (;;) {
        const word = Atomics.load(sabState, 0);
        if (word !== expectedReqWord && word !== writingWord) {
          break;
        }
        const curNow = now();
        if (word === expectedReqWord) {
          if (curNow >= deadline) {
            const prev = Atomics.compareExchange(sabState, 0, expectedReqWord, SAB_STATE_IDLE);
            if (prev === expectedReqWord) {
              throw new Error(
                `WOLF_READ_TIMEOUT: file=${fileId} offset=${offset + copied} length=${length}`,
              );
            }
            continue;
          }
          const slice = Math.max(1, Math.min(sabWaitSliceMs, Math.ceil(deadline - curNow)));
          wait(sabState, 0, expectedReqWord, slice);
        } else {
          if (curNow >= writingDeadline) {
            throw new Error(
              `WOLF_READ_TIMEOUT: file=${fileId} offset=${offset + copied} length=${length} (stuck writing)`,
            );
          }
          const slice = Math.max(1, Math.min(50, Math.ceil(writingDeadline - curNow)));
          wait(sabState, 0, writingWord, slice);
        }
      }

      const statusWord = Atomics.load(sabState, 0);
      const received = Atomics.load(sabState, 1);
      if (statusWord === SAB_STATE_ABORT) {
        throw new Error("WOLF_READ_ABORTED");
      }
      if (statusWord === errorWord) {
        Atomics.compareExchange(sabState, 0, errorWord, SAB_STATE_IDLE);
        throw new Error("WOLF_READ_FAILED");
      }
      if (statusWord !== readyWord || received < 0 || received > length) {
        Atomics.compareExchange(sabState, 0, statusWord, SAB_STATE_IDLE);
        throw new Error("WOLF_READ_FAILED");
      }
      if (received === 0) {
        Atomics.compareExchange(sabState, 0, readyWord, SAB_STATE_IDLE);
        return copied;
      }
      out.set(sabData.subarray(0, received), copied);
      copied += received;
      Atomics.compareExchange(sabState, 0, readyWord, SAB_STATE_IDLE);
      if (received < length) {
        return copied;
      }
    }
    return out.length;
  }

  return {
    configure,
    attachSyncReaders,
    closeSyncReaders,
    readAt,
  };
}
