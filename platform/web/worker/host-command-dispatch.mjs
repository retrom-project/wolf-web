// Host command bridge for wolf-worker.mjs.
// Dispatches video commands, gamepad haptics, stuck reports, viewport/cursor sync,
// text-input dialogs, input forwarding, PNG/JPEG screenshot export, and structured diagnostics.

export const VIDEO_FRAME_DIAG_INTERVAL_MS = 5000;
export const OGV_STREAMING_THRESHOLD_BYTES = 2 * 1024 * 1024;
export const OGV_INITIAL_CHUNK_BYTES = 128 * 1024;
const MAX_VIDEO_CHUNK_BYTES = 1024 * 1024;

function isOgvPath(path) {
  return String(path || "").trim().toLowerCase().endsWith(".ogv");
}

function toOwnedBuffer(bytes) {
  return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
    ? bytes.buffer
    : bytes.slice().buffer;
}

export function createHostCommandDispatcher({post, now = () => performance.now()}) {
  let lastWidth = 0;
  let lastHeight = 0;
  let lastCursorVisible = true;
  let videoFrameErrorCount = 0;
  let lastVideoFrameDiagMs = -VIDEO_FRAME_DIAG_INTERVAL_MS;

  function emitDiagnostic(code, detail, severity = undefined) {
    try {
      const msg = {type: "diagnostic", code: String(code), detail: String(detail)};
      if (severity) msg.severity = String(severity);
      post(msg);
    } catch {}
  }

  function readSaveStatus(session) {
    if (!session) {
      return {progress: false, revision: "0", changed: false};
    }
    return JSON.parse(session.save_status_json());
  }

  function syncViewport(session) {
    if (!session) return;
    const width = session.viewport_width();
    const height = session.viewport_height();
    if (width > 0 && height > 0 && (width !== lastWidth || height !== lastHeight)) {
      lastWidth = width;
      lastHeight = height;
      post({type: "size", width, height});
    }
  }

  function syncCursorVisibility(session) {
    if (!session || typeof session.cursor_visible !== "function") return;
    const visible = Boolean(session.cursor_visible());
    if (visible !== lastCursorVisible) {
      lastCursorVisible = visible;
      post({type: "cursor", visible});
    }
  }

  function pollPendingDialogs(session) {
    if (!session) return;
    const pendingJson = session.poll_text_input_json();
    if (!pendingJson) return;
    try {
      post({type: "text-input", dialog: JSON.parse(pendingJson)});
    } catch (error) {
      emitDiagnostic(
        "WOLF_TEXT_INPUT_PARSE_ERROR",
        `failed to parse text-input dialog JSON: ${error?.message || error}`,
      );
    }
  }

  function submitTextInput(session, dialogId, text) {
    session?.submit_text_input(dialogId >>> 0, typeof text === "string" ? text : null);
  }

  function dispatchStuckReports(session) {
    if (!session || typeof session.take_stuck_reports_json !== "function") return;
    const raw = session.take_stuck_reports_json();
    if (!raw) return;
    try {
      const reports = JSON.parse(raw);
      if (Array.isArray(reports) && reports.length > 0) {
        post({type: "stuck", reports});
      }
    } catch (error) {
      emitDiagnostic(
        "WOLF_STUCK_REPORT_PARSE_ERROR",
        `failed to parse stuck reports JSON: ${error?.message || error}`,
      );
    }
  }

  function dispatchHapticCommands(session) {
    if (!session || typeof session.take_haptic_commands_json !== "function") return;
    const raw = session.take_haptic_commands_json();
    if (!raw) return;
    try {
      const commands = JSON.parse(raw);
      if (Array.isArray(commands) && commands.length > 0) {
        post({type: "haptic", commands});
      }
    } catch (error) {
      emitDiagnostic(
        "WOLF_HAPTIC_COMMAND_PARSE_ERROR",
        `failed to parse haptic commands JSON: ${error?.message || error}`,
      );
    }
  }

  function dispatchVideoCommands(session, vmTimeMs) {
    if (!session || typeof session.take_video_commands_json !== "function") return;
    const raw = session.take_video_commands_json();
    if (!raw) return;
    let commands;
    try {
      commands = JSON.parse(raw);
    } catch (error) {
      emitDiagnostic(
        "WOLF_VIDEO_COMMAND_PARSE_ERROR",
        `failed to parse video commands JSON: ${error?.message || error}`,
      );
      return;
    }
    if (!Array.isArray(commands)) return;
    for (const cmd of commands) {
      if (!cmd || typeof cmd !== "object") continue;
      if (cmd.Open) {
        const {picture_id, path, looping} = cmd.Open;
        const pictureId = picture_id | 0;
        const pathStr = String(path);
        try {
          if (
            isOgvPath(pathStr) &&
            typeof session.open_video_stream === "function" &&
            typeof session.read_video_chunk === "function"
          ) {
            const totalBytes = Number(session.open_video_stream(pictureId, pathStr));
            if (Number.isFinite(totalBytes) && totalBytes > OGV_STREAMING_THRESHOLD_BYTES) {
              const firstBytes = session.read_video_chunk(pictureId, 0, OGV_INITIAL_CHUNK_BYTES);
              const initialChunk = toOwnedBuffer(firstBytes);
              post(
                {
                  type: "video-open",
                  pictureId,
                  path: pathStr,
                  looping: Boolean(looping),
                  vmTimeMs,
                  streamMode: true,
                  totalBytes,
                  initialChunk,
                  initialEof: firstBytes.byteLength >= totalBytes,
                },
                [initialChunk],
              );
              continue;
            }
            session.close_video_stream?.(pictureId);
          }
          const buffer = toOwnedBuffer(session.read_vfs_file(pathStr));
          post(
            {type: "video-open", pictureId, path: pathStr, looping: Boolean(looping), vmTimeMs, buffer},
            [buffer],
          );
        } catch (error) {
          session.close_video_stream?.(pictureId);
          session.report_video_error?.(
            pictureId,
            "VIDEO_READ_FAILED",
            String(error?.message || error),
          );
        }
      } else if (cmd.Close) {
        const pictureId = cmd.Close.picture_id | 0;
        session.close_video_stream?.(pictureId);
        post({type: "video-close", pictureId});
      } else if (cmd.SetPaused) {
        post({
          type: "video-pause",
          pictureId: cmd.SetPaused.picture_id | 0,
          paused: Boolean(cmd.SetPaused.paused),
        });
      } else if (cmd.SetSpeed) {
        post({
          type: "video-speed",
          pictureId: cmd.SetSpeed.picture_id | 0,
          speedPct: Number(cmd.SetSpeed.speed_pct) | 0,
        });
      } else if (cmd.SeekMs) {
        post({
          type: "video-seek-ms",
          pictureId: cmd.SeekMs.picture_id | 0,
          timeMs: Math.max(0, Number(cmd.SeekMs.time_ms) || 0),
        });
      } else if (cmd.SetVolume) {
        post({
          type: "video-volume",
          pictureId: cmd.SetVolume.picture_id | 0,
          volumePct: Number(cmd.SetVolume.volume_pct) | 0,
        });
      }
    }
  }

  function handleVideoFrame(session, message, stopped) {
    if (
      !session ||
      stopped ||
      typeof session.upload_video_frame !== "function" ||
      !message.buffer ||
      message.buffer.byteLength <= 0
    ) {
      return;
    }
    try {
      session.upload_video_frame(
        message.pictureId | 0,
        message.width >>> 0,
        message.height >>> 0,
        new Uint8Array(message.buffer),
      );
    } catch (error) {
      videoFrameErrorCount += 1;
      const errNow = now();
      if (errNow - lastVideoFrameDiagMs >= VIDEO_FRAME_DIAG_INTERVAL_MS) {
        lastVideoFrameDiagMs = errNow;
        emitDiagnostic(
          "WOLF_VIDEO_FRAME_UPLOAD_ERROR",
          `video frame upload failed for pic ${message.pictureId | 0} (count=${videoFrameErrorCount}): ${error?.message || error}`,
        );
      }
    } finally {
      message.buffer = null;
    }
  }

  function handleVideoError(session, message, stopped) {
    if (session && !stopped && typeof session.report_video_error === "function") {
      session.report_video_error(
        message.pictureId | 0,
        String(message.code || "UNSUPPORTED_VIDEO_CODEC"),
        String(message.detail || "browser failed to decode video"),
      );
    }
  }

  function handleVideoChunkRequest(session, message, stopped) {
    const pictureId = message.pictureId | 0;
    const generation = message.generation | 0;
    const offset = Math.max(0, Math.floor(Number(message.offset) || 0));
    if (!session || stopped || typeof session.read_video_chunk !== "function") {
      post({type: "video-chunk-res", pictureId, generation, offset, eof: true, error: "VIDEO_STREAM_CLOSED"});
      return;
    }
    const maxBytes = Math.max(
      1024,
      Math.min(MAX_VIDEO_CHUNK_BYTES, Math.floor(Number(message.length) || OGV_INITIAL_CHUNK_BYTES)),
    );
    try {
      const bytes = session.read_video_chunk(pictureId, offset, maxBytes);
      const buffer = toOwnedBuffer(bytes);
      post({type: "video-chunk-res", pictureId, generation, offset, buffer, eof: bytes.byteLength === 0}, [buffer]);
    } catch (error) {
      post({type: "video-chunk-res", pictureId, generation, offset, eof: true, error: String(error?.message || error)});
    }
  }

  function applyInputEvent(session, input, {stopped = false, paused = false} = {}) {
    if (!session || stopped || !input) return;
    if (paused && input.kind !== "release") return;
    switch (input.kind) {
      case "key":
        session.set_key(input.code, Boolean(input.down));
        break;
      case "pointer":
        session.set_pointer(
          input.x,
          input.y,
          input.buttons | 0,
          input.wheel | 0,
          Boolean(input.inside),
        );
        break;
      case "touches":
        if (typeof session.set_touches === "function") {
          const flat =
            input.packed instanceof Float32Array
              ? input.packed
              : new Float32Array(Array.isArray(input.packed) ? input.packed : []);
          session.set_touches(flat);
        }
        break;
      case "gamepad": {
        let buttons = input.buttons >>> 0;
        if (typeof input.povDpad === "number") {
          buttons = ((buttons & ~(0x0f << 20)) | ((input.povDpad & 0x0f) << 20)) >>> 0;
        }
        if (typeof input.lstickDpad === "number") {
          buttons = ((buttons & ~(0x0f << 24)) | ((input.lstickDpad & 0x0f) << 24)) >>> 0;
        }
        session.set_gamepad(Boolean(input.connected), input.dpad | 0, buttons);
        if (typeof session.set_gamepad_sticks === "function") {
          session.set_gamepad_sticks(
            input.connected ? input.lx | 0 : 0,
            input.connected ? input.ly | 0 : 0,
            input.connected ? input.rx | 0 : 0,
            input.connected ? input.ry | 0 : 0,
          );
        }
        break;
      }
      case "release":
        session.release_input();
        break;
      default:
        break;
    }
  }

  async function captureScreenshot(session, options = null) {
    if (!session) throw new Error("WOLF_SCREENSHOT_UNAVAILABLE");
    // Always encode deterministically from the engine's last rendered scene in Rust.
    // Async `OffscreenCanvas.convertToBlob()` on WebGL2/WebGPU surfaces with
    // `preserveDrawingBuffer: false` reads cleared/black backbuffers between RAF frames.
    if (
      options?.format === "jpeg" &&
      typeof session.screenshot_jpeg === "function"
    ) {
      const quality = Number.isFinite(options.quality) ? Math.max(1, Math.min(100, options.quality | 0)) : 85;
      const jpegBytes = session.screenshot_jpeg(quality);
      return new Blob([jpegBytes], {type: "image/jpeg"});
    }
    const pngBytes = session.screenshot_png();
    return new Blob([pngBytes], {type: "image/png"});
  }

  function exportNativeSave(session, options = null) {
    if (!session) throw new Error("WOLF_STOPPED");
    const hasOptions = options != null && typeof options === "object";
    const raw =
      typeof session.export_native_sav_with_options_json === "function"
        ? session.export_native_sav_with_options_json(hasOptions ? JSON.stringify(options) : null)
        : !hasOptions && typeof session.export_native_sav_json === "function"
          ? session.export_native_sav_json()
          : null;
    if (raw == null) throw new Error("WOLF_NATIVE_SAVE_EXPORT_UNAVAILABLE");
    return JSON.parse(raw);
  }

  function dispatchPostTick(session, vmTimeMs) {
    syncViewport(session);
    syncCursorVisibility(session);
    pollPendingDialogs(session);
    dispatchVideoCommands(session, vmTimeMs);
    dispatchHapticCommands(session);
    dispatchStuckReports(session);
  }

  return {
    emitDiagnostic,
    readSaveStatus,
    syncViewport,
    syncCursorVisibility,
    pollPendingDialogs,
    submitTextInput,
    dispatchStuckReports,
    dispatchHapticCommands,
    dispatchVideoCommands,
    handleVideoFrame,
    handleVideoError,
    handleVideoChunkRequest,
    applyInputEvent,
    captureScreenshot,
    exportNativeSave,
    dispatchPostTick,
  };
}
